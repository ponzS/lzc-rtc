//! A send-only, single-peer WebRTC session for remote desktops.
//!
//! The host owns authentication, ICE address policy, UDP, timers and platform
//! encoders. After accepting a browser offer or applying **one** input, drain
//! [Session::poll_output] to [Output::Timeout] before applying another input.
//! Never deliver a packet outside the host's authorized network.
//!
//! See `spec-tests/loopback` for a complete socket and browser integration.

#![forbid(unsafe_code)]

mod bandwidth;
#[cfg(feature = "data-channel")]
mod data;
mod ice;
mod media;
mod negotiation;
mod offer;
mod rtcp;
mod rtp;
mod secure;

pub use negotiation::{Config, Decoder, Encoder, Negotiated, VideoCodec, VideoPath};
use secure::{Handshake, HandshakeEvent};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid local endpoint, bandwidth or timer configuration")]
    InvalidConfig,
    #[error("expected a recvonly video offer with at most one recvonly audio track")]
    InvalidOffer,
    #[error("no mutually supported video encoder and decoder path")]
    NoVideo,
    #[error("Opus was not negotiated")]
    NoOpus,
    #[error("expected a UDP ICE candidate")]
    InvalidCandidate,
    #[error("session is closed")]
    Closed,
    #[error("drain poll_output to Timeout before submitting the next input")]
    DrainRequired,
    #[error("DTLS is not connected")]
    NotConnected,
    #[error("codec does not match the selected video path")]
    WrongCodec,
    #[error("expected one Annex B access unit or one MTU-sized Opus packet")]
    InvalidMedia,
    #[error("send a random access frame with in-band parameter sets")]
    KeyframeRequired,
    #[error("video queue is full, resume on a fresh keyframe")]
    Backpressure,
    #[error("media time must start at or after session creation and advance on its RTP clock")]
    InvalidTimestamp,
    #[error("platform cryptography or random source unavailable")]
    Crypto,
    #[error("DTLS peer certificate does not match the authorized SDP")]
    PeerFingerprint,
    #[error("DTLS transport error: {0}")]
    Transport(#[from] dimpl::Error),
}

/// Connection end reasons for the host's fallback policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Local,
    Remote,
    ConnectTimeout,
    IceDisconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyframeRequest {
    Pli,
    Fir,
}

/// A snapshot of real transport feedback. Missing measurements stay unknown.
#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub remote_addr: Option<SocketAddr>,
    pub rtt: Option<Duration>,
    pub loss_fraction: Option<f32>,
    pub bytes_sent: u64,
    /// Measured UDP payload bits per second, including control and retransmissions.
    pub send_bps: u64,
    pub estimated_bps: Option<u64>,
    pub video_packets: u64,
    pub video_nacks: u64,
    pub video_retransmits: u64,
    pub video_plis: u64,
    pub video_firs: u64,
}

#[derive(Debug)]
#[must_use]
pub enum Output {
    /// Send via the bound UDP socket after applying the caller's route policy.
    Transmit {
        destination: SocketAddr,
        data: Vec<u8>,
    },
    /// Arm a monotonic timer. A new input invalidates the previous deadline.
    Timeout(Instant),
    /// DTLS is ready. Request a fresh random access frame from the encoder.
    Connected,
    KeyframeRequested(KeyframeRequest),
    /// Total available bandwidth in bits/s, not a video-only budget.
    BandwidthEstimate(u64),
    Stats(Stats),
    /// Authenticated application data on a negotiated stream. The caller
    /// must authorize the action and validate the message before use.
    #[cfg(feature = "data-channel")]
    Data {
        stream: u16,
        data: Vec<u8>,
    },
    /// Terminal. Stop timers and drop the session, including all cached packets.
    Closed(CloseReason),
}

