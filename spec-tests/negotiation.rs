use lzc_rtc::{
    CloseReason, Config, Decoder, Encoder, Error, Output, Session, VideoCodec, VideoPath,
};
use std::time::{Duration, Instant};
use str0m::media::{Direction, MediaKind};
use str0m::{Candidate, RtcConfig};

fn offer(h264: bool, h265: bool, audio: bool, direction: Direction) -> String {
    let mut peer = RtcConfig::new()
        .clear_codecs()
        .enable_h264(h264)
        .enable_h265(h265)
        .enable_opus(audio, false)
        .build(Instant::now());
    peer.add_local_candidate(Candidate::host("127.0.0.1:31001".parse().unwrap(), "udp").unwrap())
        .unwrap();
    let mut change = peer.sdp_api();
    change.add_media(MediaKind::Video, direction, None, None, None);
    if audio {
        change.add_media(MediaKind::Audio, direction, None, None, None);
    }
    change.apply().unwrap().0.to_sdp_string()
}

fn config(avc: (Encoder, Decoder), hevc: (Encoder, Decoder)) -> Config {
    Config::new(
        "127.0.0.1:31002".parse().unwrap(),
        [
            VideoPath {
                codec: VideoCodec::H265,
                encoder: hevc.0,
                decoder: hevc.1,
            },
            VideoPath {
                codec: VideoCodec::H264,
                encoder: avc.0,
                decoder: avc.1,
            },
        ],
    )
}

#[test]
fn answer_uses_hardware_on_both_ends_before_codec_order() {
    let offer = offer(true, true, true, Direction::RecvOnly);
    let hw = (Encoder::Hardware, Decoder::Hardware);
    let sw = (Encoder::Software, Decoder::Hardware);
    for (avc, hevc, expected) in [
        (hw, hw, VideoCodec::H265),
        (hw, sw, VideoCodec::H264),
        (sw, hw, VideoCodec::H265),
        (hw, (Encoder::Hardware, Decoder::Unknown), VideoCodec::H264),
        (
            (Encoder::Hardware, Decoder::PowerEfficient),
            (Encoder::Hardware, Decoder::Software),
            VideoCodec::H264,
        ),
        (
            sw,
            (Encoder::Hardware, Decoder::Unsupported),
            VideoCodec::H264,
        ),
    ] {
        let (peer, answer) = Session::accept(config(avc, hevc), &offer, Instant::now()).unwrap();
        let n = peer.negotiated();
        assert_eq!(n.video.codec, expected);
        assert!(n.opus_pt.is_some() && n.rtx_pt.is_some());
        assert_eq!(answer.matches("a=sendonly").count(), 2);
        assert_eq!(answer.contains("H264/90000"), expected == VideoCodec::H264);
        assert_eq!(answer.contains("H265/90000"), expected == VideoCodec::H265);
        assert!(answer.contains("opus/48000"));
    }
}

#[test]
fn unsupported_hevc_falls_back_and_no_common_codec_fails_explicitly() {
    let hw = (Encoder::Hardware, Decoder::Unknown);
    let sdp = offer(true, false, false, Direction::RecvOnly);
    let (session, _) = Session::accept(config(hw, hw), &sdp, Instant::now()).unwrap();
    assert_eq!(session.negotiated().video.codec, VideoCodec::H264);
    assert_eq!(session.negotiated().opus_pt, None);
    let mut only_hevc = config(hw, hw);
    only_hevc.video.truncate(1);
    assert!(matches!(
        Session::accept(only_hevc, &sdp, Instant::now()),
        Err(Error::NoVideo)
    ));
}

#[test]
fn rejects_wrong_direction_and_malformed_signaling() {
    let hw = (Encoder::Hardware, Decoder::Unknown);
    let now = Instant::now();
    let sdp = offer(true, false, false, Direction::SendRecv);
    for body in ["", "bad sdp", &sdp, &"x".repeat(65537)] {
        assert!(matches!(
            Session::accept(config(hw, hw), body, now),
            Err(Error::InvalidOffer)
        ));
    }
}

