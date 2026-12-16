//! Annex B access units remain shared until the pacer needs the next packet.
//! The retransmission buffer keeps packet-sized slices, never an entire old frame.
use crate::{Error, Session, VideoCodec};
use std::{
    collections::VecDeque,
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_PAYLOAD: usize = 1150;
const MAX_FRAME: usize = 8 * 1024 * 1024;
const VIDEO_HIGH_WATER: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Payload {
    pub timestamp: u32,
    pub marker: bool,
    pub body: Vec<u8>,
}

struct Frame {
    data: Arc<[u8]>,
    codec: VideoCodec,
    nals: VecDeque<Range<usize>>,
    offset: usize,
    timestamp: u32,
    queued: Instant,
}

fn prefix(bytes: &[u8]) -> Option<usize> {
    if bytes.starts_with(&[0, 0, 0, 1]) {
        Some(4)
    } else if bytes.starts_with(&[0, 0, 1]) {
        Some(3)
    } else {
        None
    }
}

impl Frame {
    fn parse(
        data: Arc<[u8]>,
        codec: VideoCodec,
        timestamp: u32,
        queued: Instant,
    ) -> Result<(Self, bool), Error> {
        if data.len() > MAX_FRAME {
            return Err(Error::InvalidMedia);
        }
        let mut nals = VecDeque::new();
        let mut start = prefix(&data).ok_or(Error::InvalidMedia)?;
        let (mut vps, mut sps, mut pps) = (false, false, false);
        let mut independent = None;
        loop {
            let rest = &data[start..];
            let next = rest
                .windows(3)
                .position(|w| w == [0, 0, 1])
                .map(|p| start + p);
            let mut end = next.unwrap_or(data.len());
            while end > start && data[end - 1] == 0 {
                end -= 1
            }
            if nals.len() >= 4096 || end - start < 2 || data[start] & 0x80 != 0 {
                return Err(Error::InvalidMedia);
            }
            let h = data[start];
            match codec {
                VideoCodec::H264 | VideoCodec::H264Main => match h & 31 {
                    1..=4 => {
                        independent.get_or_insert(false);
                    }
                    5 => {
                        independent.get_or_insert(sps && pps);
                    }
                    7 => sps = true,
                    8 => pps = true,
                    6 | 9..=23 => {}
                    _ => return Err(Error::InvalidMedia),
                },
                VideoCodec::H265 => {
                    if end - start < 3 || data[start + 1] & 7 == 0 {
                        return Err(Error::InvalidMedia);
                    }
                    match (h >> 1) & 63 {
                        16..=21 => {
                            independent.get_or_insert(vps && sps && pps);
                        }
                        0..=31 => {
                            independent.get_or_insert(false);
                        }
                        32 => vps = true,
                        33 => sps = true,
                        34 => pps = true,
                        35..=47 => {}
                        _ => return Err(Error::InvalidMedia),
                    }
                }
            }
            nals.push_back(start..end);
            let Some(index) = next else { break };
            start = index + 3;
        }
        Ok((
            Self {
                data,
                codec,
                nals,
                offset: 0,
                timestamp,
                queued,
            },
            independent.ok_or(Error::InvalidMedia)?,
        ))
    }

    // RFC 6184 FU-A and RFC 7798 FU. Only the last packet of the access unit
    // gets the marker bit, including when parameter sets arrive in band.
    fn packet(&mut self) -> Payload {
        let nal = &self.data[self.nals[0].clone()];
        let mut body = Vec::with_capacity(nal.len().min(MAX_PAYLOAD));
        if nal.len() <= MAX_PAYLOAD {
            body.extend_from_slice(nal);
            self.offset = nal.len();
        } else {
            let start = self.offset == 0;
            let header = if self.codec == VideoCodec::H265 { 2 } else { 1 };
            if start {
                self.offset = header
            }
            let end = (self.offset + MAX_PAYLOAD - header - 1).min(nal.len());
            let flags = if start {
                0x80
            } else if end == nal.len() {
                0x40
            } else {
                0
            };
            if header == 1 {
                body.extend_from_slice(&[(nal[0] & 0xe0) | 28, flags | (nal[0] & 31)]);
            } else {
                body.extend_from_slice(&[
                    (nal[0] & 0x81) | (49 << 1),
                    nal[1],
                    flags | ((nal[0] >> 1) & 63),
                ]);
            }
            body.extend_from_slice(&nal[self.offset..end]);
            self.offset = end;
        }
        if self.offset == nal.len() {
            self.nals.pop_front();
            self.offset = 0
        }
        Payload {
            timestamp: self.timestamp,
            marker: self.nals.is_empty(),
            body,
        }
    }
}

#[derive(Default)]
pub(crate) struct Queue {
    video: VecDeque<Frame>,
    pub audio: VecDeque<Payload>,
    bytes: usize,
    video_time: Option<u64>,
    large_keyframe: Option<(u32, Instant)>,
    audio_time: Option<u64>,
}
impl Queue {
    pub fn has_video(&self) -> bool {
        !self.video.is_empty()
    }
    pub fn draining_keyframe(&self, now: Instant) -> Option<(usize, Duration)> {
        let (ts, at) = self.large_keyframe?;
        let front = self.video.front()?;
        let elapsed = now.saturating_duration_since(at);
        (front.timestamp == ts && elapsed < Duration::from_millis(155))
            .then_some((front.data.len(), elapsed))
    }
    pub fn next_video(&mut self) -> Option<Payload> {
        let packet = self.video.front_mut()?.packet();
        if packet.marker {
            self.bytes -= self.video.pop_front()?.data.len()
        }
        Some(packet)
    }
}

fn timestamp(start: Instant, at: Instant, rate: u32, previous: Option<u64>) -> Result<u64, Error> {
    let elapsed = at
        .checked_duration_since(start)
        .ok_or(Error::InvalidTimestamp)?;
    let ticks = u64::try_from(elapsed.as_nanos() * u128::from(rate) / 1_000_000_000)
        .map_err(|_| Error::InvalidTimestamp)?;
    if previous.is_some_and(|v| ticks <= v) {
        return Err(Error::InvalidTimestamp);
    }
    Ok(ticks)
}
impl Session {
    /// Check before encoding. A skipped raw frame does not break prediction.
    pub fn video_ready(&mut self, now: Instant) -> bool {
        self.is_connected()
            && !self.pending
            && self.queue.bytes < VIDEO_HIGH_WATER
            && self.queue.video.len() < 8
            && self.queue.video.front().is_none_or(|frame| {
                now.saturating_duration_since(frame.queued) < self.config.max_queue_delay
            })
    }
    /// RTP timestamp of the last accepted video access unit, in this
    /// session's 90 kHz wrapping clock. This is not a delivery receipt.
    pub fn last_video_timestamp(&self) -> Option<u32> {
        self.queue
            .video_time
            .map(|ticks| self.sender.video.base.wrapping_add(ticks as u32))
    }

    /// Submit one complete Annex B access unit in presentation order.
    pub fn write_video(
        &mut self,
        codec: VideoCodec,
        captured: Instant,
        data: impl Into<Arc<[u8]>>,
    ) -> Result<(), Error> {
        self.ready()?;
        if !self.is_connected() {
            return Err(Error::NotConnected);
        }
        if codec != self.negotiated.video.codec {
            return Err(Error::WrongCodec);
        }
        let ticks = timestamp(self.start, captured, 90000, self.queue.video_time)?;
        let ts = self.sender.video.base.wrapping_add(ticks as u32);
        let (frame, independent) = Frame::parse(data.into(), codec, ts, captured)?;
        // A fresh independent frame can safely supersede stale video, even
        // mid-fragment. Keep sequence numbers, pacing and Opus continuous.
        if !self.video_ready(captured.max(self.now)) {
            if !independent {
                self.needs_keyframe = true;
                return Err(Error::Backpressure);
            }
            self.queue.video.clear();
            self.queue.bytes = 0;
            self.sender.clear();
        }
        if self.needs_keyframe && !independent {
            return Err(Error::KeyframeRequired);
        }
        // Only one large IDR per second is eligible. Repeated keyframe
        // requests or large inter frames must not enable sustained bursts.
        let now = captured.max(self.now);
        if independent
            && frame.data.len() >= 16 * 1024
            && self
                .queue
                .large_keyframe
                .is_none_or(|(_, at)| now.saturating_duration_since(at) >= Duration::from_secs(1))
        {
            self.queue.large_keyframe = Some((ts, now));
        }
        self.queue.bytes += frame.data.len();
        self.queue.video.push_back(frame);
        self.queue.video_time = Some(ticks);
        self.needs_keyframe = false;
        self.advance(captured);
        Ok(())
    }
    /// Submit one Opus packet, with the capture clock shared by the video stream.
    pub fn write_opus(
        &mut self,
        captured: Instant,
        data: impl Into<Arc<[u8]>>,
    ) -> Result<(), Error> {
        self.ready()?;
        if !self.is_connected() {
            return Err(Error::NotConnected);
        }
        let track = self.sender.audio.as_ref().ok_or(Error::NoOpus)?;
        let body = data.into();
        if body.is_empty() || body.len() > 1100 {
            return Err(Error::InvalidMedia);
        }
        let ticks = timestamp(self.start, captured, 48000, self.queue.audio_time)?;
        let marker = self.queue.audio_time.is_none_or(|t| ticks - t > 5760);
        if self.queue.audio.len() >= 8 {
            self.queue.audio.pop_front();
        }
        self.queue.audio.push_back(Payload {
            timestamp: track.base.wrapping_add(ticks as u32),
            marker,
            body: body.to_vec(),
        });
        self.queue.audio_time = Some(ticks);
        self.advance(captured);
        Ok(())
    }
}
