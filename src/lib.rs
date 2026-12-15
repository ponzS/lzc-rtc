//! A send-only, single-peer WebRTC session for remote desktops.
//!
//! The host owns authentication, ICE address policy, UDP, timers and platform
//! encoders. After accepting a browser offer or applying **one** input, drain
//! [Session::poll_output] to [Output::Timeout] before applying another input.
//! Never deliver a packet outside the host's authorized network.
//!
//! See `spec-tests/loopback` for a complete socket and browser integration.

#![forbid(unsafe_code)]

mod media;
mod negotiation;
mod offer;

use negotiation::Track;
pub use negotiation::{Config, Decoder, Encoder, Negotiated, VideoCodec, VideoPath};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use str0m::bwe::BweKind;
use str0m::media::KeyframeRequestKind;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output as RtcOutput, Rtc};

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
    #[error("WebRTC transport error: {0}")]
    Transport(#[from] str0m::RtcError),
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
    /// Terminal. Stop timers and drop the session, including all cached packets.
    Closed(CloseReason),
}

/// One browser peer. It never opens a socket or starts a runtime.
pub struct Session {
    rtc: Rtc,
    config: Config,
    negotiated: Negotiated,
    alternatives: Vec<VideoPath>,
    video: Track,
    audio: Option<Track>,
    start: Instant,
    connect_by: Instant,
    connected: bool,
    closed: Option<CloseReason>,
    pending: bool,
    stats: Stats,
    report_due: bool,
    last_stats: (Instant, u64),
    video_time: Option<u64>,
    audio_time: Option<u64>,
    needs_keyframe: bool,
}

impl Session {
    /// Accept an authenticated browser offer. Returns raw answer SDP.
    pub fn accept(config: Config, offer_sdp: &str, now: Instant) -> Result<(Self, String), Error> {
        let connect_by = now
            .checked_add(config.connect_timeout)
            .ok_or(Error::InvalidConfig)?;
        let t = negotiation::accept(&config, offer_sdp, now)?;
        let session = Self {
            rtc: t.rtc,
            config,
            negotiated: t.negotiated,
            alternatives: t.alternatives,
            video: t.video,
            audio: t.audio,
            start: now,
            connect_by,
            connected: false,
            closed: None,
            pending: true,
            stats: Stats::default(),
            report_due: false,
            last_stats: (now, 0),
            video_time: None,
            audio_time: None,
            needs_keyframe: true,
        };
        Ok((session, t.answer))
    }

    pub fn negotiated(&self) -> Negotiated {
        self.negotiated
    }

    /// Remaining compatible paths in preference order. If an encoder fails, the
    /// host can exclude it and negotiate a fresh session. Never silently switch
    /// the codec inside an existing RTP stream.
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

    /// Apply a trickled browser ICE candidate after signaling authorization.
    pub fn add_remote_candidate(&mut self, candidate: &str) -> Result<(), Error> {
        self.ready()?;
        if candidate.len() > 2048 {
            return Err(Error::InvalidCandidate);
        }
        let c = Candidate::from_sdp_string(candidate.strip_prefix("a=").unwrap_or(candidate))
            .map_err(|_| Error::InvalidCandidate)?;
        if c.proto() != Protocol::Udp {
            return Err(Error::InvalidCandidate);
        }
        self.rtc.add_remote_candidate(c);
        self.pending = true;
        Ok(())
    }

    /// Unrecognized or unrelated UDP packets return false and do not change state.
    pub fn receive(
        &mut self,
        now: Instant,
        source: SocketAddr,
        data: &[u8],
    ) -> Result<bool, Error> {
        self.ready()?;
        let Ok(contents) = data.try_into() else {
            return Ok(false);
        };
        let input = Input::Receive(
            now,
            Receive {
                proto: Protocol::Udp,
                source,
                destination: self.config.local_addr,
                contents,
            },
        );
        if !self.rtc.accepts(&input) {
            return Ok(false);
        }
        self.rtc.handle_input(input)?;
        self.pending = true;
        Ok(true)
    }

