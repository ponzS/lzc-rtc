//! Two complete WebRTC endpoints over real UDP on loopback. The loss tests
//! drop real encrypted datagrams without manufacturing RTCP or plaintext RTP.
use lzc_rtc::{
    CloseReason, Config, Decoder, Encoder, Error, KeyframeRequest, Output, Session, Stats,
    VideoCodec, VideoPath,
};
use std::io::ErrorKind;
use std::net::UdpSocket;
use std::time::{Duration, Instant};
use str0m::change::SdpAnswer;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output as PeerOutput, Rtc, RtcConfig};

// First frame of the moving pattern produced by spec-tests/vt-sample.m.
const IDR: &[u8] = include_bytes!("fixtures/desktop-idr.h264");

struct Pair {
    sender: Session,
    receiver: Rtc,
    tx: UdpSocket,
    rx: UdpSocket,
    mid: Mid,
    drop_at: Option<usize>,
    burst: usize,
    data_packets: usize,
    last_rtp_time: Option<u32>,
    missing: Vec<u16>,
    rtx: bool,
    repaired: bool,
    pli: bool,
    bwe: bool,
    stats: Stats,
}

impl Pair {
    fn begin(tamper: bool) -> Self {
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.set_nonblocking(true).unwrap();
        rx.set_nonblocking(true).unwrap();
        let start = Instant::now();
        let mut receiver = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .build(start);
        receiver
            .add_local_candidate(Candidate::host(rx.local_addr().unwrap(), "udp").unwrap())
            .unwrap();
        let mut api = receiver.sdp_api();
        let mid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = api.apply().unwrap();
        let cfg = Config::new(
            tx.local_addr().unwrap(),
            [VideoPath {
                codec: VideoCodec::H264,
                encoder: Encoder::Hardware,
                decoder: Decoder::Unknown,
            }],
        );
        let mut sdp = offer.to_sdp_string();
        if tamper {
            let prefix = "a=fingerprint:sha-256 ";
            let start = sdp.find(prefix).unwrap() + prefix.len();
            let other = if &sdp[start..start + 2] == "00" {
                "01"
            } else {
                "00"
            };
            sdp.replace_range(start..start + 2, other);
        }
        let (sender, answer) = Session::accept(cfg, &sdp, start).unwrap();
        receiver
            .sdp_api()
            .accept_answer(pending, SdpAnswer::from_sdp_string(&answer).unwrap())
            .unwrap();
        Self {
            sender,
            receiver,
            tx,
            rx,
            mid,
            drop_at: None,
            burst: 1,
            data_packets: 0,
            last_rtp_time: None,
            missing: Vec::new(),
            rtx: false,
            repaired: false,
            pli: false,
            bwe: false,
            stats: Stats::default(),
        }
    }
    fn connect() -> Self {
        let mut pair = Self::begin(false);
        let until = Instant::now() + Duration::from_secs(5);
        while !pair.sender.is_connected() || !pair.receiver.is_connected() {
            assert!(Instant::now() < until, "ICE/DTLS did not connect");
            pair.step();
        }
        // The receiver may have handled a final packet during step().
        pair.drain_sender();
        pair.drain_receiver();
        pair
    }

