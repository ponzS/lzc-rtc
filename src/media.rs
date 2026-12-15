use crate::{Error, Session, Track, VideoCodec};
use std::sync::Arc;
use std::time::Instant;
use str0m::media::{Frequency, MediaTime};

impl Session {
    /// Check before capturing/encoding. Dropping a raw frame here preserves
    /// reference continuity, unlike dropping an already encoded delta frame.
    pub fn video_ready(&mut self, now: Instant) -> bool {
        if !self.is_connected() || self.pending {
            return false;
        }
        let mut api = self.rtc.direct_api();
        let queue = api
            .stream_tx_by_mid(self.video.mid, None)
            .and_then(|s| s.queue_info());
        queue.is_none_or(|q| {
            q.byte_size() < 2 * 1024 * 1024
                && q.first_unsent().is_none_or(|first| {
                    now.saturating_duration_since(first) < self.config.max_queue_delay
                })
        })
    }

    /// Write one complete Annex B access unit in presentation order (no B frames).
    /// Pass the capture time on the same monotonic clock used for audio and ICE.
    /// An Arc from the encoder can be passed through without copying the frame.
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
        if !self.video_ready(captured) {
            self.needs_keyframe = true;
            return Err(Error::Backpressure);
        }
        let data = data.into();
        if data.is_empty() || data.len() > 8 * 1024 * 1024 {
            return Err(Error::InvalidMedia);
        }
        let independent = access_unit(codec, &data)?;
        if self.needs_keyframe && !independent {
            return Err(Error::KeyframeRequired);
        }
        let ticks = self.submit(
            self.video,
            captured,
            data,
            Frequency::NINETY_KHZ,
            self.video_time,
        )?;
        self.needs_keyframe = false;
        self.video_time = Some(ticks);
        Ok(())
    }

    /// Write one Opus packet, not an Ogg page. The RTP clock is always 48 kHz.
    pub fn write_opus(
        &mut self,
        captured: Instant,
        data: impl Into<Arc<[u8]>>,
    ) -> Result<(), Error> {
        self.ready()?;
        if !self.is_connected() {
            return Err(Error::NotConnected);
        }
        let track = self.audio.ok_or(Error::NoOpus)?;
        let data = data.into();
        if data.is_empty() || data.len() > 1100 {
            return Err(Error::InvalidMedia);
        }
        self.audio_time = Some(self.submit(
            track,
            captured,
            data,
            Frequency::FORTY_EIGHT_KHZ,
            self.audio_time,
        )?);
        Ok(())
    }

    fn submit(
        &mut self,
        track: Track,
        captured: Instant,
        data: Arc<[u8]>,
        rate: Frequency,
        previous: Option<u64>,
    ) -> Result<u64, Error> {
        let elapsed = captured
            .checked_duration_since(self.start)
            .ok_or(Error::InvalidTimestamp)?;
        let ticks = u64::try_from(elapsed.as_nanos() * u128::from(rate.get()) / 1_000_000_000)
            .map_err(|_| Error::InvalidTimestamp)?;
        if previous.is_some_and(|v| ticks <= v) {
            return Err(Error::InvalidTimestamp);
        }
        let writer = self.rtc.writer(track.mid).ok_or(Error::NotConnected)?;
        self.pending = true;
        writer.write(track.pt, captured, MediaTime::new(ticks, rate), data)?;
        Ok(ticks)
    }
}

// Inspect only the headers through the first coded slice. Never walk or copy a
// full 4K slice just to decide whether the stream can start at this frame.
fn access_unit(codec: VideoCodec, mut bytes: &[u8]) -> Result<bool, Error> {
    let (mut vps, mut sps, mut pps) = (false, false, false);
    loop {
        let nal = bytes
            .strip_prefix(&[0, 0, 0, 1])
            .or_else(|| bytes.strip_prefix(&[0, 0, 1]))
            .ok_or(Error::InvalidMedia)?;
        if nal.len() < 2 || nal[0] & 0x80 != 0 {
            return Err(Error::InvalidMedia);
        }
        match codec {
            VideoCodec::H264 => match nal[0] & 0x1f {
                1..=4 => return Ok(false),
                5 => return Ok(sps && pps),
                7 => sps = true,
                8 => pps = true,
                6 | 9..=23 => {}
                _ => return Err(Error::InvalidMedia),
            },
            VideoCodec::H265 => {
                if nal.len() < 3 || nal[1] & 7 == 0 {
                    return Err(Error::InvalidMedia);
                }
                match (nal[0] >> 1) & 0x3f {
                    16..=21 => return Ok(vps && sps && pps),
                    0..=31 => return Ok(false),
                    32 => vps = true,
                    33 => sps = true,
                    34 => pps = true,
                    35..=47 => {}
                    _ => return Err(Error::InvalidMedia),
                }
            }
        }
        let next = nal
            .windows(3)
            .position(|w| w == [0, 0, 1])
            .ok_or(Error::InvalidMedia)?;
        bytes = &nal[next..];
    }
}
