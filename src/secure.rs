//! DTLS-SRTP (RFC 5764), AES-CM/HMAC (RFC 3711), AEAD (RFC 7714).
//! Only the framing and per-stream state live here. Cipher, digest, DTLS
//! and certificate operations always go through the platform provider.
use crate::Error;
use dimpl::{Dtls, Output as DtlsOutput, SrtpProfile};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
#[cfg(target_vendor = "apple")]
use str0m_apple_crypto as platform;
#[cfg(not(any(target_vendor = "apple", target_os = "windows")))]
use str0m_aws_lc_rs as platform;
use str0m_proto::crypto::{
    AeadAes128Gcm as Gcm, AeadAes128GcmCipher, AeadAes256GcmCipher, Aes128CmSha1_80 as Cm,
    Aes128CmSha1_80Cipher, CryptoProvider, Sha1HmacProvider,
};
#[cfg(target_os = "windows")]
use str0m_wincrypto as platform;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub(crate) struct Handshake {
    pub provider: CryptoProvider,
    pub dtls: Dtls,
    pub fingerprint: [u8; 32],
    pub deadline: Option<Instant>,
    verified: bool,
    finished: bool,
    pub keys: Option<Keys>,
}
pub(crate) enum HandshakeEvent {
    Packet(Vec<u8>),
    #[cfg(feature = "data-channel")]
    Application(Vec<u8>),
    Wait,
    Closed,
}

// A provider self-test exercises real key exchanges. Share only the immutable,
// validated configuration. Each peer gets fresh certificate and DTLS state.
// A transient initialization failure never poisons subsequent attempts.
pub(crate) fn dtls_config() -> Result<Arc<dimpl::Config>, Error> {
    static CONFIG: OnceLock<Arc<dimpl::Config>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(Arc::clone(config));
    }
    let config = dimpl::Config::builder()
        .with_crypto_provider(platform::dimpl_crypto_provider())
        // The nominated source has already returned a fresh, authenticated
        // ICE challenge. DTLS gets no input before that round trip succeeds.
        .use_server_cookie(false)
        .mtu(1200)
        .build()
        .map_err(|_| Error::Crypto)?;
    Ok(Arc::clone(CONFIG.get_or_init(|| Arc::new(config))))
}

impl Handshake {
    pub fn new(now: Instant) -> Result<Self, Error> {
        let provider = platform::default_provider();
        let cert = provider
            .dtls_provider
            .generate_certificate()
            .ok_or(Error::Crypto)?;
        let fingerprint = provider.sha256_provider.sha256(&cert.certificate);
        let dtls = Dtls::new_12(dtls_config()?, cert, now);
        Ok(Self {
            provider,
            dtls,
            fingerprint,
            deadline: None,
            verified: false,
            finished: false,
            keys: None,
        })
    }
    pub fn connected(&self) -> bool {
        self.verified && self.finished && self.keys.is_some()
    }
    pub fn poll(&mut self, peer: &[u8; 32]) -> Result<HandshakeEvent, Error> {
        let mut buf = [0; 2048];
        loop {
            match self.dtls.poll_output(&mut buf) {
                DtlsOutput::Packet(b) => return Ok(HandshakeEvent::Packet(b.to_vec())),
                DtlsOutput::Timeout(t) => {
                    self.deadline = Some(t);
                    return Ok(HandshakeEvent::Wait);
                }
                DtlsOutput::PeerCert(cert) => {
                    let hash = self.provider.sha256_provider.sha256(cert);
                    if !bool::from(hash.ct_eq(peer)) {
                        return Err(Error::PeerFingerprint);
                    }
                    self.verified = true;
                }
                DtlsOutput::Connected => self.finished = true,
                DtlsOutput::KeyingMaterial(k, profile) => {
                    if self.keys.is_some() {
                        return Err(Error::Crypto);
                    }
                    self.keys = Some(Keys::new(
                        &self.provider,
                        &k,
                        profile,
                        self.dtls.is_active(),
                    )?);
                }
                DtlsOutput::CloseNotify => return Ok(HandshakeEvent::Closed),
                DtlsOutput::ApplicationData(_bytes) =>
                {
                    #[cfg(feature = "data-channel")]
                    if self.connected() {
                        return Ok(HandshakeEvent::Application(_bytes.to_vec()));
                    }
                }
                _ => return Err(Error::Crypto),
            }
        }
    }
}

