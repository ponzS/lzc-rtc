//! Single-component controlled ICE. An authenticated incoming check triggers a
//! reverse check to its source. Signaled hints alone never authorize traffic.
use crate::Error;
use crc::{CRC_32_ISO_HDLC, Crc};
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};
use str0m_proto::crypto::Sha1HmacProvider;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
const CRC: Crc<u32> = Crc::<u32>::new(&CRC_32_ISO_HDLC);
const XOR: u32 = 0x5354554e;
const INACTIVITY: Duration = Duration::from_secs(30);

struct Path {
    addr: SocketAddr,
    nominated: bool,
    verified: Option<Instant>,
    initial_check: Option<Instant>,
    initial_rtt: Option<Duration>,
    next: Instant,
    transaction: Option<[u8; 12]>,
    retries: u8,
    hello: Option<Vec<u8>>,
}

pub(crate) struct Ice {
    username: String,
    password: Zeroizing<String>,
    peer_password: Zeroizing<String>,
    tie_breaker: [u8; 8],
    hmac: &'static dyn Sha1HmacProvider,
    paths: Vec<Path>,
    selected: Option<SocketAddr>,
}

impl Ice {
    pub fn new(
        username: String,
        password: String,
        peer_password: String,
        hmac: &'static dyn Sha1HmacProvider,
    ) -> Result<Self, Error> {
        Ok(Self {
            username,
            password: Zeroizing::new(password),
            peer_password: Zeroizing::new(peer_password),
            tie_breaker: getrandom::u64().map_err(|_| Error::Crypto)?.to_be_bytes(),
            hmac,
            paths: Vec::new(),
            selected: None,
        })
    }

    pub fn address(&self) -> Option<SocketAddr> {
        self.selected
    }
    // Only the selected, verified path can seed the media estimator.
    pub fn initial_rtt(&self) -> Option<Duration> {
        self.selected?;
        self.paths.first()?.initial_rtt
    }
    pub fn expires(&self) -> Option<Instant> {
        self.selected?;
        self.paths.first()?.verified.map(|t| t + INACTIVITY)
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.paths.iter().map(|p| p.next).min()
    }

    fn select(&mut self) {
        if self.selected.is_none()
            && let Some(p) = self
                .paths
                .iter()
                .find(|p| p.nominated && p.verified.is_some())
        {
            self.selected = Some(p.addr);
            self.paths.retain(|p| Some(p.addr) == self.selected);
        }
    }

    // WebKit can start DTLS before nomination. Keep just its first ClientHello
    // per authenticated source. Never start DTLS or send media on an unproven path.
    pub fn remember_hello(&mut self, source: SocketAddr, data: &[u8]) -> bool {
        if self.selected.is_some()
            || !(25..=1500).contains(&data.len())
            || data[0] != 22
            || data[3..5] != [0, 0]
            || data[13] != 1
        {
            return false;
        }
        let Some(p) = self.paths.iter_mut().find(|p| p.addr == source) else {
            return false;
        };
        if p.hello.is_none() {
            p.hello = Some(data.to_vec());
        }
        true
    }
    pub fn take_hello(&mut self) -> Option<Vec<u8>> {
        self.selected?;
        self.paths.first_mut()?.hello.take()
    }