/// One browser peer. It never opens a socket or starts a runtime.
pub struct Session {
    config: Config,
    negotiated: Negotiated,
    alternatives: Vec<VideoPath>,
    ice: ice::Ice,
    secure: Handshake,
    #[cfg(feature = "data-channel")]
    channels: Option<Box<data::Channels>>,
    fingerprint: [u8; 32],
    sender: rtp::Sender,
    queue: media::Queue,
    reports: rtcp::Reports,
    response: Option<(SocketAddr, Vec<u8>)>,
    start: Instant,
    now: Instant,
    connect_by: Instant,
    pending: bool,
    connected: bool,
    closed: Option<CloseReason>,
    needs_keyframe: bool,
    stats: Stats,
    last_stats: (Instant, u64),
    next_report: Instant,
    audio_report: bool,
}
impl Session {
    /// Optional, at host startup. Validate the platform crypto backend ahead
    /// of the first offer. No private key, certificate or session is cached.
    pub fn prepare() -> Result<(), Error> {
        secure::dtls_config().map(drop)
    }

    /// Accept an authenticated offer from a full ICE browser.
    pub fn accept(config: Config, offer_sdp: &str, now: Instant) -> Result<(Self, String), Error> {
        config.validate()?;
        let connect_by = now
            .checked_add(config.connect_timeout)
            .ok_or(Error::InvalidConfig)?;
        now.checked_add(config.stats_interval)
            .ok_or(Error::InvalidConfig)?;
        let sections = offer::parse(offer_sdp)?;
        let mut secure = Handshake::new(now)?;
        let plan = negotiation::select(&config, &sections, &secure.fingerprint)?;
        secure.dtls.set_active(plan.active);
        let control = bandwidth::Control::new(now, config.initial_bps, config.desired_bps);
        let sender = rtp::Sender::new(&plan, control, now)?;
        let ice = ice::Ice::new(
            plan.username,
            plan.password,
            plan.peer_password,
            secure.provider.sha1_hmac_provider,
        )?;
        Ok((
            Self {
                config,
                negotiated: plan.selected,
                alternatives: plan.alternatives,
                ice,
                secure,
                #[cfg(feature = "data-channel")]
                channels: (!plan.active && sections.iter().any(|s| s.data))
                    .then(data::Channels::new),
                fingerprint: plan.fingerprint,
                sender,
                queue: media::Queue::default(),
                reports: rtcp::Reports::default(),
                response: None,
                start: now,
                now,
                connect_by,
                pending: true,
                connected: false,
                closed: None,
                needs_keyframe: true,
                stats: Stats::default(),
                last_stats: (now, 0),
                next_report: now,
                audio_report: false,
            },
            plan.answer,
        ))
    }

    pub fn negotiated(&self) -> Negotiated {
        self.negotiated
    }
    /// Exclude a failed encoder and use the remaining paths to renegotiate.
    pub fn alternatives(&self) -> &[VideoPath] {
        &self.alternatives
    }
    pub fn is_connected(&self) -> bool {
        self.connected && self.closed.is_none()
    }

    fn ready(&self) -> Result<(), Error> {
        if self.closed.is_some() {
            return Err(Error::Closed);
        }
        if self.pending {
            return Err(Error::DrainRequired);
        }
        Ok(())
    }
    fn advance(&mut self, now: Instant) {
        self.now = self.now.max(now);
        self.pending = true;
        if !self.connected && self.now >= self.connect_by {
            self.stop(CloseReason::ConnectTimeout)
        } else if self.ice.expires().is_some_and(|t| self.now >= t) {
            self.stop(CloseReason::IceDisconnected)
        }
    }
    /// Validate a trickled UDP hint. Use the source of the authenticated
    /// nomination, including peer-reflexive addresses, not the advertised address.
    pub fn add_remote_candidate(&mut self, candidate: &str) -> Result<(), Error> {
        self.ready()?;
        ice::validate_candidate(candidate)?;
        self.pending = true;
        Ok(())
    }