// KDR=0. The master salt occupies the high bytes, byte 7 is the SRTP
// derivation label. Only the 20 and 32 byte outputs require a second block.
fn expand<const N: usize>(c: &CryptoProvider, key: &[u8], salt: &[u8], label: u8) -> [u8; N] {
    let mut block = [0; 16];
    block[..salt.len()].copy_from_slice(salt);
    block[7] ^= label;
    let mut result = [0; N];
    for (i, part) in result.chunks_mut(16).enumerate() {
        block[15] = i as u8;
        // Windows CNG also writes a padding block. Use only the first block.
        let mut out = Zeroizing::new([0; 32]);
        if key.len() == 16 {
            c.srtp_provider
                .srtp_aes_128_ecb_round(key, &block, &mut out[..]);
        } else {
            c.srtp_provider
                .srtp_aes_256_ecb_round(key, &block, &mut out[..]);
        }
        part.copy_from_slice(&out[..part.len()]);
    }
    result
}

enum Cipher {
    Counter {
        aes: Box<dyn Aes128CmSha1_80Cipher>,
        salt: [u8; 14],
        auth: Zeroizing<[u8; 20]>,
        mac: &'static dyn Sha1HmacProvider,
    },
    Gcm128(Box<dyn AeadAes128GcmCipher>, [u8; 12]),
    Gcm256(Box<dyn AeadAes256GcmCipher>, [u8; 12]),
}
impl Cipher {
    fn derive(c: &CryptoProvider, key: &[u8], salt: &[u8], label: u8, send: bool) -> Self {
        let aes = c.srtp_provider;
        if salt.len() == 14 {
            Self::Counter {
                aes: aes
                    .aes_128_cm_sha1_80()
                    .create_cipher(expand(c, key, salt, label), send),
                salt: expand(c, key, salt, label + 2),
                auth: Zeroizing::new(expand(c, key, salt, label + 1)),
                mac: c.sha1_hmac_provider,
            }
        } else if key.len() == 16 {
            Self::Gcm128(
                aes.aead_aes_128_gcm()
                    .create_cipher(expand(c, key, salt, label), send),
                expand(c, key, salt, label + 2),
            )
        } else {
            Self::Gcm256(
                aes.aead_aes_256_gcm()
                    .create_cipher(expand(c, key, salt, label), send),
                expand(c, key, salt, label + 2),
            )
        }
    }
    fn seal(
        &mut self,
        ssrc: u32,
        index: u64,
        header: &[u8],
        body: &[u8],
        control: bool,
    ) -> Result<Vec<u8>, Error> {
        let h = header.len();
        let n = h + body.len();
        let mut out = vec![0; n + if control { 20 } else { 16 }];
        out[..h].copy_from_slice(header);
        let trailer = (index as u32 | 0x8000_0000).to_be_bytes();
        if let Cipher::Counter {
            aes,
            salt,
            auth,
            mac,
        } = self
        {
            let iv = Cm::rtp_iv(*salt, ssrc, index);
            aes.encrypt(&iv, body, &mut out[h..])
                .map_err(|_| Error::Crypto)?;
            let hmac = |k: &[u8], p: &[&[u8]]| mac.sha1_hmac(k, p);
            if control {
                out[n..n + 4].copy_from_slice(&trailer);
                Cm::rtcp_hmac(hmac, &auth[..], &mut out, n + 4);
                out.truncate(n + 14);
            } else {
                Cm::rtp_hmac(hmac, &auth[..], &mut out, index, n);
                out.truncate(n + 10);
            }
            return Ok(out);
        }
        let mut rtcp_aad = [0; 12];
        let aad = if control {
            rtcp_aad[..8].copy_from_slice(header);
            rtcp_aad[8..].copy_from_slice(&trailer);
            out[n + 16..].copy_from_slice(&trailer);
            &rtcp_aad[..]
        } else {
            header
        };
        let iv = |salt| {
            if control {
                Gcm::rtcp_iv(salt, ssrc, index as u32)
            } else {
                Gcm::rtp_iv(salt, ssrc, (index >> 16) as u32, index as u16)
            }
        };
        match self {
            Cipher::Gcm128(aes, salt) => aes.encrypt(&iv(*salt), aad, body, &mut out[h..n + 16]),
            Cipher::Gcm256(aes, salt) => aes.encrypt(&iv(*salt), aad, body, &mut out[h..n + 16]),
            Cipher::Counter { .. } => unreachable!(),
        }
        .map_err(|_| Error::Crypto)?;
        Ok(out)
    }