    pub fn poll(&mut self, now: Instant) -> Result<Option<(SocketAddr, Vec<u8>)>, Error> {
        let Some(path) = self.paths.iter_mut().find(|p| p.next <= now) else {
            return Ok(None);
        };
        // RFC 7675 consent requests have unique IDs and no retransmission.
        let consent = path.verified.is_some();
        let id = if let Some(id) = path.transaction
            && !consent
        {
            id
        } else {
            let mut id = [0; 12];
            getrandom::fill(&mut id).map_err(|_| Error::Crypto)?;
            path.transaction = Some(id);
            id
        };
        let mut packet = vec![0, 1, 0, 0];
        packet.extend_from_slice(&COOKIE);
        packet.extend_from_slice(&id);
        let (local, peer) = self.username.split_once(':').ok_or(Error::InvalidOffer)?;
        let user = format!("{peer}:{local}");
        packet.extend_from_slice(&[0, 6]);
        packet.extend_from_slice(&(user.len() as u16).to_be_bytes());
        packet.extend_from_slice(user.as_bytes());
        packet.resize(packet.len().next_multiple_of(4), 0);
        if consent {
            path.next = now + Duration::from_millis(4000 + (u64::from(id[0]) * 2000 / 255));
        } else {
            packet.extend_from_slice(&[0, 0x24, 0, 4, 0x6e, 0xff, 0xff, 0xff]);
            packet.extend_from_slice(&[0x80, 0x29, 0, 8]);
            packet.extend_from_slice(&self.tie_breaker);
            // A repeated transaction cannot identify which send elicited
            // the response, so discard its timing sample.
            path.initial_check = (path.retries == 0).then_some(now);
            path.next = now + Duration::from_millis(200 << path.retries);
            path.retries = (path.retries + 1).min(4);
        }
        sign(&mut packet, self.peer_password.as_bytes(), self.hmac);
        Ok(Some((path.addr, packet)))
    }

    pub fn success(&mut self, now: Instant, source: SocketAddr, data: &[u8]) -> bool {
        let Some(path) = self.paths.iter_mut().find(|p| p.addr == source) else {
            return false;
        };
        let Some(tx) = path.transaction else {
            return false;
        };
        if data.get(8..20) != Some(tx.as_slice())
            || authenticate(data, None, self.peer_password.as_bytes(), self.hmac).is_none()
        {
            return false;
        }
        path.transaction = None;
        if path.verified.is_none() {
            path.initial_rtt = path
                .initial_check
                .take()
                .and_then(|t| now.checked_duration_since(t));
            path.next = now + Duration::from_millis(4000 + u64::from(tx[1]) * 2000 / 255);
        }
        path.verified = Some(now);
        self.select();
        true
    }

    pub fn check(&mut self, now: Instant, source: SocketAddr, data: &[u8]) -> Option<Vec<u8>> {
        if source.port() == 0 || source.ip().is_multicast() || source.ip().is_unspecified() {
            return None;
        }
        let nominated = authenticate(
            data,
            Some(self.username.as_bytes()),
            self.password.as_bytes(),
            self.hmac,
        )?;
        if self.selected.is_none() {
            if let Some(p) = self.paths.iter_mut().find(|p| p.addr == source) {
                p.nominated |= nominated;
            } else {
                if self.paths.len() >= 8 {
                    return None;
                }
                self.paths.push(Path {
                    addr: source,
                    nominated,
                    verified: None,
                    initial_check: None,
                    initial_rtt: None,
                    next: now,
                    transaction: None,
                    retries: 0,
                    hello: None,
                });
            }
            self.select();
        }

        let mut out = Vec::with_capacity(80);
        out.extend_from_slice(&[1, 1, 0, 0]);
        out.extend_from_slice(&data[4..20]);
        let (family, ip) = match source.ip() {
            std::net::IpAddr::V4(ip) => (1, ip.octets().to_vec()),
            std::net::IpAddr::V6(ip) => (2, ip.octets().to_vec()),
        };
        out.extend_from_slice(&[0, 0x20, 0, 4 + ip.len() as u8, 0, family]);
        out.extend_from_slice(&(source.port() ^ 0x2112).to_be_bytes());
        out.extend(ip.iter().zip(&data[4..20]).map(|(a, b)| a ^ b));
        sign(&mut out, self.password.as_bytes(), self.hmac);
        Some(out)
    }
}