    /// Returns false for unrelated or unauthenticated traffic.
    pub fn receive(
        &mut self,
        now: Instant,
        source: SocketAddr,
        data: &[u8],
    ) -> Result<bool, Error> {
        self.ready()?;
        if self.ice.expires().is_some_and(|t| now >= t)
            || (!self.connected && now >= self.connect_by)
        {
            self.advance(now);
            return Ok(false);
        }
        if matches!(data.first(), Some(0 | 1)) {
            if data[0] == 0 {
                let Some(reply) = self.ice.check(now, source, data) else {
                    return Ok(false);
                };
                self.response = Some((source, reply));
            } else if !self.ice.success(now, source, data) {
                return Ok(false);
            }
            // dimpl seeds the handshake on its first clock tick. Do this
            // exactly once, after ICE nomination and before any DTLS input.
            if self.stats.remote_addr.is_none() && self.ice.address().is_some() {
                if let Err(error) = self.secure.dtls.handle_timeout(self.now.max(now)) {
                    self.stop(CloseReason::Remote);
                    return Err(error.into());
                }
                self.stats.remote_addr = self.ice.address();
                if !self.secure.dtls.is_active()
                    && let Some(hello) = self.ice.take_hello()
                    && let Err(error) = self.secure.dtls.handle_packet(&hello)
                {
                    self.stop(CloseReason::Remote);
                    return Err(error.into());
                }
            }
        } else if self.ice.address() != Some(source) {
            if !self.ice.remember_hello(source, data) {
                return Ok(false);
            }
        } else if matches!(data.first(), Some(20..=63)) && (13..=18432).contains(&data.len()) {
            if let Err(e) = self.secure.dtls.handle_packet(data) {
                self.stop(CloseReason::Remote);
                return Err(e.into());
            }
        } else if self.connected
            && data.first().is_some_and(|b| b >> 6 == 2)
            && matches!(data.get(1), Some(192..=223))
        {
            let Some(packet) = self.secure.keys.as_mut().and_then(|k| k.receive(data)) else {
                return Ok(false);
            };
            if self
                .reports
                .receive(&packet, now, &mut self.sender, &mut self.stats)
            {
                self.stop(CloseReason::Remote);
            }
        } else {
            return Ok(false);
        }
        self.advance(now);
        Ok(true)
    }
    pub fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.ready()?;
        self.advance(now);
        if self.closed.is_none()
            && self.secure.deadline.is_some_and(|t| t <= self.now)
            && let Err(e) = self.secure.dtls.handle_timeout(self.now)
        {
            self.stop(CloseReason::Remote);
            return Err(e.into());
        }
        Ok(())
    }
    /// Revoke the session immediately, including already queued frames and retries.
    pub fn close(&mut self) {
        self.stop(CloseReason::Local)
    }
    fn stop(&mut self, reason: CloseReason) {
        self.closed.get_or_insert(reason);
        self.response = None;
        self.queue = media::Queue::default();
        self.sender.clear();
        #[cfg(feature = "data-channel")]
        {
            self.channels = None;
        }
        self.secure.keys = None;
    }
    fn emit(&mut self, destination: SocketAddr, data: Vec<u8>) -> Output {
        self.stats.bytes_sent += data.len() as u64;
        Output::Transmit { destination, data }
    }
    fn timeout(&mut self, deadline: Instant) -> Output {
        self.pending = false;
        Output::Timeout(deadline)
    }

    /// Drain until a deadline or terminal close. No packet is sent by the library.
    pub fn poll_output(&mut self) -> Result<Output, Error> {
        let result = self.poll();
        if result.is_err() {
            self.stop(CloseReason::Remote)
        }
        result
    }
    fn poll(&mut self) -> Result<Output, Error> {
        if let Some(reason) = self.closed {
            return Ok(Output::Closed(reason));
        }
        if let Some((dest, reply)) = self.response.take() {
            return Ok(self.emit(dest, reply));
        }
        if let Some((dest, check)) = self.ice.poll(self.now)? {
            return Ok(self.emit(dest, check));
        }
        let check_due = self.ice.deadline();
        let Some(peer) = self.ice.address() else {
            return Ok(self.timeout(self.connect_by.min(check_due.unwrap_or(self.connect_by))));
        };
        // Without application data only one handshake event is needed.
        #[cfg_attr(not(feature = "data-channel"), allow(clippy::never_loop))]
        loop {
            match self.secure.poll(&self.fingerprint)? {
                #[cfg(feature = "data-channel")]
                HandshakeEvent::Application(bytes) => {
                    if let Some(c) = self.channels.as_mut() {
                        c.receive(self.now, peer, bytes);
                    }
                    continue;
                }
                HandshakeEvent::Packet(bytes) => return Ok(self.emit(peer, bytes)),
                HandshakeEvent::Closed => {
                    self.stop(CloseReason::Remote);
                    return Ok(Output::Closed(CloseReason::Remote));
                }
                HandshakeEvent::Wait => {}
            }
            #[cfg(feature = "data-channel")]
            if self.secure.connected()
                && let Some(c) = self.channels.as_mut()
            {
                match c.drive(self.now, &mut self.secure.dtls) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(()) => self.channels = None,
                }
            }
            break;
        }
        let mut deadline = self.ice.expires().unwrap_or(self.connect_by);
        if let Some(t) = check_due {
            deadline = deadline.min(t);
        }
        if let Some(t) = self.secure.deadline {
            deadline = deadline.min(t)
        }
        if !self.connected {
            if !self.secure.connected() {
                return Ok(self.timeout(deadline.min(self.connect_by)));
            }
            self.connected = true;
            if let Some(rtt) = self.ice.initial_rtt()
                && let Some(rate) = self.sender.control.start_path(self.now, rtt)
            {
                self.stats.estimated_bps = Some(rate);
                self.reports.estimate = Some(rate);
            }
            self.next_report = self.now + Duration::from_millis(250);
            return Ok(Output::Connected);
        }
        #[cfg(feature = "data-channel")]
        if let Some(c) = self.channels.as_mut() {
            if let Some((stream, data)) = c.take() {
                return Ok(Output::Data { stream, data });
            }
            if let Some(due) = c.deadline() {
                deadline = deadline.min(due);
            }
        }
        if let Some(kind) = self.reports.request.take() {
            return Ok(Output::KeyframeRequested(kind));
        }
        if let Some(bps) = self.reports.estimate.take() {
            return Ok(Output::BandwidthEstimate(bps));
        }
        let keys = self.secure.keys.as_mut().ok_or(Error::Crypto)?;
        if self.now >= self.next_report || self.audio_report {
            let report = if self.audio_report {
                self.audio_report = false;
                self.sender.audio.as_ref().map(|track| (track, 48000))
            } else {
                self.next_report = self.now + Duration::from_millis(500);
                self.audio_report = self.sender.audio.as_ref().is_some_and(|a| a.packets > 0);
                Some((&self.sender.video, 90000))
            };
            if let Some((track, hz)) = report
                && track.packets > 0
            {
                let report =
                    self.reports
                        .sender_report(track, &self.sender.cname, self.now, self.start, hz);
                let bytes = keys.control(track.stream.ssrc, &report)?;
                return Ok(self.emit(peer, bytes));
            }
        }
        if let Some(bytes) = self
            .sender
            .poll(keys, &mut self.queue, &mut self.stats, self.now)?
        {
            return Ok(self.emit(peer, bytes));
        }
        let elapsed = self.now.saturating_duration_since(self.last_stats.0);
        if elapsed >= self.config.stats_interval {
            let bytes = self.stats.bytes_sent - self.last_stats.1;
            self.stats.send_bps = (bytes as f64 * 8. / elapsed.as_secs_f64()) as u64;
            self.last_stats = (self.now, self.stats.bytes_sent);
            return Ok(Output::Stats(self.stats));
        }
        deadline = deadline
            .min(self.next_report)
            .min(self.last_stats.0 + self.config.stats_interval);
        if let Some(due) = self.sender.deadline(&self.queue) {
            deadline = deadline.min(due)
        }
        Ok(self.timeout(deadline))
    }
}
