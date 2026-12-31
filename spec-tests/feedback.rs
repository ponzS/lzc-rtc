use super::*;

#[test]
fn idle_screen_does_not_inflate_bandwidth_and_congestion_still_reduces_it() {
    let start = Instant::now();
    let mut c = Control::new(start, 2_000_000, 2_100_000);
    c.update(start + Duration::from_secs(1), 0.);
    assert_eq!(c.rate, 2_000_000);
    c.video_sent(240_000, true);
    c.update(start + Duration::from_secs(2), 0.);
    assert_eq!(c.rate, 2_100_000);
    c.update(start + Duration::from_secs(3), 0.10);
    assert_eq!(c.rate, 1_680_000);
    c.update(start + Duration::from_millis(3010), 0.10);
    assert_eq!(c.rate, 1_680_000);
}

#[test]
fn transport_feedback_handles_wrap_and_ignores_invalid_or_repeated_samples() {
    let t = Instant::now();
    let mut c = Control::new(t, 1_000_000, 2_000_000);
    for _ in 0..=u16::MAX {
        c.sent(t);
    }
    assert_eq!(c.sent(t), 0);
    assert_eq!(c.sent(t), 1);
    let later = t + Duration::from_millis(200);
    // IDs 65535, 0, 1. A single-bit vector reports received, lost, received.
    let feedback = [255, 255, 0, 3, 0, 0, 0, 1, 0xa8, 0, 2, 3];
    for n in 0..feedback.len() {
        assert_eq!(c.feedback(later, &feedback[..n]), None);
    }
    assert_eq!(c.feedback(later, &[0, 0, 0, 1, 0, 0, 0, 1, 0, 0]), None);
    assert_eq!(c.feedback(later, &feedback), Some(1.0 / 3.0));
    assert_eq!(c.rate, 800_000);
    assert_eq!(c.feedback(later, &feedback), None);
}

#[test]
fn startup_uses_only_unambiguous_short_path_samples_and_honors_host_limits() {
    let t = Instant::now();
    for (initial, ceiling, ms, expected) in [
        (4_000_000, 50_000_000, 2, 18_000_000),
        (4_000_000, 24_000_000, 8, 12_000_000),
        (4_000_000, 10_500_000, 5, 10_500_000),
        (4_000_000, 50_000_000, 17, 10_000_000),
        (4_000_000, 50_000_000, 20, 4_000_000),
        (4_000_000, 50_000_000, 0, 4_000_000),
        (2_000_000, 50_000_000, 2, 2_000_000),
    ] {
        let mut control = Control::new(t, initial, ceiling);
        assert_eq!(
            control.start_path(t, Duration::from_millis(ms)),
            (expected > initial).then_some(expected)
        );
        assert_eq!(control.rate, expected);
        control.update(t + Duration::from_secs(1), 0.15);
        assert!(control.rate < expected);
    }
}
