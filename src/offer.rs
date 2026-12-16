//! Small, bounded JSEP offer reader for one video and optional bundled audio.
use crate::{Error, VideoCodec};

pub(crate) const PLAYOUT_DELAY: &str = "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";
pub(crate) const TWCC: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

#[derive(Debug, PartialEq)]
pub(crate) struct Transport<'a> {
    pub ufrag: &'a str,
    pub password: &'a str,
    pub fingerprint: [u8; 32],
    pub active: bool,
}

pub(crate) struct Section<'a> {
    pub audio: bool,
    pub data: bool,
    pub mid: &'a str,
    pub pts: Vec<u8>,
    pub transport: Transport<'a>,
    attributes: Vec<&'a str>,
}

fn attribute<'a>(lines: &[&'a str], prefix: &str) -> Result<Option<&'a str>, Error> {
    let mut matches = lines.iter().filter_map(|s| s.strip_prefix(prefix));
    let value = matches.next();
    if matches.next().is_some() {
        return Err(Error::InvalidOffer);
    }
    Ok(value)
}

fn token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+/._-".contains(&c))
}

fn digest(text: &str) -> Option<[u8; 32]> {
    let (alg, hex) = text.split_once(' ')?;
    if !alg.eq_ignore_ascii_case("sha-256") || hex.len() != 95 {
        return None;
    }
    let mut bytes = [0; 32];
    let mut fields = hex.split(':');
    for byte in &mut bytes {
        let s = fields.next()?;
        if s.len() != 2 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(s, 16).ok()?;
    }
    Some(bytes)
}

pub(crate) fn parse(sdp: &str) -> Result<Vec<Section<'_>>, Error> {
    if sdp.len() > 65536 || sdp.lines().next() != Some("v=0") || sdp.contains('\0') {
        return Err(Error::InvalidOffer);
    }
    let lines = sdp.lines().take(1025).collect::<Vec<_>>();
    if lines.len() > 1024 || lines.iter().any(|l| l.len() > 4096 || l.contains('\r')) {
        return Err(Error::InvalidOffer);
    }
    let all = lines.as_slice();
    let mut starts = all
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.starts_with("m=").then_some(i))
        .collect::<Vec<_>>();
    if starts.is_empty() || starts.len() > 2 + usize::from(cfg!(feature = "data-channel")) {
        return Err(Error::InvalidOffer);
    }
    let session = &all[..starts[0]];
    if session.contains(&"a=ice-lite") {
        return Err(Error::InvalidOffer);
    }
    let bundle = attribute(session, "a=group:BUNDLE ")?;
    starts.push(all.len());
    let mut result: Vec<Section<'_>> = Vec::new();
    for pair in starts.windows(2) {
        let mut parts = all[pair[0]][2..].split_ascii_whitespace();
        let (audio, data) = match parts.next() {
            Some("audio") => (true, false),
            Some("video") => (false, false),
            Some("application") if cfg!(feature = "data-channel") => (false, true),
            _ => return Err(Error::InvalidOffer),
        };
        let port = parts
            .next()
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or(Error::InvalidOffer)?;
        let attr = &all[pair[0] + 1..pair[1]];
        if port == 0 && !attr.contains(&"a=bundle-only") {
            return Err(Error::InvalidOffer);
        }
        if data {
            // WebRTC uses a single, bundled SCTP association, initiated by
            // the browser. Never reinterpret arbitrary application sections.
            if parts.next() != Some("UDP/DTLS/SCTP")
                || parts.next() != Some("webrtc-datachannel")
                || parts.next().is_some()
                || attribute(attr, "a=sctp-port:")? != Some("5000")
                || attr.contains(&"a=inactive")
            {
                return Err(Error::InvalidOffer);
            }
        } else if parts.next() != Some("UDP/TLS/RTP/SAVPF")
            || !attr.contains(&"a=rtcp-mux")
            || !attr.contains(&"a=recvonly")
            || attr
                .iter()
                .any(|l| matches!(*l, "a=inactive" | "a=sendrecv" | "a=sendonly"))
        {
            return Err(Error::InvalidOffer);
        }
        let mut pts = Vec::new();
        for pt in parts {
            let pt = pt.parse::<u8>().map_err(|_| Error::InvalidOffer)?;
            if pt > 127 || (64..=95).contains(&pt) || pts.contains(&pt) {
                return Err(Error::InvalidOffer);
            }
            pts.push(pt);
        }
        let mid = attribute(attr, "a=mid:")?.ok_or(Error::InvalidOffer)?;
        if (!data && pts.is_empty())
            || !token(mid)
            || mid.len() > 32
            || result
                .iter()
                .any(|m| (m.audio == audio && m.data == data) || m.mid == mid)
        {
            return Err(Error::InvalidOffer);
        }
        let required = |name| {
            attribute(attr, name)?
                .or(attribute(session, name)?)
                .ok_or(Error::InvalidOffer)
        };
        let ufrag = required("a=ice-ufrag:")?;
        let password = required("a=ice-pwd:")?;
        if !token(ufrag) || !token(password) || ufrag.len() < 4 || password.len() < 22 {
            return Err(Error::InvalidOffer);
        }
        let active = match required("a=setup:")? {
            "actpass" | "active" => false,
            "passive" => true,
            _ => return Err(Error::InvalidOffer),
        };
        let fingerprint = digest(required("a=fingerprint:")?).ok_or(Error::InvalidOffer)?;
        let transport = Transport {
            ufrag,
            password,
            active,
            fingerprint,
        };
        if result.first().is_some_and(|m| m.transport != transport) {
            return Err(Error::InvalidOffer);
        }
        let attributes = attr.iter().filter_map(|s| s.strip_prefix("a=")).collect();
        result.push(Section {
            audio,
            data,
            mid,
            pts,
            transport,
            attributes,
        });
    }
    if result.len() > 1 && bundle.is_none() {
        return Err(Error::InvalidOffer);
    }
    if let Some(group) = bundle {
        let mut names = group.split_ascii_whitespace();
        if names.clone().count() != result.len()
            || result.iter().any(|m| !names.clone().any(|x| x == m.mid))
            || names.next() != Some(result[0].mid)
        {
            return Err(Error::InvalidOffer);
        }
    }
    Ok(result)
}