    pub fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        self.ready()?;
        if !self.connected && now >= self.connect_by {
            self.stop(CloseReason::ConnectTimeout);
        } else {
            self.rtc.handle_input(Input::Timeout(now))?;
            self.pending = true;
        }
        Ok(())
    }

    /// Immediately revoke this session. No queued video, audio or RTX is emitted afterwards.
    pub fn close(&mut self) {
        self.stop(CloseReason::Local);
    }

    fn stop(&mut self, reason: CloseReason) {
        if self.closed.is_none() {
            self.closed = Some(reason);
            self.rtc.disconnect();
        }
    }

    /// Drain all outputs up to the next timeout. Do not mutate from an event callback.
    pub fn poll_output(&mut self) -> Result<Output, Error> {
        loop {
            if let Some(reason) = self.closed {
                return Ok(Output::Closed(reason));
            }
            match self.rtc.poll_output()? {
                RtcOutput::Timeout(deadline) => {
                    // PeerStats can precede MediaEgressStats in one batch.
                    // Return one coherent snapshot after processing both.
                    if std::mem::take(&mut self.report_due) {
                        return Ok(Output::Stats(self.stats));
                    }
                    self.pending = false;
                    return Ok(Output::Timeout(if self.connected {
                        deadline
                    } else {
                        deadline.min(self.connect_by)
                    }));
                }
                RtcOutput::Transmit(packet) => {
                    if packet.proto != Protocol::Udp || packet.source != self.config.local_addr {
                        return Err(Error::InvalidCandidate);
                    }
                    return Ok(Output::Transmit {
                        destination: packet.destination,
                        data: packet.contents.into(),
                    });
                }
                RtcOutput::Event(event) => {
                    if let Some(output) = self.on_event(event) {
                        return Ok(output);
                    }
                }
            }
        }
    }

    fn on_event(&mut self, event: Event) -> Option<Output> {
        match event {
            Event::Connected => {
                self.connected = true;
                Some(Output::Connected)
            }
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                self.stop(CloseReason::IceDisconnected);
                None
            }
            Event::Closed => {
                self.stop(CloseReason::Remote);
                None
            }
            Event::KeyframeRequest(k) if k.mid == self.video.mid => {
                let kind = match k.kind {
                    KeyframeRequestKind::Pli => KeyframeRequest::Pli,
                    KeyframeRequestKind::Fir => KeyframeRequest::Fir,
                };
                Some(Output::KeyframeRequested(kind))
            }
            Event::EgressBitrateEstimate(bwe) => {
                let estimate = match bwe {
                    BweKind::Twcc {
                        estimate,
                        can_probe: true,
                    }
                    | BweKind::Remb { estimate, .. } => estimate.as_u64(),
                    _ => return None,
                };
                self.stats.estimated_bps = Some(estimate);
                Some(Output::BandwidthEstimate(estimate))
            }
            Event::MediaEgressStats(s) if s.mid == self.video.mid => {
                self.stats.video_packets = s.packets;
                self.stats.video_nacks = s.nacks;
                self.stats.video_plis = s.plis;
                self.stats.video_firs = s.firs;
                None
            }
            Event::PeerStats(s) => {
                let elapsed = s.timestamp.saturating_duration_since(self.last_stats.0);
                let bytes = s.peer_bytes_tx.saturating_sub(self.last_stats.1);
                self.last_stats = (s.timestamp, s.peer_bytes_tx);
                self.stats.bytes_sent = s.peer_bytes_tx;
                self.stats.send_bps = if elapsed.is_zero() {
                    0
                } else {
                    (bytes as f64 * 8.0 / elapsed.as_secs_f64()) as u64
                };
                self.stats.rtt = s
                    .rtt
                    .or_else(|| s.selected_candidate_pair.as_ref()?.current_round_trip_time);
                self.stats.remote_addr = s.selected_candidate_pair.map(|p| p.remote.addr);
                self.stats.loss_fraction = s.egress_loss_fraction;
                self.report_due = true;
                None
            }
            _ => None,
        }
    }
}
