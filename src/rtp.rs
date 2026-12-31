//! Pacing, sequence numbers and a bounded selective retransmission history.
use crate::{
    Error, Stats,
    bandwidth::Control,
    media::{Payload, Queue},
    negotiation::{Plan, Stream},
    secure::Keys,
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const HISTORY_AGE: Duration = Duration::from_millis(500);

pub(crate) struct Track {
    pub stream: Stream,
    pub base: u32,
    index: u64,
    pub packets: u32,
    pub octets: u32,
}
impl Track {
    fn new(stream: Stream) -> Result<Self, Error> {
        Ok(Self {
            stream,
            base: getrandom::u32().map_err(|_| Error::Crypto)?,
            index: u64::from(getrandom::u32().map_err(|_| Error::Crypto)? & 0x7fff),
            packets: 0,
            octets: 0,
        })
    }
    fn send(
        &mut self,
        keys: &mut Keys,
        feedback: &mut Control,
        now: Instant,
        p: &Payload,
    ) -> Result<Vec<u8>, Error> {
        let mut h = [0; 24];
        h[0] = 0x80;
        h[1] = self.stream.pt | if p.marker { 0x80 } else { 0 };
        h[2..4].copy_from_slice(&(self.index as u16).to_be_bytes());
        h[4..8].copy_from_slice(&p.timestamp.to_be_bytes());
        h[8..12].copy_from_slice(&self.stream.ssrc.to_be_bytes());
        let mut len = 12;
        if self.stream.twcc.is_some() || self.stream.playout.is_some() {
            h[0] |= 0x10;
            h[12..14].copy_from_slice(&[0xbe, 0xde]);
            len = 16;
            if let Some(id) = self.stream.twcc {
                h[len] = id << 4 | 1;
                h[len + 1..len + 3].copy_from_slice(&feedback.sent(now).to_be_bytes());
                len += 3;
            }
            if let Some(id) = self.stream.playout {
                h[len..len + 4].copy_from_slice(&[id << 4 | 2, 0, 0, feedback.playout_max(now)]);
                len += 4;
            }
            len = (len + 3) & !3;
            h[15] = ((len - 16) / 4) as u8;
        }
        let packet = keys.rtp(self.stream.ssrc, self.index, &h[..len], &p.body)?;
        self.index += 1;
        self.packets = self.packets.wrapping_add(1);
        self.octets = self.octets.wrapping_add(p.body.len() as u32);
        Ok(packet)
    }
}

// Without a negotiated RTX stream, resend exactly the same ciphertext.
// Re-encrypting a modified packet with the original index would reuse a nonce.
enum Repair {
    Rtx(Payload),
    Exact(Vec<u8>),
}
struct Sent {
    id: u16,
    at: Instant,
    last_repair: Option<Instant>,
    repair: Repair,
}

pub(crate) struct Sender {
    pub video: Track,
    pub audio: Option<Track>,
    pub rtx: Option<Track>,
    pub control: Control,
    history: VecDeque<Sent>,
    retries: VecDeque<u16>,
    due: Instant,
    idle_burst: bool,
    pub cname: String,
}

impl Sender {
    pub fn new(plan: &Plan, control: Control, now: Instant) -> Result<Self, Error> {
        Ok(Self {
            video: Track::new(plan.video)?,
            audio: plan.audio.map(Track::new).transpose()?,
            rtx: plan.rtx.map(Track::new).transpose()?,
            control,
            history: VecDeque::new(),
            retries: VecDeque::new(),
            due: now,
            idle_burst: false,
            cname: plan.cname.clone(),
        })
    }

    pub fn nack(&mut self, id: u16) {
        if self.retries.len() < 64 && !self.retries.contains(&id) {
            self.retries.push_back(id)
        }
    }

    pub fn deadline(&self, q: &Queue) -> Option<Instant> {
        (q.has_video() || !self.retries.is_empty()).then_some(self.due)
    }

    fn repair(&mut self, keys: &mut Keys, now: Instant) -> Result<Option<Vec<u8>>, Error> {
        while let Some(seq) = self.retries.pop_front() {
            let Some(last) = self.history.back() else {
                break;
            };
            let offset = last.id.wrapping_sub(seq) as usize;
            let Some(i) = self.history.len().checked_sub(offset + 1) else {
                continue;
            };
            let entry = &mut self.history[i];
            if entry.id != seq
                || !self.control.useful_repair(now, entry.at)
                || entry
                    .last_repair
                    .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(15))
            {
                continue;
            }
            entry.last_repair = Some(now);
            match &entry.repair {
                Repair::Rtx(p) => {
                    let track = self.rtx.as_mut().ok_or(Error::InvalidMedia)?;
                    let mut body = Vec::with_capacity(p.body.len() + 2);
                    body.extend_from_slice(&seq.to_be_bytes());
                    body.extend_from_slice(&p.body);
                    let packet = Payload {
                        timestamp: p.timestamp,
                        marker: p.marker,
                        body,
                    };
                    return track.send(keys, &mut self.control, now, &packet).map(Some);
                }
                Repair::Exact(bytes) => return Ok(Some(bytes.clone())),
            }
        }
        Ok(None)
    }

    pub fn poll(
        &mut self,
        keys: &mut Keys,
        queue: &mut Queue,
        stats: &mut Stats,
        now: Instant,
    ) -> Result<Option<Vec<u8>>, Error> {
        while self
            .history
            .front()
            .is_some_and(|sent| now.saturating_duration_since(sent.at) >= HISTORY_AGE)
        {
            self.history.pop_front();
        }
        if let Some(p) = queue.audio.pop_front() {
            let track = self.audio.as_mut().ok_or(Error::NoOpus)?;
            return track.send(keys, &mut self.control, now, &p).map(Some);
        }
        if now < self.due {
            return Ok(None);
        }
        let draining = if self.retries.is_empty() {
            queue.draining_keyframe(now)
        } else {
            None
        };
        let burst = self.audio.is_none()
            && self.retries.is_empty()
            && self.control.short_path(now, stats.loss_fraction);
        let bytes = if let Some(repair) = self.repair(keys, now)? {
            stats.video_retransmits += 1;
            self.control.repair_sent(now);
            self.idle_burst = false;
            repair
        } else if let Some(packet) = queue.next_video() {
            // Only the first short burst after silence may use the saved
            // time. Steady scrolling and retransmissions keep normal pacing.
            if now.saturating_duration_since(self.due) >= Duration::from_millis(250) {
                self.idle_burst = true;
            }
            let id = self.video.index as u16;
            let bytes = self.video.send(keys, &mut self.control, now, &packet)?;
            if self.history.len() >= 1024 {
                self.history.pop_front();
            }
            let complete = packet.marker;
            let repair = if self.rtx.is_some() {
                Repair::Rtx(packet)
            } else {
                Repair::Exact(bytes.clone())
            };
            self.history.push_back(Sent {
                id,
                at: now,
                repair,
                last_repair: None,
            });
            self.control.video_sent(bytes.len(), complete);
            stats.video_packets += 1;
            bytes
        } else {
            return Ok(None);
        };
        // Bounded catch-up after waking late. Reserve headroom to drain
        // keyframes while the host adapts frame size to the measured rate.
        let bps = self.control.pacing_bps(now, stats.loss_fraction, draining);
        let bps = if burst {
            bps.max(self.control.rate.saturating_mul(5) / 2)
        } else {
            bps
        };
        let delay = Duration::from_nanos((bytes.len() as u64 * 8_000_000_000 / bps).max(1));
        let credit = if stats.video_packets <= 3 {
            Duration::from_millis(5)
        } else if burst {
            // Recover the idle part of each frame period. Debit every RTP packet.
            Duration::from_nanos((96 * 1024 * 8_000_000_000u64 / bps).min(32_000_000))
        } else if self.idle_burst {
            self.control.video_credit(now, bps, stats.loss_fraction)
        } else {
            Duration::from_millis(2)
        };
        self.due = self.due.max(now.checked_sub(credit).unwrap_or(now)) + delay;
        if self.due >= now || !queue.has_video() {
            self.idle_burst = false;
        }
        Ok(Some(bytes))
    }

    pub fn clear(&mut self) {
        self.idle_burst = false;
        self.retries.clear();
        self.history.clear();
    }
}
