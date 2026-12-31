//! Send-side feedback for a single screen. Transport-wide sequence numbers
//! cover video, audio and RTX. Estimate changes only on actual receiver input.
use std::time::{Duration, Instant};

const HISTORY: usize = 4096;

pub(crate) struct Control {
    pub rate: u64,
    ceiling: u64,
    last_change: Instant,
    video_bits: u64,
    completed: u32,
    sample_at: Instant,
    sample_bits: u64,
    sample_frames: u32,
    repaired: Option<Instant>,
    seq: u16,
    sent: Vec<Option<(u16, Instant)>>,
    previous_arrival: Option<(i64, Instant)>,
    trend_us: i64,
    jitter_us: u64,
    rtt_us: u64,
    base_us: u64,
    signal_at: Option<Instant>,
    recovery_bps: u64,
    reduced_at: Option<Instant>,
    loss_run: u8,
    received: u32,
    missing: u32,
    last_loss: Option<Instant>,
}

impl Control {
    pub fn new(now: Instant, rate: u64, ceiling: u64) -> Self {
        Self {
            rate,
            ceiling,
            last_change: now,
            video_bits: 0,
            completed: 0,
            sample_at: now,
            sample_bits: 0,
            sample_frames: 0,
            repaired: None,
            seq: 0,
            sent: Vec::new(),
            previous_arrival: None,
            trend_us: 0,
            jitter_us: 0,
            rtt_us: 0,
            base_us: 0,
            signal_at: None,
            recovery_bps: 0,
            reduced_at: None,
            loss_run: 0,
            received: 0,
            missing: 0,
            last_loss: None,
        }
    }
    pub fn sent(&mut self, now: Instant) -> u16 {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        // No transport history allocation for idle peers or peers without TWCC.
        let slot = usize::from(seq) % HISTORY;
        if slot == self.sent.len() {
            self.sent.push(None);
        }
        self.sent[slot] = Some((seq, now));
        seq
    }
    pub fn limit(&mut self, rate: u64) {
        self.rate = rate.clamp(self.ceiling.min(64_000), self.ceiling);
    }
    pub fn repair_sent(&mut self, now: Instant) {
        self.repaired = Some(now);
    }
    pub fn video_sent(&mut self, bytes: usize, complete: bool) {
        self.completed = self.completed.saturating_add(u32::from(complete));
        self.video_bits = self.video_bits.saturating_add(bytes as u64 * 8);
    }

    /// Called once at connection establishment. Respect applications that
    /// explicitly request a small starting budget and all negotiated limits.
    pub fn start_path(&mut self, now: Instant, rtt: Duration) -> Option<u64> {
        if rtt.is_zero()
            || rtt >= Duration::from_millis(20)
            || self.rate < 4_000_000
            || self.ceiling < 10_000_000
        {
            return None;
        }
        self.report_rtt(now, rtt);
        let start = if rtt >= Duration::from_millis(15) {
            10_000_000
        } else if self.ceiling >= 30_000_000 {
            18_000_000
        } else {
            12_000_000
        };
        let previous = self.rate;
        self.limit(previous.max(start));
        (self.rate > previous).then_some(self.rate)
    }

