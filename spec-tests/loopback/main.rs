//! One-shot browser probe. Signaling and media are both restricted to loopback.
use lzc_rtc::{Config, Decoder, Encoder, Error, Output, Session, VideoCodec, VideoPath};
use std::env;
use std::io::{ErrorKind, Read, Write};
use std::net::UdpSocket;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Response, Server};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let dir = args.next().ok_or("missing frame directory")?;
    let available = match args.next().as_deref() {
        Some("h264") => vec![VideoCodec::H264],
        Some("h265") => vec![VideoCodec::H265],
        Some("auto") => vec![VideoCodec::H265, VideoCodec::H264],
        _ => return Err("expected h264, h265 or auto".into()),
    };
    let mut samples = Vec::new();
    for &codec in &available {
        let mut path = Path::new(&dir).to_owned();
        if available.len() > 1 {
            path.push(if codec == VideoCodec::H265 {
                "h265"
            } else {
                "h264"
            });
        }
        let frames: Vec<Arc<[u8]>> = (0..60)
            .map(|i| std::fs::read(path.join(format!("{i:03}.bin"))).map(Arc::from))
            .collect::<std::io::Result<_>>()?;
        samples.push((codec, frames));
    }
    Session::prepare()?;
    let server = Server::http("127.0.0.1:0")?;
    let origin = format!("http://{}", server.server_addr());
    println!("{origin}/");
    std::io::stdout().flush()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut req = server
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))?
            .ok_or("no browser offer")?;
        if req.method() == &Method::Get && req.url() == "/" {
            let header = Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
            req.respond(Response::from_string(include_str!("receiver.html")).with_header(header))?;
            continue;
        }
        if req.method() != &Method::Post
            || req.url() != "/offer"
            || !req
                .headers()
                .iter()
                .any(|h| h.field.equiv("Origin") && h.value.as_str() == origin)
        {
            req.respond(Response::empty(403))?;
            continue;
        }
        let mut sdp = String::new();
        req.as_reader().take(65537).read_to_string(&mut sdp)?;
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        let cfg = Config::new(
            socket.local_addr()?,
            available
                .iter()
                .map(|&codec| VideoPath {
                    codec,
                    encoder: Encoder::Hardware,
                    decoder: Decoder::Unknown,
                })
                .collect::<Vec<_>>(),
        );
        let (session, answer) = match Session::accept(cfg, &sdp, Instant::now()) {
            Ok(v) => v,
            Err(e) => {
                req.respond(Response::from_string(e.to_string()).with_status_code(400))?;
                return Err(e.into());
            }
        };
        eprintln!("negotiated {:?}", session.negotiated());
        req.respond(Response::from_string(answer))?;
        let frames = &samples
            .iter()
            .find(|(codec, _)| *codec == session.negotiated().video.codec)
            .ok_or("missing negotiated sample")?
            .1;
        return stream(session, socket, frames, &server, &origin);
    }
}

fn stream(
    mut session: Session,
    socket: UdpSocket,
    frames: &[Arc<[u8]>],
    server: &Server,
    origin: &str,
) -> Result<()> {
    let n = session.negotiated();
    let mut audio = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio)?;
    let mut samples = [0f32; 1920];
    // 20 ms of a 500 Hz test tone. The browser measures it without speaker playback.
    for (i, stereo) in samples.chunks_mut(2).enumerate() {
        stereo.fill(0.15 * (std::f32::consts::TAU * i as f32 / 96.).sin());
    }
    let mut buf = [0; 65536];
    #[cfg(feature = "data-channel")]
    let mut received = 0;
    let mut index = 0;
    let start = Instant::now();
    let mut video_at = start;
    let mut audio_at = start;
    while start.elapsed() < Duration::from_secs(16) {
        if let Some(mut req) = server.try_recv()? {
            if req.method() == &Method::Post
                && req.url() == "/report"
                && req
                    .headers()
                    .iter()
                    .any(|h| h.field.equiv("Origin") && h.value.as_str() == origin)
            {
                let mut result = String::new();
                req.as_reader().take(4096).read_to_string(&mut result)?;
                req.respond(Response::empty(204))?;
                println!("{}", result);
                session.close();
                return Ok(());
            }
            req.respond(Response::empty(404))?;
        }
        let timer = loop {
            match session.poll_output()? {
                Output::Transmit { destination, data } => {
                    if destination.ip().is_loopback() {
                        socket.send_to(&data, destination)?;
                    }
                }
                Output::Timeout(t) => break t,
                Output::KeyframeRequested(kind) => {
                    eprintln!("keyframe {kind:?}");
                    index = 0;
                }
                Output::Closed(reason) => {
                    eprintln!("closed {reason:?}");
                    return Ok(());
                }
                Output::Connected => {
                    eprintln!("connected");
                    video_at = Instant::now();
                    audio_at = video_at;
                }
                #[cfg(feature = "data-channel")]
                Output::Data { stream, data } => {
                    received |= match (stream, data.as_slice()) {
                        (0, b"press") if received & 1 == 0 => 1,
                        (0, b"release") if received & 3 == 1 => 2,
                        (2, b"move") if received & 4 == 0 => 4,
                        _ => return Err("unexpected, duplicate or out of order input".into()),
                    };
                    if received == 7 {
                        eprintln!("verified control and motion");
                    }
                }
                Output::Stats(s) => eprintln!("stats {s:?}"),
                Output::BandwidthEstimate(_) => {}
            }
        };
        let now = Instant::now();
        if timer <= now {
            session.handle_timeout(now)?;
            continue;
        }
        let mut wake = timer;
        if session.is_connected() {
            if audio_at <= now {
                let packet = audio.encode_vec_float(&samples, 1100)?;
                session.write_opus(audio_at, packet)?;
                audio_at += Duration::from_millis(20);
                continue;
            }
            if video_at <= now {
                if session.video_ready(now) {
                    match session.write_video(n.video.codec, now, frames[index].clone()) {
                        Ok(()) => index = (index + 1) % frames.len(),
                        Err(Error::Backpressure | Error::KeyframeRequired) => index = 0,
                        Err(e) => return Err(e.into()),
                    }
                }
                video_at = now + Duration::from_secs_f64(1.0 / 30.);
                continue;
            }
            wake = wake.min(audio_at).min(video_at);
        }
        socket.set_read_timeout(Some(wake - now))?;
        match socket.recv_from(&mut buf) {
            Ok((len, peer)) if peer.ip().is_loopback() => {
                session.receive(Instant::now(), peer, &buf[..len])?;
            }
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.into()),
        }
    }
    session.close();
    Ok(())
}
