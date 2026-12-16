use std::net::SocketAddr;
use std::time::Duration;

use crate::Error;

/// The encoded video format. Both formats take Annex B access units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    /// Constrained Baseline, non-interleaved mode.
    H264,
    /// Main profile (e.g. VA-API with CABAC), non-interleaved mode.
    H264Main,
    /// HEVC Main, main tier, without decoding order numbers.
    H265,
}

/// Only report hardware after probing the actual encoder at the target settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Encoder {
    Software,
    Hardware,
}

/// Receiver evidence, in preference order. Power efficiency is a hint, not proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Decoder {
    Unsupported,
    Software,
    Unknown,
    PowerEfficient,
    Hardware,
}

/// A working local encoder paired with the receiver's capability for this codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPath {
    pub codec: VideoCodec,
    pub encoder: Encoder,
    pub decoder: Decoder,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// A concrete IP and port of the UDP socket owned by the application.
    pub local_addr: SocketAddr,
    /// Supply paths usable at this resolution. Identical hardware capabilities prefer HEVC.
    pub video: Vec<VideoPath>,
    pub initial_bps: u64,
    /// Requested bandwidth for probing, not a hard limit on network traffic.
    pub desired_bps: u64,
    pub connect_timeout: Duration,
    pub stats_interval: Duration,
    /// Stop submitting frames when the oldest queued video packet reaches this age.
    pub max_queue_delay: Duration,
}

impl Config {
    pub fn new(local_addr: SocketAddr, video: impl Into<Vec<VideoPath>>) -> Self {
        Self {
            local_addr,
            video: video.into(),
            initial_bps: 2_000_000,
            desired_bps: 8_000_000,
            connect_timeout: Duration::from_secs(8),
            stats_interval: Duration::from_secs(1),
            max_queue_delay: Duration::from_millis(100),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.local_addr.port() == 0
            || self.local_addr.ip().is_unspecified()
            || self.local_addr.ip().is_multicast()
            || self.initial_bps == 0
            || self.desired_bps < self.initial_bps
            || self.stats_interval < Duration::from_millis(100)
            || self.max_queue_delay.is_zero()
            || self.connect_timeout.is_zero()
        {
            return Err(Error::InvalidConfig);
        }
        Ok(())
    }
}

/// Codec and wire payload types selected for this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Negotiated {
    pub video: VideoPath,
    pub video_pt: u8,
    pub rtx_pt: Option<u8>,
    pub opus_pt: Option<u8>,
    /// Peer receive level. H.264 uses level_idc, H.265 uses general_level_idc.
    pub video_level: u8,
}

use crate::offer::{self, Section};
use std::fmt::Write;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Stream {
    pub ssrc: u32,
    pub pt: u8,
    pub twcc: Option<u8>,
    pub playout: Option<u8>,
}
pub(crate) struct Plan {
    pub selected: Negotiated,
    pub alternatives: Vec<VideoPath>,
    pub video: Stream,
    pub audio: Option<Stream>,
    pub rtx: Option<Stream>,
    pub active: bool,
    pub fingerprint: [u8; 32],
    pub username: String,
    pub password: String,
    pub peer_password: String,
    pub cname: String,
    pub answer: String,
}

fn random_id() -> Result<u32, Error> {
    getrandom::u32().map_err(|_| Error::Crypto)
}
fn token() -> Result<String, Error> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| Error::Crypto)?;
    let mut s = String::with_capacity(32);
    for b in bytes {
        write!(s, "{b:02x}").unwrap();
    }
    Ok(s)
}