    fn drain_sender(&mut self) -> Instant {
        self.try_drain_sender().unwrap()
    }
    fn try_drain_sender(&mut self) -> Result<Instant, Error> {
        loop {
            match self.sender.poll_output()? {
                Output::Timeout(deadline) => return Ok(deadline),
                Output::Transmit { destination, data } => {
                    assert_eq!(destination, self.rx.local_addr().unwrap());
                    let n = self.sender.negotiated();
                    if data.len() >= 12 && data[0] >> 6 == 2 && !(192..=223).contains(&data[1]) {
                        let pt = data[1] & 0x7f;
                        if pt == n.video_pt {
                            self.data_packets += 1;
                            self.last_rtp_time =
                                Some(u32::from_be_bytes(data[4..8].try_into().unwrap()));
                            if self
                                .drop_at
                                .is_some_and(|i| (i..i + self.burst).contains(&self.data_packets))
                            {
                                self.missing.push(u16::from_be_bytes([data[2], data[3]]));
                                continue;
                            }
                        } else if Some(pt) == n.rtx_pt
                            && !self.missing.is_empty()
                            && data[0] & 32 == 0
                        {
                            self.rtx = true;
                        }
                    }
                    self.tx.send_to(&data, destination).unwrap();
                }
                Output::KeyframeRequested(KeyframeRequest::Pli) => self.pli = true,
                #[cfg(feature = "data-channel")]
                Output::Data { .. } => panic!("unexpected data on a media-only session"),
                Output::Stats(s) => self.stats = s,
                Output::BandwidthEstimate(rate) => self.bwe |= rate > 0,
                Output::Closed(reason) => panic!("premature close: {reason:?}"),
                _ => {}
            }
        }
    }

    fn drain_receiver(&mut self) -> Instant {
        loop {
            match self.receiver.poll_output().unwrap() {
                PeerOutput::Timeout(deadline) => return deadline,
                PeerOutput::Transmit(t) => {
                    assert_eq!(t.destination, self.tx.local_addr().unwrap());
                    self.rx.send_to(&t.contents, t.destination).unwrap();
                }
                PeerOutput::Event(Event::MediaData(d))
                    if !self.missing.is_empty() && d.is_keyframe() && d.contiguous =>
                {
                    let start = **d.seq_range.start() as u16;
                    let end = **d.seq_range.end() as u16;
                    self.missing
                        .retain(|seq| seq.wrapping_sub(start) > end.wrapping_sub(start));
                    self.repaired = self.missing.is_empty();
                }
                _ => {}
            }
        }
    }

