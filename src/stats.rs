//! Cheap per-stage timing statistics.
//!
//! Judder reports are useless without numbers, so each pipeline stage keeps
//! a fixed-size ring of recent durations (microseconds). Recording is one
//! array write; the average/p95/max are computed only when printed (once a
//! second at most, and at exit), never on the hot path.

use std::time::Duration;

const SAMPLES: usize = 240;

#[derive(Debug, Clone)]
pub struct StageStats {
    samples: [u32; SAMPLES],
    count: u64,
    cursor: usize,
}

impl Default for StageStats {
    fn default() -> Self {
        Self {
            samples: [0; SAMPLES],
            count: 0,
            cursor: 0,
        }
    }
}

impl StageStats {
    pub fn record(&mut self, duration: Duration) {
        let micros = duration.as_micros().min(u128::from(u32::MAX)) as u32;
        self.samples[self.cursor] = micros;
        self.cursor = (self.cursor + 1) % SAMPLES;
        self.count += 1;
    }

    #[allow(dead_code)] // used by tests
    pub fn count(&self) -> u64 {
        self.count
    }

    fn recent(&self) -> &[u32] {
        let filled = (self.count as usize).min(SAMPLES);
        &self.samples[..filled]
    }

    /// (average, p95, max) in milliseconds over the recent window.
    pub fn summary_ms(&self) -> Option<(f64, f64, f64)> {
        let recent = self.recent();
        if recent.is_empty() {
            return None;
        }
        let mut sorted: Vec<u32> = recent.to_vec();
        sorted.sort_unstable();
        let avg = sorted.iter().map(|&v| f64::from(v)).sum::<f64>() / sorted.len() as f64;
        let p95_index = ((sorted.len() as f64 * 0.95).ceil() as usize).clamp(1, sorted.len()) - 1;
        Some((
            avg / 1000.0,
            f64::from(sorted[p95_index]) / 1000.0,
            f64::from(*sorted.last().unwrap()) / 1000.0,
        ))
    }

    pub fn describe(&self, label: &str) -> Option<String> {
        let (avg, p95, max) = self.summary_ms()?;
        Some(format!(
            "{label} avg {avg:.2}ms p95 {p95:.2}ms max {max:.2}ms"
        ))
    }
}

/// Presented-frame rate and inter-frame gaps.
///
/// Two views: totals for the whole session (exit line) and a rolling
/// interval that resets every time it is described (the 5-second stats
/// line). The old meter only had cumulative worst-gap/hitch counters, so
/// one early stall haunted every later line and the numbers could not
/// show whether things were improving.
///
/// A hitch is a gap above 50 ms. The previous 34 ms threshold fired on
/// ordinary jitter of a 30 fps source (33 ms frame interval), counting
/// hundreds of "hitches" in healthy playback.
#[derive(Debug, Default)]
pub struct FpsMeter {
    presented: u64,
    first_at: Option<std::time::Instant>,
    last_at: Option<std::time::Instant>,
    worst_gap: Duration,
    hitches: u64,
    interval_start: Option<std::time::Instant>,
    interval_presented: u64,
    interval_worst_gap: Duration,
    interval_hitches: u64,
}

const HITCH_GAP: Duration = Duration::from_millis(50);

impl FpsMeter {
    pub fn record(&mut self, now: std::time::Instant) {
        if self.first_at.is_none() {
            self.first_at = Some(now);
        }
        if self.interval_start.is_none() {
            self.interval_start = Some(now);
        }
        if let Some(last) = self.last_at {
            let gap = now.duration_since(last);
            if gap > self.worst_gap {
                self.worst_gap = gap;
            }
            // A gap that started before this interval belongs to the
            // previous report, not this one.
            let in_interval = self.interval_start.is_some_and(|start| last >= start);
            if in_interval && gap > self.interval_worst_gap {
                self.interval_worst_gap = gap;
            }
            if gap > HITCH_GAP {
                self.hitches += 1;
                if in_interval {
                    self.interval_hitches += 1;
                }
            }
        }
        self.last_at = Some(now);
        self.presented += 1;
        self.interval_presented += 1;
    }

    #[allow(dead_code)] // used by tests
    pub fn presented(&self) -> u64 {
        self.presented
    }

