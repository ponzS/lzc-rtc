//! Send-side feedback for a single screen. Transport-wide sequence numbers
//! cover video, audio and RTX. Estimate changes only on actual receiver input.
use std::time::{Duration, Instant};

const HISTORY: usize = 4096;

pub(crate) struct Control {
    pub rate: u64,
    ceiling: u64,
    last_change: Instant,
    video_bits: u64,
    seq: u16,
    sent: Vec<Option<(u16, Instant)>>,
    previous_arrival: Option<(i64, Instant)>,
    trend_us: i64,
}

impl Control {
    pub fn new(now: Instant, rate: u64, ceiling: u64) -> Self {
        Self {
            rate,
            ceiling,
            last_change: now,
            video_bits: 0,
            seq: 0,
            sent: Vec::new(),
            previous_arrival: None,
            trend_us: 0,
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
    pub fn video_sent(&mut self, bytes: usize) {
        self.video_bits = self.video_bits.saturating_add(bytes as u64 * 8);
    }

    pub fn update(&mut self, now: Instant, loss: f32) {
        let elapsed = now.saturating_duration_since(self.last_change);
        if elapsed < Duration::from_millis(180) {
            return;
        }
        self.last_change = now;
        // An idle screen tells us nothing about spare link capacity.
        let busy = self.video_bits as f64 >= self.rate as f64 * elapsed.as_secs_f64() * 0.75;
        self.video_bits = 0;
        if loss >= 0.05 || self.trend_us > 6000 {
            self.limit(self.rate.saturating_mul(4) / 5);
            self.trend_us = 0;
        } else if busy && loss < 0.02 && self.trend_us < 1500 {
            self.limit(self.rate.saturating_add((self.rate / 20).max(10_000)));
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
                    self.trend_us = (self.trend_us * 7 + delay) / 8;
                } else {
                    self.trend_us = 0
                }
            }
            self.previous_arrival = Some((arrival, time));
        }
        let total = lost + received;
        if total == 0 {
            return None;
        }
        let loss = lost as f32 / total as f32;
        self.update(now, loss);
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
