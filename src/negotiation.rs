use std::net::SocketAddr;
use std::time::{Duration, Instant};

use str0m::bwe::Bitrate;
use str0m::change::SdpOffer;
use str0m::format::{Codec, PayloadParams};
use str0m::media::{Direction, Mid, Pt};
use str0m::{Candidate, Rtc, RtcConfig};

use crate::Error;

/// The encoded video format. Both formats take Annex B access units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    /// Constrained Baseline, non-interleaved mode.
    H264,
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

    fn validate(&self) -> Result<(), Error> {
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

#[derive(Debug, Clone, Copy)]
pub(crate) struct Track {
    pub mid: Mid,
    pub pt: Pt,
}

pub(crate) struct Transport {
    pub rtc: Rtc,
    pub negotiated: Negotiated,
    pub video: Track,
    pub audio: Option<Track>,
    pub answer: String,
    pub alternatives: Vec<VideoPath>,
}

// Filter BEFORE creating the answer. Switching payload families after accepting
// an offer would produce a valid SDP describing the wrong encoder.
fn video_config(path: VideoPath) -> RtcConfig {
    let mut cfg = RtcConfig::new().clear_codecs().enable_opus(true, false);
    match path.codec {
        VideoCodec::H264 => {
            cfg.codec_config()
                .add_h264(108.into(), Some(109.into()), true, 0x42e01f)
        }
        VideoCodec::H265 => cfg = cfg.enable_h265(true),
    }
    cfg
}

fn compatible_paths(paths: &[VideoPath], params: &[PayloadParams]) -> Vec<(VideoPath, u8)> {
    let mut choices: Vec<_> = paths
        .iter()
        .copied()
        .filter(|p| p.decoder != Decoder::Unsupported)
        .collect();
    // Software is always an eligible fallback. Unknown decoder capability is
    // common on browsers that restrict hardware information for privacy.
    choices.sort_by_key(|p| {
        std::cmp::Reverse((
            p.encoder == Encoder::Hardware && p.decoder == Decoder::Hardware,
            p.encoder == Encoder::Hardware,
            p.decoder,
            p.codec == VideoCodec::H265,
        ))
    });
    let mut compatible = Vec::new();
    for path in choices {
        if compatible
            .iter()
            .any(|(v, _): &(VideoPath, u8)| v.codec == path.codec && v.encoder == path.encoder)
        {
            continue;
        }
        let mut cfg = video_config(path);
        let codec = match path.codec {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::H265 => Codec::H265,
        };
        for &p in params {
            let spec = p.spec();
            if spec.codec != codec
                || spec.clock_rate.get() != 90_000
                || cfg.codec_config().match_params(p).is_none()
            {
                continue;
            }
            let fmt = spec.format;
            let level = match path.codec {
                VideoCodec::H264 if fmt.packetization_mode == Some(1) => {
                    fmt.profile_level_id.unwrap_or(0x42e01f) as u8
                }
                VideoCodec::H265 if fmt.sprop_max_don_diff.unwrap_or(0) == 0 => {
                    let Some(ptl) = fmt.h265_profile_tier_level else {
                        continue;
                    };
                    if ptl.profile_id() != 1 || ptl.tier_flag() != 0 {
                        continue;
                    }
                    ptl.level_id()
                }
                _ => continue,
            };
            compatible.push((path, level));
            break;
        }
    }
    compatible
}

pub(crate) fn accept(config: &Config, offer: &str, now: Instant) -> Result<Transport, Error> {
    config.validate()?;
    let offer = crate::offer::prepare(offer)?;
    let offer = SdpOffer::from_sdp_string(&offer).map_err(|_| Error::InvalidOffer)?;
    let mut video_params = None;
    let mut has_audio = false;
    for line in &offer.media_lines {
        if line.disabled || line.direction() != Direction::RecvOnly {
            return Err(Error::InvalidOffer);
        }
        match line.typ.to_string().as_str() {
            "video" if video_params.is_none() => video_params = Some(line.rtp_params()),
            "audio" if !has_audio => {
                has_audio = true;
            }
            _ => return Err(Error::InvalidOffer),
        }
    }
    let mut paths =
        compatible_paths(&config.video, &video_params.ok_or(Error::NoVideo)?).into_iter();
    let (path, video_level) = paths.next().ok_or(Error::NoVideo)?;
    let alternatives = paths.map(|(path, _)| path).collect();
    let mut rtc = video_config(path)
        .enable_bwe(Some(Bitrate::bps(config.initial_bps)))
        .set_stats_interval(Some(config.stats_interval))
        .build(now);
    rtc.bwe()
        .set_bitrate(Bitrate::ZERO, Bitrate::bps(config.desired_bps));
    let host = Candidate::host(config.local_addr, "udp").map_err(|_| Error::InvalidConfig)?;
    rtc.add_local_candidate(host).ok_or(Error::InvalidConfig)?;
    let answer = rtc.sdp_api().accept_offer(offer)?;

    let mut video = None;
    let mut audio = None;
    let mut rtx_pt = None;
    for line in &answer.media_lines {
        if line.disabled || line.direction() != Direction::SendOnly {
            continue;
        }
        for p in line.rtp_params() {
            let track = Track {
                mid: line.mid(),
                pt: p.pt(),
            };
            match p.spec().codec {
                Codec::H264 | Codec::H265 if video.is_none() => {
                    video = Some(track);
                    rtx_pt = p.resend().map(|pt| *pt);
                }
                Codec::Opus => audio = Some(track),
                _ => {}
            }
        }
    }
    let video = video.ok_or(Error::NoVideo)?;
    if let Some(stream) = rtc.direct_api().stream_tx_by_mid(video.mid, None) {
        // Keep a short retransmit window so old screen contents do not displace fresh frames.
        stream.set_rtx_cache(1024, Duration::from_millis(500), Some(0.15));
    }
    Ok(Transport {
        rtc,
        video,
        audio,
        answer: answer.to_sdp_string(),
        alternatives,
        negotiated: Negotiated {
            video: path,
            video_level,
            video_pt: *video.pt,
            rtx_pt,
            opus_pt: audio.map(|a| *a.pt),
        },
    })
}