    pub fn average_fps(&self) -> f64 {
        match (self.first_at, self.last_at) {
            (Some(first), Some(last)) if self.presented > 1 => {
                let secs = last.duration_since(first).as_secs_f64();
                if secs > 0.0 {
                    (self.presented - 1) as f64 / secs
                } else {
                    0.0
                }
            }
            _ => 0.0,
        }
    }

    /// Describe the interval since the last call (or the first frame)
    /// and reset the interval counters. Session totals are untouched.
    pub fn describe_interval(&mut self, now: std::time::Instant) -> String {
        let secs = self
            .interval_start
            .map(|start| now.duration_since(start).as_secs_f64())
            .unwrap_or(0.0);
        let fps = if secs > 0.0 {
            self.interval_presented as f64 / secs
        } else {
            0.0
        };
        let text = format!(
            "{fps:.1} fps presented (last {:.0}s), worst gap {:.1}ms, {} hitches (>50ms)",
            secs.max(1.0),
            self.interval_worst_gap.as_secs_f64() * 1000.0,
            self.interval_hitches
        );
        self.interval_start = Some(now);
        self.interval_presented = 0;
        self.interval_worst_gap = Duration::ZERO;
        self.interval_hitches = 0;
        text
    }

    /// Whole-session totals for the exit line.
    pub fn describe(&self) -> String {
        format!(
            "{:.1} fps presented avg (session), worst frame gap {:.1}ms, {} hitches (>50ms)",
            self.average_fps(),
            self.worst_gap.as_secs_f64() * 1000.0,
            self.hitches
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_stats_have_no_summary() {
        let stats = StageStats::default();
        assert_eq!(stats.summary_ms(), None);
        assert_eq!(stats.describe("decode"), None);
    }

    #[test]
    fn summary_reports_avg_p95_max() {
        let mut stats = StageStats::default();
        for ms in 1..=100u64 {
            stats.record(Duration::from_millis(ms));
        }
        let (avg, p95, max) = stats.summary_ms().unwrap();
        assert!((avg - 50.5).abs() < 0.01);
        assert_eq!(p95, 95.0);
        assert_eq!(max, 100.0);
        assert_eq!(stats.count(), 100);
    }

    #[test]
    fn ring_keeps_only_recent_samples() {
        let mut stats = StageStats::default();
        for _ in 0..SAMPLES {
            stats.record(Duration::from_millis(100));
        }
        for _ in 0..SAMPLES {
            stats.record(Duration::from_millis(2));
        }
        let (avg, _, max) = stats.summary_ms().unwrap();
        assert_eq!(avg, 2.0);
        assert_eq!(max, 2.0);
        assert_eq!(stats.count(), (SAMPLES * 2) as u64);
    }

    #[test]
    fn fps_meter_counts_hitches() {
        let mut meter = FpsMeter::default();
        let start = std::time::Instant::now();
        meter.record(start);
        meter.record(start + Duration::from_millis(16));
        meter.record(start + Duration::from_millis(32));
        meter.record(start + Duration::from_millis(132));
        assert_eq!(meter.presented(), 4);
        assert!(meter.describe().contains("1 hitches"));
    }

    #[test]
    fn thirty_fps_jitter_is_not_a_hitch() {
        // A 30 fps source has 33 ms intervals; 40 ms jitter is healthy
        // playback, not a hitch. The old 34 ms threshold counted it.
        let mut meter = FpsMeter::default();
        let start = std::time::Instant::now();
        for i in 0..10 {
            meter.record(start + Duration::from_millis(i * 40));
        }
        assert!(meter.describe().contains("0 hitches"));
    }

    #[test]
    fn interval_stats_reset_between_reports() {
        let mut meter = FpsMeter::default();
        let start = std::time::Instant::now();
        meter.record(start);
        meter.record(start + Duration::from_millis(500));
        let first = meter.describe_interval(start + Duration::from_secs(5));
        assert!(first.contains("worst gap 500.0ms"), "{first}");
        assert!(first.contains("1 hitches"), "{first}");
        // Next interval is clean even though session totals remember.
        for i in 1..=10 {
            meter.record(start + Duration::from_secs(5) + Duration::from_millis(i * 16));
        }
        let second = meter.describe_interval(start + Duration::from_secs(10));
        assert!(second.contains("0 hitches"), "{second}");
        // Session totals remember both stalls (500 ms and the 4.5 s gap
        // between intervals).
        assert!(meter.describe().contains("2 hitches"));
    }
}
