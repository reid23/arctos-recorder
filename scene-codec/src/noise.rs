//! The encoder's estimate of the camera's temporal noise by brightness, from
//! frame-to-frame differences of a sample of blocks: noise is what a still
//! scene does from one frame to the next.
//!
//! When much of the picture really changes (the camera knocked, someone in
//! front of it), the differences are change, not noise; taken for noise,
//! they would have the coder skip what changed. The sensor's noise changes
//! only as slowly as the light, so frames where most of the picture
//! changed aren't measured (see the encoder), and the estimate is the median
//! of the last seconds' measurements, which a few spoiled ones can't move.

/// Brightness buckets of 16 levels.
use std::collections::VecDeque;

const LEVELS: usize = 16;
/// Every `SAMPLE_STRIDE`th 8x8 block across and down is sampled.
const SAMPLE_STRIDE: usize = 4;

pub struct NoiseEstimate {
    /// Noise variance by plane and the luma level of the samples' position.
    variance: [[f32; LEVELS]; 3],
    /// The latest measurements of each, oldest first.
    history: [[VecDeque<f32>; LEVELS]; 3],
    /// The sampled blocks' samples in the previous frame, by plane.
    previous: [Vec<u8>; 3],
}

/// Measurements each estimate is taken from: some nine seconds' worth, at
/// one every four frames.
const HISTORY: usize = 128;
/// Measured temporal noise runs about this much over the robust estimate.
const CORRECTION: f32 = 1.25;

impl NoiseEstimate {
    pub fn new() -> Self {
        NoiseEstimate { variance: [[4.0; LEVELS]; 3], history: Default::default(), previous: Default::default() }
    }

    /// Keeps a frame's samples for [`Self::measure`] to compare the next
    /// frame with.
    pub fn remember(&mut self, planes: [&[u8]; 3], width: usize, height: usize) {
        for (plane, (samples, previous)) in planes.iter().zip(&mut self.previous).enumerate() {
            let shift = (plane > 0) as usize;
            let (w, h) = (width >> shift, height >> shift);
            previous.clear();
            for by in (0..h / 8).step_by(SAMPLE_STRIDE) {
                for y in by * 8..by * 8 + 8 {
                    for bx in (0..w / 8).step_by(SAMPLE_STRIDE) {
                        previous.extend_from_slice(&samples[y * w + bx * 8..y * w + bx * 8 + 8]);
                    }
                }
            }
        }
    }

    /// Updates the estimate with the frame after the one remembered. Per
    /// plane and brightness, the median absolute difference gives a first
    /// estimate robust to what moves, then the mean square of differences
    /// within 2.5 of those deviations (corrected for the trimming) refines it.
    pub fn measure(&mut self, planes: [&[u8]; 3], width: usize, height: usize) {
        for plane in 0..3 {
            let shift = (plane > 0) as usize;
            let (w, h) = (width >> shift, height >> shift);
            let mut histograms = [[0u32; 256]; LEVELS];
            let mut at = 0;
            let had_previous = !self.previous[plane].is_empty();
            for by in (0..h / 8).step_by(SAMPLE_STRIDE) {
                for y in by * 8..by * 8 + 8 {
                    for bx in (0..w / 8).step_by(SAMPLE_STRIDE) {
                        for x in bx * 8..bx * 8 + 8 {
                            let sample = planes[plane][y * w + x];
                            if had_previous {
                                let difference = (sample as i32 - self.previous[plane][at] as i32).unsigned_abs() as usize;
                                let level = planes[0][(y << shift) * width + (x << shift)] as usize / 16;
                                histograms[level][difference] += 1;
                            }
                            at += 1;
                        }
                    }
                }
            }
            self.previous[plane].clear();
            if !had_previous {
                continue;
            }
            for (level, histogram) in histograms.iter().enumerate() {
                let total: u32 = histogram.iter().sum();
                if total < 2000 {
                    continue;
                }
                // The median of |d|, interpolated within its bin: an integer
                // |d| stands for [d - 0.5, d + 0.5].
                let mut below = 0;
                let mut median = 0f32;
                for (difference, &count) in histogram.iter().enumerate() {
                    if 2 * (below + count) >= total {
                        let into = (total as f32 / 2.0 - below as f32) / count as f32;
                        median = if difference == 0 { into * 0.5 } else { difference as f32 - 0.5 + into };
                        break;
                    }
                    below += count;
                }
                let limit = (2.5 * 1.4826 * median).max(1.0);
                let (mut sum, mut count) = (0f64, 0f64);
                for (difference, &n) in histogram.iter().enumerate() {
                    if difference as f32 <= limit {
                        sum += (difference * difference) as f64 * n as f64;
                        count += n as f64;
                    }
                }
                // A difference of two frames has twice the noise; trimming
                // at 2.5 deviations keeps 91% of a Gaussian's variance.
                let estimate = (sum / count) as f32 / 0.9113 / 2.0 * CORRECTION;
                let history = &mut self.history[plane][level];
                if history.len() == HISTORY {
                    history.pop_front();
                }
                history.push_back(estimate);
                let mut sorted: Vec<f32> = history.iter().copied().collect();
                sorted.sort_by(f32::total_cmp);
                self.variance[plane][level] = sorted[sorted.len() / 2];
            }
        }
    }

    pub fn at(&self, plane: usize, luma_level: u32) -> f32 {
        self.variance[plane][(luma_level as usize / 16).min(LEVELS - 1)]
    }
}
