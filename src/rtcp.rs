//! Sender reports and authenticated browser feedback.
use crate::{
    KeyframeRequest, Stats,
    rtp::{Sender, Track},
};
use std::time::{Duration, Instant, SystemTime};

fn word(s: &[u8]) -> u32 {
    u32::from_be_bytes([s[0], s[1], s[2], s[3]])
}
fn short(s: &[u8]) -> u16 {
    u16::from_be_bytes([s[0], s[1]])
}

#[derive(Default)]
pub(crate) struct Reports {
    pub request: Option<KeyframeRequest>,
    pub estimate: Option<u64>,
    last_fir: Option<(u32, u8)>,
    reports: [Option<(u32, Instant)>; 8],
    cursor: usize,
}

impl Reports {
    pub fn sender_report(
        &mut self,
        track: &Track,
        cname: &str,
        now: Instant,
        start: Instant,
        hz: u32,
    ) -> Vec<u8> {
        let wall = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = (wall.as_secs() + 2_208_988_800) as u32;
        let fraction = ((u64::from(wall.subsec_nanos()) << 32) / 1_000_000_000) as u32;
        let ts = track.base.wrapping_add(
            (now.saturating_duration_since(start).as_nanos() * u128::from(hz) / 1_000_000_000)
                as u32,
        );
        self.reports[self.cursor] = Some((secs << 16 | fraction >> 16, now));
        self.cursor = (self.cursor + 1) % self.reports.len();
        let mut buf = Vec::with_capacity(80);
        buf.extend_from_slice(&[0x80, 200, 0, 6]);
        for n in [
            track.stream.ssrc,
            secs,
            fraction,
            ts,
            track.packets,
            track.octets,
        ] {
            buf.extend_from_slice(&n.to_be_bytes())
        }
        // SDES CNAME binds both RTP clocks to one participant.
        let size = (11 + cname.len()).next_multiple_of(4);
        buf.extend_from_slice(&[0x81, 202, 0, (size / 4 - 1) as u8]);
        buf.extend_from_slice(&track.stream.ssrc.to_be_bytes());
        buf.extend_from_slice(&[1, cname.len() as u8]);
        buf.extend_from_slice(cname.as_bytes());
        buf.resize(28 + size, 0);
        buf
    }

    // Unknown and malformed feedback is ignored. Only an authenticated BYE
    // ends a session. Long bursts of PLI/FIR coalesce into a single request.
    pub fn receive(
        &mut self,
        mut data: &[u8],
        now: Instant,
        sender: &mut Sender,
        stats: &mut Stats,
    ) -> bool {
        let video = sender.video.stream.ssrc;
        let mut estimate = false;
        while data.len() >= 4 {
            if data[0] >> 6 != 2 {
                break;
            }
            let size = 4 * (1 + usize::from(short(&data[2..])));
            if size > data.len() || size < 8 {
                break;
            }
            let mut p = &data[..size];
            data = &data[size..];
            if p[0] & 0x20 != 0 {
                let pad = p[size - 1] as usize;
                if pad == 0 || pad > size - 8 || !data.is_empty() {
                    break;
                }
                p = &p[..size - pad];
            }
            let kind = p[0] & 31;
            let origin = word(&p[4..]);
            match p[1] {
                200 | 201 => {
                    let offset = if p[1] == 200 { 28 } else { 8 };
                    let Some(blocks) = p.get(offset..offset + 24 * kind as usize) else {
                        continue;
                    };
                    for block in blocks.chunks_exact(24) {
                        if word(block) != video {
                            continue;
                        }
                        let loss = f32::from(block[4]) / 256.;
                        stats.loss_fraction = Some(loss);
                        let lsr = word(&block[16..]);
                        if let Some((_, at)) =
                            self.reports.iter().flatten().find(|(ntp, _)| *ntp == lsr)
                        {
                            let delay = Duration::from_micros(
                                u64::from(word(&block[20..])) * 1_000_000 / 65536,
                            );
                            if let Some(rtt) = now.saturating_duration_since(*at).checked_sub(delay)
                            {
                                sender.control.report_rtt(now, rtt);
                                stats.rtt = Some(rtt);
                            }
                        }
                        sender.control.update(now, loss);
                        estimate = true;
                    }
                }
                203 if kind > 0 && p.len() >= 4 + 4 * kind as usize => return true,
                205 | 206 if p.len() >= 12 => {
                    let target = word(&p[8..]);
                    let fci = &p[12..];
                    match (p[1], kind) {
                        (205, 1) if target == video && fci.len() >= 4 => {
                            stats.video_nacks += 1;
                            for pair in fci.chunks_exact(4).take(64) {
                                let id = short(pair);
                                let mask = short(&pair[2..]);
                                sender.nack(id);
                                for i in 0..16 {
                                    if mask & (1 << i) != 0 {
                                        sender.nack(id.wrapping_add(i + 1))
                                    }
                                }
                            }
                        }
                        (205, 15)
                            if sender.video.stream.twcc.is_some()
                                || sender
                                    .audio
                                    .as_ref()
                                    .is_some_and(|a| a.stream.twcc.is_some()) =>
                        {
                            if let Some(loss) = sender.control.feedback(now, fci) {
                                stats.loss_fraction = Some(loss);
                                estimate = true;
                            }
                        }
                        (206, 1) if target == video => {
                            stats.video_plis += 1;
                            self.request.get_or_insert(KeyframeRequest::Pli);
                        }
                        (206, 4) => {
                            for entry in fci.chunks_exact(8) {
                                let key = (origin, entry[4]);
                                if word(entry) == video && self.last_fir != Some(key) {
                                    self.last_fir = Some(key);
                                    stats.video_firs += 1;
                                    self.request = Some(KeyframeRequest::Fir);
                                }
                            }
                        }
                        (206, 15) if fci.len() >= 12 && &fci[..4] == b"REMB" => {
                            let n = fci[4] as usize;
                            if fci.len() < 8 + n * 4
                                || !fci[8..8 + n * 4].chunks_exact(4).any(|s| word(s) == video)
                            {
                                continue;
                            }
                            let mantissa = u64::from(word(&fci[4..]) & 0x3ffff);
                            let exp = fci[5] >> 2;
                            sender.control.limit(mantissa.saturating_mul(1u64 << exp));
                            estimate = true;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        if estimate {
            self.estimate = Some(sender.control.rate);
            stats.estimated_bps = self.estimate;
        }
        false
    }
}