#[test]
fn stalled_connection_expires_and_revocation_discards_pending_output() {
    let hw = (Encoder::Hardware, Decoder::Unknown);
    let sdp = offer(true, false, false, Direction::RecvOnly);
    let now = Instant::now();
    let (mut session, _) = Session::accept(config(hw, hw), &sdp, now).unwrap();
    assert!(matches!(
        session.handle_timeout(now),
        Err(Error::DrainRequired)
    ));
    while !matches!(session.poll_output().unwrap(), Output::Timeout(_)) {}
    assert!(
        !session
            .receive(now, "127.0.0.1:31001".parse().unwrap(), &[])
            .unwrap()
    );
    assert!(matches!(
        session.write_opus(now, vec![1]),
        Err(Error::NotConnected)
    ));
    session
        .handle_timeout(now + Duration::from_secs(9))
        .unwrap();
    assert!(matches!(
        session.poll_output().unwrap(),
        Output::Closed(CloseReason::ConnectTimeout)
    ));
    let (mut revoked, _) = Session::accept(config(hw, hw), &sdp, now).unwrap();
    revoked.close();
    assert!(matches!(
        revoked.poll_output().unwrap(),
        Output::Closed(CloseReason::Local)
    ));
    assert!(matches!(revoked.handle_timeout(now), Err(Error::Closed)));
}

#[test]
fn usable_software_fallback_survives_unknown_decoder() {
    let hw = (Encoder::Hardware, Decoder::Hardware);
    let sw = (Encoder::Software, Decoder::Unknown);
    let sdp = offer(true, true, true, Direction::RecvOnly);
    let mut cfg = config(sw, hw);
    let (mut first, _) = Session::accept(cfg.clone(), &sdp, Instant::now()).unwrap();
    assert_eq!(first.negotiated().video.codec, VideoCodec::H265);
    cfg.video = first.alternatives().to_vec();
    first.close();
    let (fallback, answer) = Session::accept(cfg, &sdp, Instant::now()).unwrap();
    assert_eq!(
        fallback.negotiated().video,
        VideoPath {
            encoder: Encoder::Software,
            decoder: Decoder::Unknown,
            codec: VideoCodec::H264,
        }
    );
    assert!(answer.contains("H264/90000"));
    assert!(fallback.alternatives().is_empty());
}

#[test]
fn webkit_hevc_defaults_apply_only_to_the_video_payload() {
    let sdp = offer(true, true, true, Direction::RecvOnly);
    let pt = sdp
        .lines()
        .find(|l| l.contains(" H265/90000"))
        .unwrap()
        .strip_prefix("a=rtpmap:")
        .unwrap()
        .split_once(' ')
        .unwrap()
        .0;
    let prefix = format!("a=fmtp:{pt} ");
    let original = sdp.lines().find(|l| l.starts_with(&prefix)).unwrap();
    let hw = (Encoder::Hardware, Decoder::Unknown);
    let webkit = sdp.replace(original, &format!("{prefix}level-id=93;tx-mode=SRST"));
    let (session, answer) = Session::accept(config(hw, hw), &webkit, Instant::now()).unwrap();
    assert_eq!(session.negotiated().video.codec, VideoCodec::H265);
    assert_eq!(session.negotiated().video_level, 93);
    assert!(answer.contains("opus/48000"));
    for unsupported in [
        "profile-id=2;level-id=93",
        "profile-id=1;tx-mode=MRST",
        "profile-space=1;profile-id=1",
        "profile-id=1;sprop-max-don-diff=8",
        "profile-id=1;profile-id=2",
        &format!("profile-id=1\r\n{prefix}profile-id=2"),
    ] {
        let body = sdp.replace(original, &format!("{prefix}{unsupported}"));
        let (fallback, answer) = Session::accept(config(hw, hw), &body, Instant::now()).unwrap();
        assert_eq!(
            fallback.negotiated().video.codec,
            VideoCodec::H264,
            "{unsupported}"
        );
        assert!(answer.contains("opus/48000") && !answer.contains("H265/90000"));
    }
}

#[test]
fn unsupported_audio_does_not_prevent_compatible_video() {
    let sdp =
        offer(true, false, true, Direction::RecvOnly).replace("opus/48000", "other-audio/48000");
    let hw = (Encoder::Hardware, Decoder::Unknown);
    let (session, answer) = Session::accept(config(hw, hw), &sdp, Instant::now()).unwrap();
    assert_eq!(session.negotiated().opus_pt, None);
    assert!(answer.contains("H264/90000"));
    assert!(!answer.contains("opus/48000"));
}

#[test]
fn crypto_preparation_never_reuses_a_peers_identity_or_ice_secret() {
    Session::prepare().unwrap();
    let hw = (Encoder::Hardware, Decoder::Unknown);
    let sdp = offer(true, true, true, Direction::RecvOnly);
    let answer = || {
        Session::accept(config(hw, hw), &sdp, Instant::now())
            .unwrap()
            .1
    };
    let (first, second) = (answer(), answer());
    for attr in ["a=fingerprint:sha-256 ", "a=ice-ufrag:", "a=ice-pwd:"] {
        let value = first.lines().find(|line| line.starts_with(attr)).unwrap();
        assert!(!second.contains(value));
    }
}