pub(crate) fn select(
    config: &Config,
    sections: &[Section<'_>],
    local_fingerprint: &[u8; 32],
) -> Result<Plan, Error> {
    let media = sections
        .iter()
        .find(|s| !s.audio && !s.data)
        .ok_or(Error::NoVideo)?;
    let mut paths = config.video.clone();
    paths.retain(|p| p.decoder != Decoder::Unsupported);
    paths.sort_by_key(|p| {
        std::cmp::Reverse((
            p.encoder == Encoder::Hardware && p.decoder == Decoder::Hardware,
            p.encoder == Encoder::Hardware,
            p.decoder,
            p.codec == VideoCodec::H265,
        ))
    });
    let mut options: Vec<(VideoPath, u8, u8)> = Vec::new();
    for path in paths {
        if !options
            .iter()
            .any(|(p, _, _)| p.codec == path.codec && p.encoder == path.encoder)
            && let Some((pt, level)) = media.video(path.codec)
        {
            options.push((path, pt, level));
        }
    }
    let (path, pt, video_level) = options.first().copied().ok_or(Error::NoVideo)?;
    let alternatives = options.into_iter().skip(1).map(|v| v.0).collect();
    let video = Stream {
        ssrc: random_id()?.max(1),
        pt,
        twcc: media.twcc(pt),
        playout: media.extension(offer::PLAYOUT_DELAY),
    };
    let rtx = media
        .rtx(pt)
        .filter(|_| media.feedback(pt, "nack"))
        .map(|pt| Stream {
            ssrc: video.ssrc.wrapping_add(1).max(1),
            pt,
            twcc: video.twcc,
            playout: video.playout,
        });
    let audio = if let Some(a) = sections.iter().find(|s| s.audio)
        && let Some(pt) = a.opus()
    {
        if pt == video.pt || rtx.is_some_and(|r| r.pt == pt) {
            return Err(Error::InvalidOffer);
        }
        Some(Stream {
            ssrc: video.ssrc.wrapping_add(2).max(2),
            pt,
            twcc: a.twcc(pt),
            playout: None,
        })
    } else {
        None
    };
    let selected = Negotiated {
        video: path,
        video_pt: pt,
        video_level,
        rtx_pt: rtx.map(|r| r.pt),
        opus_pt: audio.map(|a| a.pt),
    };
    let cname = token()?;
    let ufrag = token()?;
    let password = token()?;
    let peer_password = media.transport.password.to_owned();
    let username = format!("{ufrag}:{}", media.transport.ufrag);
    let active = media.transport.active;
    let role = if active { "active" } else { "passive" };
    let local = config.local_addr;
    let mut fingerprint = String::with_capacity(95);
    for b in local_fingerprint {
        if !fingerprint.is_empty() {
            fingerprint.push(':')
        }
        write!(fingerprint, "{b:02X}").unwrap();
    }
    let mut answer = format!(
        "v=0\r\no=- {} 2 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\na=group:BUNDLE",
        random_id()?
    );
    for s in sections {
        if (!s.audio || audio.is_some()) && !(s.data && active) {
            write!(answer, " {}", s.mid).unwrap();
        }
    }
    answer.push_str("\r\na=msid-semantic: WMS desktop\r\n");
    let mut first = true;
    for s in sections {
        let kind = if s.audio { "audio" } else { "video" };
        let mid = s.mid;
        if s.data {
            if active {
                write!(answer, "m=application 0 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\na=inactive\r\n").unwrap();
            } else {
                write!(answer, "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\na=ice-ufrag:{ufrag}\r\na=ice-pwd:{password}\r\na=fingerprint:sha-256 {fingerprint}\r\na=setup:passive\r\na=sctp-port:5000\r\na=max-message-size:4096\r\n").unwrap();
                if first {
                    write!(
                        answer,
                        "a=candidate:1 1 udp 2130706431 {} {} typ host\r\na=end-of-candidates\r\n",
                        local.ip(),
                        local.port()
                    )
                    .unwrap();
                    first = false;
                }
            }
            continue;
        }
        let Some(track) = (if s.audio { audio } else { Some(video) }) else {
            write!(answer,"m=audio 0 UDP/TLS/RTP/SAVPF {}\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\na=inactive\r\n",s.pts[0]).unwrap();
            continue;
        };
        let pt = track.pt;
        write!(answer, "m={kind} 9 UDP/TLS/RTP/SAVPF {pt}").unwrap();
        if !s.audio
            && let Some(r) = rtx
        {
            write!(answer, " {}", r.pt).unwrap();
        }
        write!(answer,"\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\na=sendonly\r\na=rtcp-mux\r\na=ice-ufrag:{ufrag}\r\na=ice-pwd:{password}\r\na=fingerprint:sha-256 {fingerprint}\r\na=setup:{role}\r\n").unwrap();
        if first {
            write!(
                answer,
                "a=candidate:1 1 udp 2130706431 {} {} typ host\r\na=end-of-candidates\r\n",
                local.ip(),
                local.port()
            )
            .unwrap();
            first = false;
        }
        if let Some(id) = track.twcc {
            write!(
                answer,
                "a=extmap:{id} {}\r\na=rtcp-fb:{pt} transport-cc\r\n",
                offer::TWCC
            )
            .unwrap();
        }
        if let Some(id) = track.playout {
            write!(answer, "a=extmap:{id} {}\r\n", offer::PLAYOUT_DELAY).unwrap();
        }
        if s.audio {
            write!(answer, "a=rtpmap:{pt} opus/48000/2\r\n").unwrap();
        } else {
            video_lines(&mut answer, s, selected, video, rtx);
        }
        write!(
            answer,
            "a=msid:desktop {kind}\r\na=ssrc:{} cname:{cname}\r\na=ssrc:{} msid:desktop {kind}\r\n",
            track.ssrc, track.ssrc
        )
        .unwrap();
        if !s.audio
            && let Some(r) = rtx
        {
            write!(
                answer,
                "a=ssrc:{} cname:{cname}\r\na=ssrc:{} msid:desktop video\r\n",
                r.ssrc, r.ssrc
            )
            .unwrap();
        }
    }
    Ok(Plan {
        selected,
        alternatives,
        video,
        rtx,
        audio,
        active,
        username,
        password,
        peer_password,
        fingerprint: media.transport.fingerprint,
        cname,
        answer,
    })
}

fn video_lines(
    out: &mut String,
    section: &Section<'_>,
    n: Negotiated,
    video: Stream,
    rtx: Option<Stream>,
) {
    let pt = n.video_pt;
    let level = n.video_level;
    let fmtp = match n.video.codec {
        VideoCodec::H264 => format!("packetization-mode=1;profile-level-id=42e0{level:02x}"),
        VideoCodec::H264Main => format!("packetization-mode=1;profile-level-id=4d00{level:02x}"),
        VideoCodec::H265 => format!("profile-id=1;tier-flag=0;level-id={level};tx-mode=SRST"),
    };
    let name = match n.video.codec {
        VideoCodec::H264 | VideoCodec::H264Main => "H264",
        VideoCodec::H265 => "H265",
    };
    write!(out, "a=rtpmap:{pt} {name}/90000\r\na=fmtp:{pt} {fmtp}\r\n").unwrap();
    for kind in ["nack", "nack pli", "ccm fir", "goog-remb"] {
        if section.feedback(pt, kind) {
            write!(out, "a=rtcp-fb:{pt} {kind}\r\n").unwrap();
        }
    }
    if let Some(r) = rtx {
        write!(
            out,
            "a=rtpmap:{} rtx/90000\r\na=fmtp:{} apt={pt}\r\na=ssrc-group:FID {} {}\r\n",
            r.pt, r.pt, video.ssrc, r.ssrc
        )
        .unwrap();
    }
}
