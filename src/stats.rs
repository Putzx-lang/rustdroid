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

/// Frames-per-second over a sliding one-second window, from presentation
/// timestamps. Also tracks inter-frame gaps: a gap above ~2 frame intervals
/// at 60 fps is a visible hitch, so the worst gap is reported.
#[derive(Debug, Default)]
pub struct FpsMeter {
    presented: u64,
    first_at: Option<std::time::Instant>,
    last_at: Option<std::time::Instant>,
    worst_gap: Duration,
    hitches: u64,
}

impl FpsMeter {
    pub fn record(&mut self, now: std::time::Instant) {
        if self.first_at.is_none() {
            self.first_at = Some(now);
        }
        if let Some(last) = self.last_at {
            let gap = now.duration_since(last);
            if gap > self.worst_gap {
                self.worst_gap = gap;
            }
            if gap > Duration::from_millis(34) {
                self.hitches += 1;
            }
        }
        self.last_at = Some(now);
        self.presented += 1;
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

    pub fn describe(&self) -> String {
        format!(
            "{:.1} fps presented avg, worst frame gap {:.1}ms, {} hitches (>34ms)",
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
}
