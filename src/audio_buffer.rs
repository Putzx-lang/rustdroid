//! Bounded ring buffer for decoded audio samples (interleaved f32).
//!
//! Audio latency is queue length: whatever sits in this buffer is delay
//! between the phone and the speakers. The buffer is therefore small
//! (a few hundred milliseconds at most) and, when the producer outruns the
//! playback device, the *oldest* samples are dropped instead of letting
//! latency grow. Underruns produce silence, never a stall.

/// How many frames the playback thread should write to the device now.
///
/// The device buffer is a queue: every frame in it is latency. Writing
/// only up to a small target padding (and only real samples, never
/// silence padding) keeps that queue short. The old loop filled the
/// whole device buffer every iteration, so audio always waited the full
/// buffer duration (60 ms) behind the picture.
pub fn frames_to_write(
    padding_frames: u32,
    target_frames: u32,
    ring_frames: usize,
    buffer_frames: u32,
) -> u32 {
    let room = buffer_frames.saturating_sub(padding_frames);
    let wanted = target_frames.saturating_sub(padding_frames);
    wanted
        .min(room)
        .min(ring_frames.min(u32::MAX as usize) as u32)
}

pub struct AudioRing {
    samples: Vec<f32>,
    read: usize,
    len: usize,
    dropped_samples: u64,
    underrun_samples: u64,
}

impl AudioRing {
    /// Capacity in interleaved samples (frames * channels).
    pub fn new(capacity_samples: usize) -> Self {
        Self {
            samples: vec![0.0; capacity_samples.max(1)],
            read: 0,
            len: 0,
            dropped_samples: 0,
            underrun_samples: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    #[allow(dead_code)] // used by tests
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn dropped_samples(&self) -> u64 {
        self.dropped_samples
    }

    pub fn underrun_samples(&self) -> u64 {
        self.underrun_samples
    }

    /// Push interleaved samples, dropping the oldest ones if needed to fit.
    /// A single push larger than the whole buffer keeps only its newest
    /// tail.
    pub fn push(&mut self, input: &[f32]) {
        let capacity = self.samples.len();
        let input = if input.len() > capacity {
            self.dropped_samples += (input.len() - capacity) as u64;
            &input[input.len() - capacity..]
        } else {
            input
        };
        let overflow = (self.len + input.len()).saturating_sub(capacity);
        if overflow > 0 {
            self.read = (self.read + overflow) % capacity;
            self.len -= overflow;
            self.dropped_samples += overflow as u64;
        }
        let write = (self.read + self.len) % capacity;
        let first = (capacity - write).min(input.len());
        self.samples[write..write + first].copy_from_slice(&input[..first]);
        if first < input.len() {
            self.samples[..input.len() - first].copy_from_slice(&input[first..]);
        }
        self.len += input.len();
    }

    /// Fill `out` completely; missing samples become silence.
    pub fn pop_into(&mut self, out: &mut [f32]) {
        let capacity = self.samples.len();
        let available = self.len.min(out.len());
        let first = (capacity - self.read).min(available);
        out[..first].copy_from_slice(&self.samples[self.read..self.read + first]);
        if first < available {
            out[first..available].copy_from_slice(&self.samples[..available - first]);
        }
        self.read = (self.read + available) % capacity;
        self.len -= available;
        if available < out.len() {
            self.underrun_samples += (out.len() - available) as u64;
            out[available..].fill(0.0);
        }
    }

    /// Drop oldest samples until at most `max_samples` remain. Used by
    /// the producer to cap queued latency after a hiccup: samples that
    /// waited in the ring are stale, playing them late only adds delay.
    pub fn trim_to(&mut self, max_samples: usize) {
        if self.len > max_samples {
            let overflow = self.len - max_samples;
            self.read = (self.read + overflow) % self.samples.len();
            self.len -= overflow;
            self.dropped_samples += overflow as u64;
        }
    }

    /// Drop everything buffered (used when playback (re)starts so stale
    /// audio from before a hiccup is never played late).
    pub fn clear(&mut self) {
        self.read = 0;
        self.len = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_pop_roundtrip_with_wraparound() {
        let mut ring = AudioRing::new(8);
        ring.push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        let mut out = [0.0; 4];
        ring.pop_into(&mut out);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
        ring.push(&[7.0, 8.0, 9.0, 10.0]);
        let mut out = [0.0; 6];
        ring.pop_into(&mut out);
        assert_eq!(out, [5.0, 6.0, 7.0, 8.0, 9.0, 10.0]);
        assert!(ring.is_empty());
    }

    #[test]
    fn overflow_drops_oldest_not_newest() {
        let mut ring = AudioRing::new(4);
        ring.push(&[1.0, 2.0, 3.0]);
        ring.push(&[4.0, 5.0, 6.0]);
        assert_eq!(ring.dropped_samples(), 2);
        let mut out = [0.0; 4];
        ring.pop_into(&mut out);
        assert_eq!(out, [3.0, 4.0, 5.0, 6.0]);
    }

    #[test]
    fn oversized_push_keeps_newest_tail() {
        let mut ring = AudioRing::new(3);
        ring.push(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        assert_eq!(ring.dropped_samples(), 2);
        let mut out = [0.0; 3];
        ring.pop_into(&mut out);
        assert_eq!(out, [3.0, 4.0, 5.0]);
    }

    #[test]
    fn underrun_is_silence_and_counted() {
        let mut ring = AudioRing::new(8);
        ring.push(&[0.5, -0.5]);
        let mut out = [9.0; 4];
        ring.pop_into(&mut out);
        assert_eq!(out, [0.5, -0.5, 0.0, 0.0]);
        assert_eq!(ring.underrun_samples(), 2);
    }

    #[test]
    fn frames_to_write_caps_at_target_and_real_samples() {
        // Empty device buffer, plenty in ring: write only the target.
        assert_eq!(frames_to_write(0, 1440, 100_000, 2880), 1440);
        // Padding already at target: write nothing.
        assert_eq!(frames_to_write(1440, 1440, 100_000, 2880), 0);
        // Never write silence: limited by real ring samples.
        assert_eq!(frames_to_write(0, 1440, 960, 2880), 960);
        assert_eq!(frames_to_write(0, 1440, 0, 2880), 0);
        // Never exceed device room.
        assert_eq!(frames_to_write(2800, 4000, 100_000, 2880), 80);
    }

    #[test]
    fn trim_to_drops_oldest_and_counts() {
        let mut ring = AudioRing::new(8);
        ring.push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        ring.trim_to(4);
        assert_eq!(ring.len(), 4);
        assert_eq!(ring.dropped_samples(), 2);
        let mut out = [0.0; 4];
        ring.pop_into(&mut out);
        assert_eq!(out, [3.0, 4.0, 5.0, 6.0]);
        ring.trim_to(4);
        assert_eq!(ring.dropped_samples(), 2);
    }

    #[test]
    fn clear_drops_buffered_audio() {
        let mut ring = AudioRing::new(8);
        ring.push(&[1.0, 2.0, 3.0]);
        ring.clear();
        assert!(ring.is_empty());
        let mut out = [9.0; 2];
        ring.pop_into(&mut out);
        assert_eq!(out, [0.0, 0.0]);
    }
}