impl<'a> Section<'a> {
    fn params(&self, pt: u8, attr: &str) -> Option<&'a str> {
        let mut values = self.attributes.iter().filter_map(|line| {
            let (id, body) = line.strip_prefix(attr)?.split_once(' ')?;
            (id.parse() == Ok(pt)).then_some(body.trim())
        });
        // Missing HEVC parameters have defaults. Duplicate declarations
        // are ambiguous and must never be interpreted as those defaults.
        let val = values.next().unwrap_or("");
        values.next().is_none().then_some(val)
    }
    fn codec(&self, pt: u8, name: &str) -> bool {
        self.params(pt, "rtpmap:")
            .is_some_and(|s| s.eq_ignore_ascii_case(name))
    }
    pub fn opus(&self) -> Option<u8> {
        self.pts
            .iter()
            .copied()
            .find(|&pt| self.codec(pt, "opus/48000/2"))
    }
    pub fn rtx(&self, base: u8) -> Option<u8> {
        self.pts.iter().copied().find(|&pt| {
            self.codec(pt, "rtx/90000")
                && param(self.params(pt, "fmtp:").unwrap_or(""), "apt", "").parse() == Ok(base)
        })
    }
    pub fn video(&self, codec: VideoCodec) -> Option<(u8, u8)> {
        self.pts.iter().find_map(|&pt| {
            let fmt = self.params(pt, "fmtp:")?;
            let level = match codec {
                VideoCodec::H264 | VideoCodec::H264Main if self.codec(pt, "H264/90000") => {
                    if param(fmt, "packetization-mode", "0") != "1" {
                        return None;
                    }
                    let text = param(fmt, "profile-level-id", "42e01f");
                    let id = u32::from_str_radix(text, 16).ok()?;
                    let profile = id >> 8;
                    let compatible = if codec == VideoCodec::H264Main {
                        profile == 0x4d00
                    } else {
                        matches!(profile, 0x42e0 | 0x42c0 | 0x4de0 | 0x58c0)
                    };
                    if text.len() != 6 || !compatible || id as u8 == 0 {
                        return None;
                    }
                    id as u8
                }
                VideoCodec::H265 if self.codec(pt, "H265/90000") => {
                    // RFC 7798 §7.1: WebKit commonly omits profile and tier.
                    if param(fmt, "profile-id", "1") != "1"
                        || param(fmt, "tier-flag", "0") != "0"
                        || param(fmt, "profile-space", "0") != "0"
                        || param(fmt, "sprop-max-don-diff", "0") != "0"
                        || !param(fmt, "tx-mode", "SRST").eq_ignore_ascii_case("SRST")
                    {
                        return None;
                    }
                    param(fmt, "level-id", "93").parse().ok()?
                }
                _ => return None,
            };
            (level != 0).then_some((pt, level))
        })
    }
    pub fn feedback(&self, pt: u8, kind: &str) -> bool {
        self.attributes.iter().any(|s| {
            s.strip_prefix("rtcp-fb:")
                .and_then(|s| s.split_once(' '))
                .is_some_and(|(id, val)| (id == "*" || id.parse() == Ok(pt)) && val.trim() == kind)
        })
    }
    pub fn twcc(&self, pt: u8) -> Option<u8> {
        if !self.feedback(pt, "transport-cc") {
            return None;
        }
        self.extension(TWCC)
    }
    pub fn extension(&self, uri: &str) -> Option<u8> {
        let id = self.attributes.iter().find_map(|line| {
            let mut fields = line.strip_prefix("extmap:")?.split_ascii_whitespace();
            let id = fields.next()?;
            if fields.next()? != uri {
                return None;
            }
            let (id, dir) = id.split_once('/').unwrap_or((id, "sendrecv"));
            if !matches!(dir, "sendrecv" | "recvonly") {
                return None;
            }
            id.parse::<u8>().ok().filter(|id| (1..=14).contains(id))
        })?;
        // An ambiguous ID cannot safely describe a one-byte RTP extension.
        let matches = self
            .attributes
            .iter()
            .filter_map(|line| {
                line.strip_prefix("extmap:")?
                    .split_ascii_whitespace()
                    .next()?
                    .split('/')
                    .next()?
                    .parse::<u8>()
                    .ok()
            })
            .filter(|entry| *entry == id)
            .count();
        (matches == 1).then_some(id)
    }
}

fn param<'a>(fmt: &'a str, name: &str, default: &'a str) -> &'a str {
    let mut values = fmt.split(';').filter_map(|v| {
        let (key, value) = v.trim().split_once('=').unwrap_or((v, ""));
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    });
    let first = values.next().unwrap_or(default);
    if values.next().is_some() { "" } else { first }
}
