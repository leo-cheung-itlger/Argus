//! In-memory NVMe host traffic for one physical controller. Use a single
//! stream per controller, even when several namespaces expose the same log.

use std::hash::{BuildHasher, RandomState};
use std::ops::Range;
use std::sync::LazyLock;

pub(crate) const DATA_UNIT_BYTES: u128 = 512_000;

/// Process-local only. Never use a drive number or model alone as identity.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ControllerId(u64);

#[derive(Clone, Copy)]
pub struct Sample {
    controller: ControllerId,
    index: u32,
    at: u64,
    read: u128,
    written: u128,
}

impl Sample {
    pub(crate) fn new(
        index: u32,
        model: &str,
        serial: &str,
        scope: &str,
        at: u64,
        read: u128,
        written: u128,
    ) -> Option<Self> {
        static KEYS: LazyLock<RandomState> = LazyLock::new(RandomState::new);
        let (model, serial) = (model.trim(), serial.trim());
        if scope != "controller" || model.is_empty() || serial.is_empty() || at == 0 {
            return None;
        }
        Some(Self {
            controller: ControllerId(KEYS.hash_one((model, serial))),
            index,
            at,
            read,
            written,
        })
    }

    /// Group samples by controller. Feed only one namespace per controller.
    pub fn controller(&self) -> ControllerId {
        self.controller
    }