    pub fn report_rtt(&mut self, now: Instant, rtt: Duration) {
        if rtt.is_zero() || rtt > Duration::from_secs(5) {
            return;
        }
        let sample = rtt.as_micros() as u64;
        if self
            .signal_at
            .is_none_or(|at| now.saturating_duration_since(at) > Duration::from_secs(8))
        {
            self.base_us = sample;
            self.rtt_us = sample;
        } else {
            // Age the floor slowly when routing changes.
            self.base_us = sample.min(self.base_us + 500);
            self.rtt_us = if sample <= self.base_us + 2_000 && sample <= 12_000 {
                // The link is back at its original low latency. Do not keep
                // treating a cleared queue as congested for several reports.
                sample
            } else {
                (self.rtt_us * 3 + sample) / 4
            };
        }
        self.signal_at = Some(now);
    }
    fn recent(&self, now: Instant) -> bool {
        self.signal_at
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(5))
    }
    /// There is no receiver playout clock in a NACK. Use a conservative
    /// repair horizon and leave the original history limit intact without RTT.
    pub fn useful_repair(&self, now: Instant, sent: Instant) -> bool {
        if !self.recent(now) {
            return true;
        }
        let jitter = self.jitter_us.min(40_000);
        let horizon = (120_000 + self.rtt_us + 3 * jitter).min(500_000);
        now.saturating_duration_since(sent).as_micros() + u128::from(self.rtt_us / 2 + jitter)
            < u128::from(horizon)
    }
    // Video playout hint, maximum in 10 ms units. Leave room for repair
    // on a jittery path and through the recovery period after backoff.
    pub fn playout_max(&self, now: Instant) -> u8 {
        if self.loss_run != 0
            || self.jitter_us > 8_000
            || self.rtt_us > 50_000
            || self
                .reduced_at
                .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(2))
        {
            25
        } else {
            0
        }
    }
    fn recent_loss(&self, now: Instant) -> bool {
        self.last_loss
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(1))
    }
    fn clean_path(&self, now: Instant, loss: Option<f32>) -> bool {
        self.recent(now)
            && !self.recent_loss(now)
            && self.rtt_us <= 12_000
            && self.rtt_us.saturating_sub(self.base_us) < 2_000
            && self.jitter_us < 3_000
            && self.trend_us < 1_000
            && loss == Some(0.0)
            && self.playout_max(now) == 0
    }
    pub fn short_path(&self, now: Instant, loss: Option<f32>) -> bool {
        self.rate >= 4_000_000
            && (1..=6_000).contains(&self.rtt_us)
            && self.clean_path(now, loss)
            && self
                .repaired
                .is_none_or(|at| now.saturating_duration_since(at) > Duration::from_secs(2))
    }

    // Reuse time that the pacer spent idle to deliver a short screen
    // update. Only do this after the receiver has confirmed a clean path.
    pub fn video_credit(&self, now: Instant, bps: u64, loss: Option<f32>) -> Duration {
        let normal = Duration::from_millis(2);
        if self.clean_path(now, loss) {
            // At most 12 full packets of saved credit, never more than
            // 24 ms. Debit every packet as usual so this cannot raise the
            // sustained rate or accrue indefinitely on a static desktop.
            let cap = Duration::from_nanos(12 * 1200 * 8_000_000_000 / bps);
            cap.clamp(normal, Duration::from_millis(24))
        } else {
            normal
        }
    }
    pub fn pacing_bps(
        &self,
        now: Instant,
        loss: Option<f32>,
        keyframe: Option<(usize, Duration)>,
    ) -> u64 {
        let factor = if self.recent_loss(now)
            && self.recent(now)
            && self.rtt_us.saturating_sub(self.base_us) > 12_000
        {
            // Do not spend burst headroom while losses and extra delay coexist.
            100
        } else if self
            .reduced_at
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(400))
            || self.trend_us > 3000
        {
            110
        } else if let Some((bytes, elapsed)) = keyframe
            && self.rate >= 1_000_000
            && self.rtt_us > 0
            && self.clean_path(now, loss)
        {
            // Drain a large picture on a confirmed short, clean link. Keep
            // the encoder's budget and repair priority unchanged and honor
            // the ceiling even if the estimate is already close to it.
            let normal = self.rate.saturating_mul(3);
            // At a few Mbps a UHD IDR can outlive the entire 120 ms
            // allowance. Aim for 100 ms of payload only on very short,
            // stable paths. Recheck feedback before every packet.
            let rate = if self.rate >= 4_000_000 && self.rtt_us <= 3_000 && self.jitter_us < 1_500 {
                let demand = (bytes as u64).saturating_mul(80);
                demand.clamp(normal, self.rate.saturating_mul(5))
            } else {
                normal
            };
            if elapsed < Duration::from_millis(120) || rate > normal {
                return rate.min(self.ceiling);
            }
            135
        } else {
            135
        };
        (self.rate.saturating_mul(factor) / 100).max(64_000)
    }
    pub fn update(&mut self, now: Instant, loss: f32) {
        if loss > 0.0 {
            self.last_loss = Some(now);
        }
        let elapsed = now.saturating_duration_since(self.last_change);
        if elapsed < Duration::from_millis(180) {
            return;
        }
        self.last_change = now;
        let total = self.received.saturating_add(self.missing);
        let loss = if total == 0 {
            loss
        } else {
            loss.max(self.missing as f32 / total as f32)
        };
        self.received = 0;
        self.missing = 0;
        // An idle screen tells us nothing about spare link capacity.
        let bits = self.video_bits;
        let load = bits as f64 / (self.rate as f64 * elapsed.as_secs_f64());
        let busy = load >= 0.75;
        self.video_bits = 0;
        let queue = self.recent(now)
            && self.rtt_us.saturating_sub(self.base_us) > 20_000 + self.jitter_us.min(40_000) * 2;
        let delay_limit = 4_000 + self.jitter_us.min(16_000) as i64 / 2;
        self.loss_run = if loss >= 0.05 {
            self.loss_run.saturating_add(1)
        } else {
            0
        };
        let congestion =
            self.trend_us > delay_limit || (queue && (loss >= 0.02 || self.trend_us > 1200));
        // A single mildly lossy report without increasing delay is ambiguous.
        let loss_event = loss >= 0.10 || self.loss_run >= 2 || (!self.recent(now) && loss >= 0.05);
        let since = self
            .reduced_at
            .map_or(Duration::MAX, |t| now.saturating_duration_since(t));
        // Image admission and encoder time can leave the sender below
        // 75% load even when every new frame is waiting on the link.
        // Accumulate actual media over several feedback intervals. Do
        // not infer spare capacity from a single fragmented keyframe.
        let completed = std::mem::take(&mut self.completed);
        let probe_limit = 50_000_000.min(self.ceiling);
        let stable = !congestion
            && !loss_event
            && self.rate < probe_limit
            && since >= Duration::from_secs(2)
            && self.clean_path(now, Some(loss))
            && (1..=6_000).contains(&self.rtt_us)
            && self
                .repaired
                .is_none_or(|at| now.saturating_duration_since(at) > Duration::from_secs(2));
        self.sample_frames = self.sample_frames.saturating_add(completed);
        self.sample_bits = self.sample_bits.saturating_add(bits);
        let span = now.saturating_duration_since(self.sample_at);
        let check = span >= Duration::from_millis(550);
        let probe = stable
            && check
            && span <= Duration::from_millis(1050)
            && total > 0
            && self.sample_frames >= 2
            && self.sample_bits as f64 >= self.rate as f64 * span.as_secs_f64() * 0.24;
        if check || !stable {
            self.sample_at = now;
            self.sample_frames = 0;
            self.sample_bits = 0;
        }
        if (congestion || loss_event) && (since >= Duration::from_millis(350) || loss >= 0.20) {
            self.recovery_bps = if since > Duration::from_secs(3) {
                self.rate
            } else {
                self.recovery_bps.max(self.rate)
            };
            self.reduced_at = Some(now);
            self.limit(self.rate.saturating_mul(4) / 5);
            self.trend_us = 0;
            self.loss_run = 0;
        } else if load >= 0.35
            && self.rate < self.recovery_bps
            && since < Duration::from_secs(4)
            && since >= Duration::from_millis(450)
            && !self.recent_loss(now)
            && loss == 0.0
            && self.trend_us < 1000
            && self.recent(now)
            && self.rtt_us <= 12_000
            && self.rtt_us.saturating_sub(self.base_us) <= 2_000
        {
            // Bounded probing only after a clean, active interval.
            self.limit(
                self.rate
                    .saturating_add(self.rate / 4)
                    .min(self.recovery_bps),
            );
        } else if probe {
            self.limit(if self.rate < 12_000_000 {
                (self.rate + self.rate / 2).min(12_000_000).min(probe_limit)
            } else {
                (self.rate + self.rate / 5).min(probe_limit)
            });
        } else if busy
            && loss < 0.02
            && self.trend_us < 1500
            && !queue
            && since >= Duration::from_millis(450)
        {
            let gain = if self.rate < self.recovery_bps && since < Duration::from_secs(3) {
                10
            } else {
                20
            };
            self.limit(self.rate.saturating_add((self.rate / gain).max(10_000)));
        }
    }
    pub fn feedback(&mut self, now: Instant, data: &[u8]) -> Option<f32> {
        let (seq, mut arrival, deltas) = decode(data)?;
        let (mut received, mut lost) = (0, 0);
        for (i, delta) in deltas.into_iter().enumerate() {
            if let Some(d) = delta {
                arrival += i64::from(d) * 250
            }
            let id = seq.wrapping_add(i as u16);
            let Some(slot) = self.sent.get_mut(usize::from(id) % HISTORY) else {
                continue;
            };
            let Some((n, time)) = *slot else { continue };
            if n != id {
                continue;
            }
            *slot = None;
            if delta.is_none() {
                lost += 1;
                continue;
            }
            received += 1;
            if let Some((prev, sent)) = self.previous_arrival
                && let Some(gap) = time.checked_duration_since(sent)
            {
                let delay = (arrival - prev) - gap.as_micros() as i64;
                // Discard discontinuities such as a 24-bit reference clock wrap.
                if delay.unsigned_abs() < 500_000 && gap < Duration::from_millis(500) {
                    let deviation = (delay - self.trend_us).unsigned_abs();
                    self.jitter_us = (self.jitter_us * 15 + deviation) / 16;
                    self.trend_us = (self.trend_us * 7 + delay) / 8;
                } else {
                    self.jitter_us = 0;
                    self.trend_us = 0
                }
            }
            self.previous_arrival = Some((arrival, time));
        }
        let total = lost + received;
        if total == 0 {
            return None;
        }
        // TWCC reports can arrive several times within one rate interval.
        // Do not let the last small report erase earlier gaps or dominate it.
        self.received = self.received.saturating_add(received);
        self.missing = self.missing.saturating_add(lost);
        if lost != 0 {
            self.last_loss = Some(now);
        }
        let loss = self.missing as f32 / self.received.saturating_add(self.missing) as f32;
        self.update(now, 0.0);
        Some(loss)
    }
}