    fn open_control(&mut self, p: &[u8], ssrc: u32) -> Option<(u32, Vec<u8>)> {
        let cm = matches!(self, Cipher::Counter { .. });
        let n = p.len().checked_sub(if cm { 14 } else { 20 })?;
        if n < 8 {
            return None;
        }
        let end = if cm { n } else { n + 16 };
        let trailer = &p[end..end + 4];
        let index = u32::from_be_bytes(trailer.try_into().ok()?);
        if index >> 31 == 0 {
            return None;
        }
        let index = index & 0x7fff_ffff;
        let mut out = vec![0; n + if cm { 16 } else { 0 }];
        out[..8].copy_from_slice(&p[..8]);
        let aad = [&p[..8], trailer];
        match self {
            Cipher::Counter {
                aes,
                salt,
                auth,
                mac,
            } => {
                if !Cm::rtcp_verify(
                    |k, b| mac.sha1_hmac(k, b),
                    &auth[..],
                    &p[..end + 4],
                    &p[end + 4..],
                ) {
                    return None;
                }
                let iv = Cm::rtp_iv(*salt, ssrc, u64::from(index));
                aes.decrypt(&iv, &p[8..n], &mut out[8..]).ok()?;
                out.truncate(n);
            }
            Cipher::Gcm128(aes, salt) => {
                aes.decrypt(
                    &Gcm::rtcp_iv(*salt, ssrc, index),
                    &aad,
                    &p[8..end],
                    &mut out[8..],
                )
                .ok()?;
            }
            Cipher::Gcm256(aes, salt) => {
                aes.decrypt(
                    &Gcm::rtcp_iv(*salt, ssrc, index),
                    &aad,
                    &p[8..end],
                    &mut out[8..],
                )
                .ok()?;
            }
        }
        Some((index, out))
    }
}

#[derive(Default)]
struct Replay {
    highest: u32,
    seen: u64,
}
impl Replay {
    fn accept(&mut self, index: u32) -> bool {
        if index > self.highest {
            self.seen = self.seen.checked_shl(index - self.highest).unwrap_or(0);
            self.highest = index;
        }
        let Some(bit) = 1u64.checked_shl(self.highest - index) else {
            return false;
        };
        if self.seen & bit != 0 {
            return false;
        }
        self.seen |= bit;
        true
    }
}

pub(crate) struct Keys {
    rtp: Cipher,
    tx: Cipher,
    rx: Cipher,
    index: u32,
    replay: Vec<(u32, Replay)>,
}
impl Keys {
    fn new(
        c: &CryptoProvider,
        material: &[u8],
        profile: SrtpProfile,
        client: bool,
    ) -> Result<Self, Error> {
        let (k, s) = match profile {
            SrtpProfile::AES128_CM_SHA1_80 => (16, 14),
            SrtpProfile::AEAD_AES_128_GCM => (16, 12),
            SrtpProfile::AEAD_AES_256_GCM => (32, 12),
            _ => return Err(Error::Crypto),
        };
        if material.len() != 2 * (k + s) {
            return Err(Error::Crypto);
        }
        let cipher = |send: bool, label| {
            let side = usize::from(client != send);
            let start = side * k;
            let salt = 2 * k + side * s;
            Cipher::derive(
                c,
                &material[start..start + k],
                &material[salt..salt + s],
                label,
                send,
            )
        };
        Ok(Self {
            rtp: cipher(true, 0),
            tx: cipher(true, 3),
            rx: cipher(false, 3),
            index: 0,
            replay: Vec::new(),
        })
    }
    pub fn rtp(
        &mut self,
        ssrc: u32,
        index: u64,
        header: &[u8],
        body: &[u8],
    ) -> Result<Vec<u8>, Error> {
        if index >= 1 << 48 {
            return Err(Error::Crypto);
        }
        self.rtp.seal(ssrc, index, header, body, false)
    }
    pub fn control(&mut self, ssrc: u32, body: &[u8]) -> Result<Vec<u8>, Error> {
        if self.index >= 1 << 31 {
            return Err(Error::Crypto);
        }
        let index = self.index;
        self.index += 1;
        self.tx
            .seal(ssrc, index.into(), &body[..8], &body[8..], true)
    }
    pub fn receive(&mut self, p: &[u8]) -> Option<Vec<u8>> {
        // Bound cryptographic work and provider scratch space.
        if !(22..=2048).contains(&p.len()) {
            return None;
        }
        let ssrc = u32::from_be_bytes(p[4..8].try_into().ok()?);
        let (ix, body) = self.rx.open_control(p, ssrc)?;
        let state = if let Some((_, v)) = self.replay.iter_mut().find(|(s, _)| *s == ssrc) {
            v
        } else {
            if self.replay.len() >= 8 {
                return None;
            }
            self.replay.push((ssrc, Replay::default()));
            &mut self.replay.last_mut()?.1
        };
        state.accept(ix).then_some(body)
    }
}

#[cfg(test)]
#[path = "../spec-tests/crypto.rs"]
mod tests;