    fn since(self, baseline: Self) -> Option<Interval> {
        // Lifetime bytes may overflow even when the delta fits.
        let bytes = |end: u128, start| end.checked_sub(start)?.checked_mul(DATA_UNIT_BYTES);
        Some(Interval {
            start_ms: baseline.at,
            end_ms: self.at,
            read_bytes: bytes(self.read, baseline.read)?,
            written_bytes: bytes(self.written, baseline.written)?,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Interval {
    /// Actual query times in Unix milliseconds, never rounded to midnight.
    pub start_ms: u64,
    pub end_ms: u64,
    pub read_bytes: u128,
    pub written_bytes: u128,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Usage {
    /// The first observation, a change of disk, or a counter discontinuity.
    NoBaseline,
    /// Both query timestamps coincide with consecutive local midnights.
    CompleteDay(Interval),
    /// Day to date, or the observed part of a day that just ended.
    PartialDay(Interval),
    /// A missed midnight. Do not credit this interval to either day.
    Unallocated(Interval),
    /// Invalid day bounds, duplicate or out-of-order sample. State unchanged.
    Ignored,
    /// The interval does not fit in bytes. The latest sample is retained.
    Overflow,
}

struct Window {
    day: Range<u64>,
    first: Sample,
    last: Sample,
}

#[derive(Default)]
pub struct Tracker {
    window: Option<Window>,
}

impl Tracker {
    /// Pass the two consecutive local midnights enclosing the new sample,
    /// expressed as Unix milliseconds. Midnight belongs to the new day and
    /// also closes the previous one. Day totals replace earlier partials.
    pub fn observe(&mut self, sample: Sample, day: Range<u64>) -> Usage {
        if !day.contains(&sample.at) {
            return Usage::Ignored;
        }
        let next = Window {
            day,
            first: sample,
            last: sample,
        };
        let Some(window) = self.window.as_mut() else {
            self.window = Some(next);
            return Usage::NoBaseline;
        };
        let last = window.last;
        if sample.at <= last.at || (next.day != window.day && next.day.start < window.day.end) {
            return Usage::Ignored;
        }
        // A reused drive number or the same identity on two drive numbers
        // cannot establish continuity. A zero counter may be unreported.
        if sample.controller != last.controller
            || sample.index != last.index
            || last.read == 0
            || last.written == 0
            || sample.read < last.read
            || sample.written < last.written
        {
            *window = next;
            return Usage::NoBaseline;
        }

        if next.day == window.day {
            window.last = sample;
            return sample
                .since(window.first)
                .map_or(Usage::Overflow, Usage::PartialDay);
        }

        let previous = std::mem::replace(window, next);
        if sample.at != previous.day.end {
            return sample
                .since(last)
                .map_or(Usage::Overflow, Usage::Unallocated);
        }
        match sample.since(previous.first) {
            None => Usage::Overflow,
            Some(delta) if previous.first.at == previous.day.start => Usage::CompleteDay(delta),
            Some(delta) => Usage::PartialDay(delta),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    // Short synthetic day bounds, except in tests exercising real durations.
    fn sample(serial: &str, at: u64, read: u128, written: u128) -> Sample {
        Sample::new(0, "Contoso", serial, "controller", at, read, written).unwrap()
    }

    fn interval(start_ms: u64, end_ms: u64, read_bytes: u128, written_bytes: u128) -> Interval {
        Interval {
            start_ms,
            end_ms,
            read_bytes,
            written_bytes,
        }
    }

    #[test]
    fn same_model_controllers_have_independent_daily_totals() {
        let mut disks = HashMap::<ControllerId, Tracker>::new();
        let mut observe = |s: Sample, day| disks.entry(s.controller()).or_default().observe(s, day);
        assert_eq!(observe(sample("A", 10, 1, 2), 10..20), Usage::NoBaseline);
        assert_eq!(observe(sample("B", 10, 8, 9), 10..20), Usage::NoBaseline);
        assert_eq!(
            observe(sample("B", 20, 8, 10), 20..30),
            Usage::CompleteDay(interval(10, 20, 0, 512_000))
        );
        assert_eq!(
            observe(sample("A", 20, 4, 10_002), 20..30),
            Usage::CompleteDay(interval(10, 20, 1_536_000, 5_120_000_000))
        );
    }

    #[test]
    fn only_two_exact_local_midnights_close_a_day_and_seed_the_next() {
        let hour = 3_600_000;
        let start = 16 * hour;
        let end = start + 23 * hour;
        let next = end + 25 * hour;
        let mut disk = Tracker::default();
        disk.observe(sample("A", start, 3, 4), start..end);
        assert_eq!(
            disk.observe(sample("A", end - 1, 4, 4), start..end),
            Usage::PartialDay(interval(start, end - 1, 512_000, 0))
        );
        assert_eq!(
            disk.observe(sample("A", end, 5, 5), end..next),
            Usage::CompleteDay(interval(start, end, 1_024_000, 512_000))
        );
        assert_eq!(
            disk.observe(sample("A", next, 5, 5), next..next + 24 * hour),
            Usage::CompleteDay(interval(end, next, 0, 0))
        );
    }

    #[test]
    fn sleep_preserves_only_the_unallocated_gap_across_one_or_more_midnights() {
        for wake_day in [20, 50] {
            let mut disk = Tracker::default();
            disk.observe(sample("A", 10, 1, 2), 10..20);
            disk.observe(sample("A", 19, 6, 7), 10..20);
            let wake = wake_day + 1;
            let end = wake_day + 10;
            assert_eq!(
                disk.observe(sample("A", wake, 8, 8), wake_day..end),
                Usage::Unallocated(interval(19, wake, 1_024_000, 512_000))
            );
            assert_eq!(
                disk.observe(sample("A", end, 9, 8), end..end + 10),
                Usage::PartialDay(interval(wake, end, 512_000, 0))
            );
        }
    }

    #[test]
    fn replacement_or_either_counter_regressing_breaks_continuity() {
        for (serial, read, written) in [("B", 90, 90), ("A", 4, 9), ("A", 9, 4)] {
            let mut disk = Tracker::default();
            disk.observe(sample("A", 10, 1, 1), 10..20);
            disk.observe(sample("A", 12, 5, 5), 10..20);
            assert_eq!(
                disk.observe(sample(serial, 14, read, written), 10..20),
                Usage::NoBaseline
            );
            assert_eq!(
                disk.observe(sample(serial, 20, read, written + 1), 20..30),
                Usage::PartialDay(interval(14, 20, 0, 512_000))
            );
        }
    }

    #[test]
    fn conflicting_drive_numbers_do_not_share_a_baseline() {
        let mut disk = Tracker::default();
        disk.observe(sample("A", 10, 5, 7), 10..20);
        let mut other = sample("A", 12, 50, 70);
        other.index = 1;
        assert_eq!(disk.observe(other, 10..20), Usage::NoBaseline);
        assert_eq!(
            disk.observe(sample("A", 14, 51, 71), 10..20),
            Usage::NoBaseline
        );
    }

    #[test]
    fn stale_samples_and_inconsistent_boundaries_do_not_move_the_baseline() {
        let mut disk = Tracker::default();
        disk.observe(sample("A", 12, 5, 7), 10..20);
        for (at, day) in [(12, 10..20), (11, 10..20), (13, 12..21), (20, 10..20)] {
            assert_eq!(disk.observe(sample("A", at, 90, 90), day), Usage::Ignored);
        }
        assert_eq!(
            disk.observe(sample("A", 19, 6, 8), 10..20),
            Usage::PartialDay(interval(12, 19, 512_000, 512_000))
        );
    }

    #[test]
    fn subtracts_in_u128_and_rejects_unrepresentable_deltas() {
        let max = u128::MAX;
        let mut disk = Tracker::default();
        disk.observe(sample("A", 10, max - 2, max - 3), 10..20);
        assert_eq!(
            disk.observe(sample("A", 20, max, max), 20..30),
            Usage::CompleteDay(interval(10, 20, 1_024_000, 1_536_000))
        );
        for (read, written) in [(1, max), (max, 1)] {
            let mut disk = Tracker::default();
            disk.observe(sample("A", 10, 1, 1), 10..20);
            assert_eq!(
                disk.observe(sample("A", 20, read, written), 20..30),
                Usage::Overflow
            );
            assert_eq!(
                disk.observe(sample("A", 21, read, written), 20..30),
                Usage::PartialDay(interval(20, 21, 0, 0))
            );
        }
    }

    #[test]
    fn a_zero_lifetime_counter_breaks_the_series_even_if_it_recovers() {
        for (read, written) in [(0, 8), (8, 0)] {
            let mut disk = Tracker::default();
            disk.observe(sample("A", 10, 2, 2), 10..20);
            assert_eq!(
                disk.observe(sample("A", 12, read, written), 10..20),
                Usage::NoBaseline
            );
            assert_eq!(
                disk.observe(sample("A", 14, 9, 9), 10..20),
                Usage::NoBaseline
            );
            assert_eq!(
                disk.observe(sample("A", 16, 9, 9), 10..20),
                Usage::PartialDay(interval(14, 16, 0, 0))
            );
        }
    }

    #[test]
    fn rejects_missing_identity_or_time_and_device_scope() {
        assert!(Sample::new(0, "Contoso", " ", "controller", 10, 1, 1).is_none());
        assert!(Sample::new(0, "", "A", "controller", 10, 1, 1).is_none());
        assert!(Sample::new(0, "Contoso", "A", "device", 10, 1, 1).is_none());
        assert!(Sample::new(0, "Contoso", "A", "controller", 0, 1, 1).is_none());
    }
}
