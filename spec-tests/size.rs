// Exercise the full public send and network paths in the linker.
use lzc_rtc::*;
use std::hint::black_box;
use std::time::Instant;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = [VideoCodec::H265, VideoCodec::H264].map(|codec| VideoPath {
        codec,
        encoder: Encoder::Hardware,
        decoder: Decoder::Unknown,
    });
    let address = black_box("127.0.0.1:30000".parse()?);
    let cfg = Config::new(address, paths);
    let sdp = std::io::read_to_string(std::io::stdin())?;
    let (mut session, answer) = Session::accept(cfg, &sdp, Instant::now())?;
    println!("{}", answer);
    loop {
        match session.poll_output()? {
            Output::Closed(_) => break,
            Output::Timeout(t) => match black_box(0) {
                0 => session.handle_timeout(t)?,
                1 => {
                    session.receive(t, address, sdp.as_bytes())?;
                }
                2 => session.write_video(session.negotiated().video.codec, t, sdp.as_bytes())?,
                3 => session.write_opus(t, sdp.as_bytes())?,
                4 => session.add_remote_candidate(&sdp)?,
                _ => session.close(),
            },
            evt => {
                let _ = black_box(evt);
            }
        }
    }
    Ok(())
}