// TWCC feedback control information, excluding the two SSRCs. Decode all
// run lengths, status vectors and deltas before consuming any sent samples.
fn decode(buf: &[u8]) -> Option<(u16, i64, Vec<Option<i16>>)> {
    let h = buf.get(..8)?;
    let seq = u16::from_be_bytes([h[0], h[1]]);
    let count = u16::from_be_bytes([h[2], h[3]]) as usize;
    if !(1..=HISTORY).contains(&count) {
        return None;
    }
    let time = i64::from(u32::from_be_bytes([0, h[4], h[5], h[6]])) * 64000;
    let mut states = Vec::with_capacity(count);
    let mut tail = &buf[8..];
    while states.len() < count {
        let chunk = u16::from_be_bytes(tail.get(..2)?.try_into().ok()?);
        tail = &tail[2..];
        if chunk & 0x8000 == 0 {
            let n = (chunk & 0x1fff) as usize;
            if n == 0 || states.len() + n > count {
                return None;
            }
            states.resize(states.len() + n, chunk >> 13);
        } else {
            let width = if chunk & 0x4000 == 0 { 1 } else { 2 };
            for i in (0..14 / width).rev() {
                if states.len() == count {
                    break;
                }
                states.push((chunk >> (i * width)) & ((1 << width) - 1));
            }
        }
    }
    let deltas = states
        .into_iter()
        .map(|value| {
            Some(match value {
                0 => None,
                1 => {
                    let (x, rest) = tail.split_first()?;
                    tail = rest;
                    Some(i16::from(*x))
                }
                2 => {
                    let d = i16::from_be_bytes(tail.get(..2)?.try_into().ok()?);
                    tail = &tail[2..];
                    Some(d)
                }
                _ => return None,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some((seq, time, deltas))
}

#[cfg(test)]
#[path = "../spec-tests/feedback.rs"]
mod tests;