    fn step(&mut self) {
        let timer = self.drain_sender();
        let mut bytes = [0; 4096];
        match self.tx.recv_from(&mut bytes) {
            Ok((n, addr)) => {
                self.sender
                    .receive(Instant::now(), addr, &bytes[..n])
                    .unwrap();
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if Instant::now() >= timer {
                    self.sender.handle_timeout(Instant::now()).unwrap();
                }
            }
            Err(e) => panic!("{e}"),
        }
        let timer = self.drain_receiver();
        match self.rx.recv_from(&mut bytes) {
            Ok((n, source)) => {
                let input = Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: self.rx.local_addr().unwrap(),
                        contents: bytes[..n].try_into().unwrap(),
                    },
                );
                self.receiver.handle_input(input).unwrap();
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if Instant::now() >= timer {
                    self.receiver
                        .handle_input(Input::Timeout(Instant::now()))
                        .unwrap();
                }
            }
            Err(e) => panic!("{e}"),
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn feedback_retransmits_lost_packet_and_delivers_pli() {
    recover(1);
}

#[test]
fn repairs_three_consecutive_missing_packets() {
    recover(3);
}

fn recover(burst: usize) {
    let mut pair = Pair::connect();
    pair.burst = burst;
    pair.drop_at = Some(if burst == 1 { 14 } else { 3 });
    let mut requested = false;
    let mut next = Instant::now();
    let deadline = next + Duration::from_secs(6);
    while Instant::now() < deadline {
        pair.step();
        pair.drain_sender();
        if Instant::now() >= next {
            let now = Instant::now();
            if pair.sender.video_ready(now) {
                pair.sender.write_video(VideoCodec::H264, now, IDR).unwrap();
            }
            next = now + Duration::from_millis(40);
        }
        if pair.repaired && !requested {
            pair.drain_receiver();
            pair.receiver
                .writer(pair.mid)
                .unwrap()
                .request_keyframe(None, KeyframeRequestKind::Pli)
                .unwrap();
            requested = true;
        }
        if pair.pli && pair.rtx && pair.bwe && pair.stats.video_nacks > 0 && pair.stats.send_bps > 0
        {
            break;
        }
    }
    println!(
        "missing={:?}, rtx={}, recovered={}, pli={}, bwe={}, stats={:?}",
        pair.missing, pair.rtx, pair.repaired, pair.pli, pair.bwe, pair.stats
    );
    assert!(pair.repaired && pair.rtx && pair.stats.video_nacks > 0);
    assert!(pair.pli && pair.bwe && pair.stats.send_bps > 0);
    assert!(pair.missing.is_empty() && pair.stats.video_retransmits >= burst as u64);
    assert_eq!(pair.stats.remote_addr, Some(pair.rx.local_addr().unwrap()));
}

#[test]
fn revoke_before_drain_discards_queued_video() {
    let mut pair = Pair::connect();
    let now = Instant::now();
    let peer = pair.rx.local_addr().unwrap();
    let session = &mut pair.sender;
    session.write_video(VideoCodec::H264, now, IDR).unwrap();
    session.close();
    assert!(matches!(
        session.poll_output().unwrap(),
        Output::Closed(CloseReason::Local)
    ));
    assert!(matches!(
        session.write_video(VideoCodec::H264, now, IDR),
        Err(Error::Closed)
    ));
    assert!(matches!(
        session.receive(now, peer, &[]),
        Err(Error::Closed)
    ));
    assert!(matches!(
        session.write_opus(now, vec![1]),
        Err(Error::Closed)
    ));
}

#[test]
fn expires_when_authenticated_checks_stop() {
    let mut pair = Pair::connect();
    let now = Instant::now();
    pair.sender
        .handle_timeout(now + Duration::from_secs(31))
        .unwrap();
    assert!(matches!(
        pair.sender.poll_output(),
        Ok(Output::Closed(CloseReason::IceDisconnected))
    ));
    assert!(!pair.sender.is_connected());
}

#[test]
fn fingerprint_mismatch_never_authorizes_media() {
    let mut pair = Pair::begin(true);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(!pair.sender.is_connected());
        assert!(Instant::now() < deadline);
        match pair.try_drain_sender() {
            Err(Error::PeerFingerprint) => break,
            Ok(_) => pair.step(),
            other => panic!("unexpected fingerprint result: {other:?}"),
        }
    }
    assert_eq!(pair.data_packets, 0);
    assert!(matches!(
        pair.sender.poll_output(),
        Ok(Output::Closed(CloseReason::Remote))
    ));
    assert!(matches!(
        pair.sender
            .write_video(VideoCodec::H264, Instant::now(), IDR),
        Err(Error::Closed)
    ));
}

#[test]
fn fresh_desktop_keyframe_supersedes_stale_video() {
    let mut pair = Pair::connect();
    let mut large = IDR.to_vec();
    large.resize(200_000, 0x21);
    let t = Instant::now();
    assert_eq!(pair.sender.last_video_timestamp(), None);
    pair.sender.write_video(VideoCodec::H264, t, large).unwrap();
    pair.drain_sender();
    let first = pair.last_rtp_time.unwrap();
    assert_eq!(pair.sender.last_video_timestamp(), Some(first));
    let later = t + Duration::from_millis(150);
    assert!(!pair.sender.video_ready(later));
    let delta = &[0, 0, 1, 0x41, 0x21][..];
    assert!(matches!(
        pair.sender.write_video(VideoCodec::H264, later, delta),
        Err(Error::Backpressure)
    ));
    assert_eq!(pair.sender.last_video_timestamp(), Some(first));
    let before = pair.data_packets;
    pair.sender
        .write_video(VideoCodec::H264, later, IDR)
        .unwrap();
    pair.drain_sender();
    for n in 1..=10 {
        pair.sender
            .handle_timeout(later + Duration::from_millis(n * 5))
            .unwrap();
        pair.drain_sender();
    }
    assert!(pair.sender.video_ready(later + Duration::from_millis(50)));
    assert!((1..20).contains(&(pair.data_packets - before)));
    assert_eq!(pair.last_rtp_time, Some(first.wrapping_add(13_500)));
    assert_eq!(pair.sender.last_video_timestamp(), pair.last_rtp_time);
}