fn sign(out: &mut Vec<u8>, password: &[u8], hmac: &dyn Sha1HmacProvider) {
    // RFC 8489: length through MESSAGE-INTEGRITY, excluding FINGERPRINT.
    let len = (out.len() + 24 - 20) as u16;
    out[2..4].copy_from_slice(&len.to_be_bytes());
    let mac = hmac.sha1_hmac(password, &[out]);
    out.extend_from_slice(&[0, 8, 0, 20]);
    out.extend_from_slice(&mac);
    out[2..4].copy_from_slice(&(len + 8).to_be_bytes());
    let crc = CRC.checksum(out) ^ XOR;
    out.extend_from_slice(&[0x80, 0x28, 0, 4]);
    out.extend_from_slice(&crc.to_be_bytes());
}

// No address, nomination or username is trusted outside the authenticated prefix.
fn authenticate(
    data: &[u8],
    username: Option<&[u8]>,
    password: &[u8],
    hmac: &dyn Sha1HmacProvider,
) -> Option<bool> {
    if !(44..=4096).contains(&data.len())
        || data[..2] != [u8::from(username.is_none()), 1]
        || data[4..8] != COOKIE
        || u16::from_be_bytes([data[2], data[3]]) as usize + 20 != data.len()
    {
        return None;
    }
    let (mut user, mut integrity, mut controlling, mut nominated) = (false, false, false, false);
    let mut mapped = false;
    let mut pos = 20;
    while pos < data.len() {
        let h = data.get(pos..pos + 4)?;
        let ty = u16::from_be_bytes([h[0], h[1]]);
        let n = u16::from_be_bytes([h[2], h[3]]) as usize;
        let value = data.get(pos + 4..pos + 4 + n)?;
        let end = pos + 4 + n.next_multiple_of(4);
        if end > data.len() || (integrity && ty != 0x8028) {
            return None;
        }
        match ty {
            0x0006 if !user && Some(value) == username => user = true,
            0x0020
                if username.is_none()
                    && !mapped
                    && matches!((n, value.get(1)), (8, Some(1)) | (20, Some(2))) =>
            {
                mapped = true
            }
            0x802a if n == 8 && !controlling => controlling = true,
            0x0025 if n == 0 && !nominated => nominated = true,
            0x0008 if n == 20 && (user || mapped) => {
                let len = ((end - 20) as u16).to_be_bytes();
                let tag = hmac.sha1_hmac(password, &[&data[..2], &len, &data[4..pos]]);
                if !bool::from(value.ct_eq(&tag)) {
                    return None;
                }
                integrity = true;
            }
            0x8028 if integrity && n == 4 && end == data.len() => {
                if (CRC.checksum(&data[..pos]) ^ XOR).to_be_bytes() != value {
                    return None;
                }
            }
            0x0024 if n == 4 => {}
            0x8028..=0x802a => return None,
            0x8000..=0xffff => {}
            _ => return None,
        }
        pos = end;
    }
    (integrity && (!nominated || controlling)).then_some(nominated)
}

pub(crate) fn validate_candidate(candidate: &str) -> Result<(), Error> {
    if candidate.len() > 2048 || candidate.contains(['\r', '\n', '\0']) {
        return Err(Error::InvalidCandidate);
    }
    let mut fields = candidate
        .strip_prefix("a=")
        .unwrap_or(candidate)
        .strip_prefix("candidate:")
        .ok_or(Error::InvalidCandidate)?
        .split_ascii_whitespace();
    if fields.next().is_none_or(|s| s.len() > 32)
        || fields.next() != Some("1")
        || !fields.next().is_some_and(|s| s.eq_ignore_ascii_case("udp"))
        || fields.next().and_then(|p| p.parse::<u32>().ok()).is_none()
        || !fields
            .next()
            .is_some_and(|s| s.parse::<std::net::IpAddr>().is_ok() || s.ends_with(".local"))
        || !fields
            .next()
            .and_then(|s| s.parse::<u16>().ok())
            .is_some_and(|p| p > 0)
        || fields.next() != Some("typ")
        || !matches!(fields.next(), Some("host" | "srflx" | "prflx" | "relay"))
    {
        return Err(Error::InvalidCandidate);
    }
    Ok(())
}
