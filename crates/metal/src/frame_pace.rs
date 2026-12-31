//! Where the next frame under a minimum duration is counted from.
//!
//! A frame is always handed over a little after it was due: the worker has to
//! wake, and the frame has to be recorded. Counting the next one from that
//! moment adds the delay to every frame, so a 60 FPS cap runs below 60. It is
//! counted from when the frame was due instead, as long as it was not
//! really late.

/// How late a frame may be and still count as handed over on time, in
/// seconds.
///
/// FIXME (ACCURACY): two frames may be this much closer than the minimum, as
/// what made a frame late is not known here: a late wake or a late guest.
const WAKING_DELAY: f64 = 0.001;

/// The moment the next frame counts from, for one due at `due` and handed over
/// at `handed_over`.
pub(crate) fn counted_from(due: f64, handed_over: f64) -> f64 {
    due.max(handed_over - WAKING_DELAY).min(handed_over)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames a second over ten seconds of a cap, each frame ready early and
    /// handed over `delay` after it was due.
    fn rate(cap: f64, delay: f64, count: impl Fn(f64, f64) -> f64) -> f64 {
        let duration = 1.0 / cap;
        let (mut from, mut last) = (0.0, 0.0);
        let frames = (cap * 10.0) as u32;
        for _ in 0..frames {
            let due = from + duration;
            last = due + delay;
            from = count(due, last);
        }
        f64::from(frames) / last
    }

    #[test]
    fn a_cap_is_reached_however_long_the_worker_takes_to_wake() {
        for cap in [60.0, 144.0, 240.0] {
            for delay in [0.0, 0.0001, 0.0005, 0.0009] {
                let paced = rate(cap, delay, counted_from);
                assert!((paced - cap).abs() < cap * 0.001, "{cap} {delay}: {paced}");
            }
        }
        let from_the_hand_over = rate(240.0, 0.0005, |_, handed_over| handed_over);
        assert!(from_the_hand_over < 215.0, "{from_the_hand_over}");
    }

    #[test]
    fn a_late_frame_is_not_followed_by_a_burst() {
        let duration = 1.0 / 60.0;
        let handed_over = 5.0;
        let next = counted_from(4.9, handed_over) + duration;
        assert!(next >= handed_over + duration - WAKING_DELAY);
    }

    #[test]
    fn it_never_counts_from_after_the_hand_over() {
        assert_eq!(counted_from(2.0, 1.0), 1.0);
    }
}
