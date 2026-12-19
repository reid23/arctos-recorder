use crate::noise::NoiseEstimate;
use crate::predict::{Plane, displacement, predict, predict_macroblock_luma};
use crate::rans::{self, Models};
use crate::syntax::{self, BitWriter, Coder, Mode};
use crate::transform;
use crate::{CHROMA_TABLE, INTER_FRAME, KEYFRAME, LUMA_TABLE};

/// The encoder's choices; none of them is in the format.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// Multiplies JPEG's example tables into the quantizer steps; 0.4 is
    /// JPEG's quality 80.
    pub quality_scale: f32,
    /// Intra coefficients under this many noise deviations are dropped.
    pub noise_threshold: f32,
    /// Residual coefficients under this many noise deviations are dropped
    /// when refreshing an area that has drifted from the scene rather than
    /// changed at once: what's left of the difference is mostly noise.
    pub refresh_threshold: f32,
    /// How far the reference may stray from the scene, as a mean square
    /// error, beyond what the noise allows (below).
    pub skip_error: f32,
    /// ...plus this fraction of the noise variance: a reference no further
    /// from the scene than the camera's own frames is no worse than them.
    pub skip_noise: f32,
    /// How much of each frame's evidence of change a macroblock's running
    /// tally takes.
    pub smoothing: f32,
    /// Whether to follow the camera's sway by displacing the reference.
    /// Where cameras sway, it keeps what moves as close to the scene as
    /// JPEG gets it, and saves some 8%; it has the whole picture resampled
    /// every few frames.
    pub follow_sway: bool,
    /// How far, in eighths of a sample, the estimated displacement strays
    /// before the frame's displacement follows it: every change has the
    /// encoder resample the whole picture.
    pub offset_hysteresis: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            quality_scale: 0.4,
            noise_threshold: 1.5,
            refresh_threshold: 3.5,
            skip_error: 3.0,
            skip_noise: 1.5,
            smoothing: 0.25,
            follow_sway: true,
            offset_hysteresis: 0.8,
        }
    }
}

/// What a frame came to.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameSummary {
    pub keyframe: bool,
    /// The frame's displacement, in eighths of a luma sample.
    pub offset: [i32; 2],
    pub bytes: usize,
    pub skipped: usize,
    pub inter: usize,
    pub intra: usize,
}

pub struct Encoder {
    width: usize,
    height: usize,
    settings: Settings,
    /// Quantizer steps, luma then chroma.
    steps: [[i32; 64]; 2],
    /// 2^16 over each quantizer step.
    reciprocals: [[i32; 64]; 2],
    smallest_step: [f32; 2],
    reference: [Vec<u8>; 3],
    /// The reference as predicted at the frame's displacement, kept so each
    /// macroblock is resampled once when the displacement changes rather
    /// than every frame; and the displacement each macroblock of it is for.
    aligned: [Vec<u8>; 3],
    aligned_at: Vec<Option<[i32; 2]>>,
    /// Per macroblock: the displacement its reference was coded at.
    written: Vec<[i32; 2]>,
    /// Per macroblock: the running tally of how far its reference has
    /// strayed from the scene beyond what noise explains.
    excess: Vec<f32>,
    modes: Vec<Mode>,
    /// Per macroblock: whether it was skipped last frame for being still,
    /// rather than for being over the budget.
    still: Vec<bool>,
    /// The frame's displacement, in eighths of a luma sample, and unrounded.
    offset: [i32; 2],
    offset_estimate: [f32; 2],
    noise: NoiseEstimate,
    models: Models,
    symbols: rans::Encoder,
    raw: BitWriter,
    /// Frames coded so far.
    frames: u64,
}

struct Encoding<'a> {
    symbols: &'a mut rans::Encoder,
    raw: &'a mut BitWriter,
}

impl Coder for Encoding<'_> {
    const DECODING: bool = false;

    #[inline]
    fn symbol(&mut self, models: &mut Models, context: usize, value: u32) -> u32 {
        self.symbols.push(models.offset(context) + value as usize);
        value
    }

    #[inline]
    fn raw(&mut self, bits: u32, value: u32) -> u32 {
        self.raw.put(bits, value);
        value
    }
}

impl Encoder {
    /// An encoder of `width` x `height` frames, both multiples of 16.
    pub fn new(width: usize, height: usize, settings: Settings) -> Encoder {
        assert!(width.is_multiple_of(16) && height.is_multiple_of(16), "frames must be whole macroblocks");
        let scale = |table: &[u16; 64]| table.map(|step| ((step as f32 * settings.quality_scale).round() as i32).max(1));
        let macroblocks = (width / 16) * (height / 16);
        let steps = [scale(&LUMA_TABLE), scale(&CHROMA_TABLE)];
        Encoder {
            width,
            height,
            settings,
            steps,
            reciprocals: steps.map(|table| table.map(|step| ((1 << 16) + step / 2) / step)),
            smallest_step: steps.map(|table| *table.iter().min().expect("64 steps") as f32),
            reference: [vec![0; width * height], vec![0; width * height / 4], vec![0; width * height / 4]],
            aligned: [vec![0; width * height], vec![0; width * height / 4], vec![0; width * height / 4]],
            aligned_at: vec![None; macroblocks],
            written: vec![[0; 2]; macroblocks],
            excess: vec![0.0; macroblocks],
            modes: vec![Mode::Intra; macroblocks],
            still: vec![false; macroblocks],
            offset: [0; 2],
            offset_estimate: [0.0; 2],
            noise: NoiseEstimate::new(),
            models: syntax::models(),
            symbols: rans::Encoder::default(),
            raw: BitWriter::default(),
            frames: 0,
        }
    }

    /// The reference picture, which the decoder's must match.
    #[doc(hidden)]
    pub fn reference(&self) -> [&[u8]; 3] {
        self.reference.each_ref().map(|plane| plane.as_slice())
    }

    /// Appends a record of a frame of three planes (I420, rows unpadded) to
    /// `out`: a keyframe if asked for, or if it is the first. Otherwise at
    /// most `most_coded` macroblocks are coded, if given, which bounds how
    /// long the frame takes: what else changed follows in later frames.
    pub fn encode(&mut self, planes: [&[u8]; 3], keyframe: bool, most_coded: Option<usize>, out: &mut Vec<u8>) -> FrameSummary {
        let (width, height) = (self.width, self.height);
        let phase = self.frames % NOISE_PERIOD;
        let keyframe = keyframe || self.frames == 0;
        self.frames += 1;
        let record = out.len();
        out.extend_from_slice(&[0; 4]);
        if keyframe {
            self.models = syntax::models();
            self.excess.iter_mut().for_each(|e| *e = 0.0);
            self.still.iter_mut().for_each(|still| *still = false);
        } else if self.settings.follow_sway {
            self.estimate_offset(planes[0]);
        }
        let start = out.len();
        out.push(if keyframe { KEYFRAME } else { INTER_FRAME });
        if keyframe {
            out.extend_from_slice(&(width as u16).to_le_bytes());
            out.extend_from_slice(&(height as u16).to_le_bytes());
            for steps in &self.steps {
                for &step in steps {
                    out.extend_from_slice(&(step as u16).to_le_bytes());
                }
            }
        }
        for o in self.offset {
            out.extend_from_slice(&(o as i16).to_le_bytes());
        }
        let mut summary = FrameSummary { keyframe, offset: self.offset, ..Default::default() };
        let mbw = width / 16;
        let macroblocks = mbw * (height / 16);
        let mut coded = 0;
        let mut suddenly_changed = 0;
        // How many macroblocks away a displaced prediction can read: its
        // displacement plus the filter's two samples.
        let most_shift = self.written.iter().map(|w| (self.offset[0] - w[0]).abs().max((self.offset[1] - w[1]).abs())).max().unwrap_or(0);
        let reach = 1 + (most_shift as usize / 8 + 2) / 16;
        let mut last_dc = [0i32; 3];
        let mut coder = Encoding { symbols: &mut self.symbols, raw: &mut self.raw };
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        for my in 0..height / 16 {
            if my > 0 && my % ROWS_PER_CHUNK == 0 {
                let mut chunk = Vec::new();
                coder.symbols.finish(&mut self.models, &mut chunk);
                self.models.adapt();
                chunks.push(chunk);
            }
            for mx in 0..mbw {
                let index = my * mbw + mx;
                let blocks = block_positions(mx, my);
                if !keyframe && self.aligned_at[index] != Some(self.offset) {
                    let shift = [self.offset[0] - self.written[index][0], self.offset[1] - self.written[index][1]];
                    let predicted = predict_macroblock(&self.reference, width, height, &blocks, shift);
                    write_macroblock(&mut self.aligned, width, height, &blocks, &predicted);
                    self.aligned_at[index] = Some(self.offset);
                }
                let (luma_sum, squared) = sample_macroblock(planes, self.aligned.each_ref().map(|p| p.as_slice()), width, mx, my);
                let level = luma_sum / 128;
                let variance = [self.noise.at(0, level), self.noise.at(1, level), self.noise.at(2, level)];
                let mut predictions = None;
                let mut sources = None;
                let mut threshold_variance = variance;
                let mode = if keyframe {
                    Mode::Intra
                } else {
                    let error = squared as f32;
                    let noise = 64.0 * (4.0 * variance[0] + variance[1] + variance[2]);
                    // Estimated error against the scene, over what's
                    // tolerated, per sample: noise averages out over frames,
                    // a real change lasts or is large at once.
                    let s = &self.settings;
                    let excess = (error - noise - s.skip_noise * noise) / 384.0 - s.skip_error;
                    let tally = &mut self.excess[index];
                    *tally = (1.0 - s.smoothing) * *tally + s.smoothing * excess;
                    let sudden = excess > 1.5 * noise / 384.0 + s.skip_error;
                    suddenly_changed += sudden as usize;
                    let left = if mx > 0 { self.modes[index - 1] } else { Mode::Skip };
                    let above = if my > 0 { self.modes[index - mbw] } else { Mode::Skip };
                    // Within a budget, spread evenly down the picture; a
                    // macroblock over it keeps its tally for a later frame.
                    let within_budget = most_coded.is_none_or(|most| coded < (most * (index + 1)).div_ceil(macroblocks));
                    self.still[index] = !sudden && *tally <= 0.0;
                    let mode = if self.still[index] || !within_budget {
                        Mode::Skip
                    } else {
                        *tally = 0.0;
                        coded += 1;
                        // What moved is coded faithfully, noise and all.
                        if sudden {
                            threshold_variance = [0.0; 3];
                        }
                        // Whichever leaves less to code, by sum of absolute
                        // differences from the prediction or the block's mean.
                        let predictions = predictions.insert(source_blocks(self.aligned.each_ref().map(|p| p.as_slice()), width, height, &blocks));
                        let sources = sources.insert(source_blocks(planes, width, height, &blocks));
                        let (mut inter_activity, mut intra_activity) = (0u32, 0u32);
                        for b in 0..6 {
                            let mean = (sources[b].iter().map(|&s| s as u32).sum::<u32>() / 64) as i32;
                            for k in 0..64 {
                                inter_activity += (sources[b][k] as i32 - predictions[b][k] as i32).unsigned_abs();
                                intra_activity += (sources[b][k] as i32 - mean).unsigned_abs();
                            }
                        }
                        if intra_activity + 64 < inter_activity { Mode::Intra } else { Mode::Inter }
                    };
                    syntax::code_mode(&mut coder, &mut self.models, left, above, mode)
                };
                self.modes[index] = mode;
                match mode {
                    Mode::Skip => summary.skipped += 1,
                    Mode::Inter => summary.inter += 1,
                    Mode::Intra => summary.intra += 1,
                }
                if mode == Mode::Skip {
                    continue;
                }
                let intra = mode == Mode::Intra;
                let predictions = if intra { [[0; 64]; 6] } else { predictions.unwrap_or_else(|| source_blocks(self.aligned.each_ref().map(|p| p.as_slice()), width, height, &blocks)) };
                let sources = sources.unwrap_or_else(|| source_blocks(planes, width, height, &blocks));
                self.written[index] = self.offset;
                // Displaced predictions of the macroblocks around read this one.
                for ny in my.saturating_sub(reach)..(my + reach + 1).min(height / 16) {
                    for nx in mx.saturating_sub(reach)..(mx + reach + 1).min(mbw) {
                        let neighbour = ny * mbw + nx;
                        if self.written[neighbour] != self.offset {
                            self.aligned_at[neighbour] = None;
                        }
                    }
                }
                self.aligned_at[index] = Some(self.offset);
                let mut previous_coded = false;
                for b in 0..6 {
                    let (plane, bx, by) = blocks[b];
                    let chroma = plane > 0;
                    let steps = &self.steps[chroma as usize];
                    let base: [i32; 64] = if intra { [128; 64] } else { predictions[b].map(|p| p as i32) };
                    let residual: [i32; 64] = std::array::from_fn(|k| sources[b][k] as i32 - base[k]);
                    let threshold = if intra { self.settings.noise_threshold } else { self.settings.refresh_threshold } * threshold_variance[plane].sqrt();
                    // The transform keeps energy, so a residual with less than
                    // the smallest coefficient that could be kept has none.
                    let smallest_kept = threshold.max((1.0 - DEAD_ZONE_ROUNDING) * self.smallest_step[chroma as usize]);
                    let energy: i32 = residual.iter().map(|r| r * r).sum();
                    let mut levels = if !intra && (energy as f32) < smallest_kept * smallest_kept {
                        [0; 64]
                    } else {
                        quantize(&transform::forward(&residual), &self.reciprocals[chroma as usize], threshold.ceil() as i32, intra)
                    };
                    if intra {
                        let dc = levels[0];
                        levels[0] = (dc - last_dc[plane]).clamp(-syntax::MOST_LEVEL, syntax::MOST_LEVEL);
                        last_dc[plane] += levels[0];
                    }
                    let nonzero = syntax::zigzag_mask(nonzero_mask(&levels));
                    previous_coded = syntax::encode_block(&mut coder, &mut self.models, chroma, intra, previous_coded, &levels, nonzero);
                    if intra {
                        levels[0] = last_dc[plane];
                    }
                    let reconstructed = reconstruct(&levels, steps, &base);
                    let (w, _) = plane_size(width, height, plane);
                    for y in 0..8 {
                        let row = (by * 8 + y) * w + bx * 8;
                        self.reference[plane][row..row + 8].copy_from_slice(&reconstructed[y * 8..y * 8 + 8]);
                        self.aligned[plane][row..row + 8].copy_from_slice(&reconstructed[y * 8..y * 8 + 8]);
                    }
                }
            }
        }
        // Noise changes slowly: a pair of frames in every few will do, but
        // not one where most of the picture changed, which isn't noise.
        match phase {
            0 if !keyframe && suddenly_changed < macroblocks / 2 => self.noise.measure(planes, width, height),
            phase if phase == NOISE_PERIOD - 1 => self.noise.remember(planes, width, height),
            _ => {}
        }
        let mut chunk = Vec::new();
        coder.symbols.finish(&mut self.models, &mut chunk);
        self.models.adapt();
        chunks.push(chunk);
        for chunk in &chunks {
            out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        }
        for chunk in &chunks {
            out.extend_from_slice(chunk);
        }
        out.extend_from_slice(&coder.raw.finish());
        let length = (out.len() - start) as u32;
        out[record..record + 4].copy_from_slice(&length.to_le_bytes());
        summary.bytes = out.len() - record;
        summary
    }

    /// The frame's displacement: one Lucas-Kanade step over macroblocks
    /// skipped last frame, taken as still, each predicted at its own
    /// displacement, then rounded to eighths of a sample.
    fn estimate_offset(&mut self, luma: &[u8]) {
        let (width, height) = (self.width, self.height);
        let mbw = width / 16;
        let aligned = &self.aligned[0];
        // Sums over every sample of gx^2, gx gy, gy^2, gx e, gy e, and of
        // gx, gy and e for taking out the mean difference, with gradients
        // doubled (central differences left unhalved).
        let (mut a, mut b) = ([0i64; 3], [0i64; 2]);
        let (mut gradient_x, mut gradient_y, mut difference) = (0i64, 0i64, 0i64);
        let mut samples = 0i64;
        for my in (1..height / 16 - 1).step_by(4) {
            for mx in (1..mbw - 1).step_by(4) {
                let index = my * mbw + mx;
                // Still last frame, and its prediction at that frame's displacement to hand.
                if !self.still[index] || self.aligned_at[index] != Some(self.offset) {
                    continue;
                }
                for y in my * 16 + 4..my * 16 + 12 {
                    for x in mx * 16 + 4..mx * 16 + 12 {
                        let at = y * width + x;
                        let gx = aligned[at + 1] as i64 - aligned[at - 1] as i64;
                        let gy = aligned[at + width] as i64 - aligned[at - width] as i64;
                        let e = luma[at] as i64 - aligned[at] as i64;
                        a[0] += gx * gx;
                        a[1] += gx * gy;
                        a[2] += gy * gy;
                        b[0] += gx * e;
                        b[1] += gy * e;
                        gradient_x += gx;
                        gradient_y += gy;
                        difference += e;
                    }
                }
                samples += 64;
            }
        }
        if samples == 0 {
            return;
        }
        // Differences less their mean, so a change of brightness doesn't
        // pass for a displacement; and the doubled gradients halved back.
        let mean = difference as f64 / samples as f64;
        let a = a.map(|v| v as f64 / 4.0);
        let b = [(b[0] as f64 - mean * gradient_x as f64) / 2.0, (b[1] as f64 - mean * gradient_y as f64) / 2.0];
        let determinant = a[0] * a[2] - a[1] * a[1];
        if determinant.abs() > 1e-6 {
            let step = [((a[2] * b[0] - a[1] * b[1]) / determinant) as f32, ((a[0] * b[1] - a[1] * b[0]) / determinant) as f32];
            // A camera on a tripod sways by fractions of a pixel a frame;
            // more is something else changing.
            if step[0].hypot(step[1]) < 1.0 {
                self.offset_estimate[0] += step[0];
                self.offset_estimate[1] += step[1];
            }
        }
        // The displacement only follows the estimate once it has clearly
        // moved: every change has the whole picture resampled.
        let limit = i16::MAX as f32 / 8.0;
        for axis in 0..2 {
            let estimate = self.offset_estimate[axis].clamp(-limit, limit) * 8.0;
            if (estimate - self.offset[axis] as f32).abs() > self.settings.offset_hysteresis {
                self.offset[axis] = estimate.round() as i32;
            }
        }
    }
}

/// Macroblock rows coded as one stretch of symbols; the models adapt
/// between stretches.
pub(crate) const ROWS_PER_CHUNK: usize = 4;

/// The noise estimate is updated once in this many frames.
const NOISE_PERIOD: u64 = 4;

/// Dead-zone rounding: a level rounds up only from this far into its step,
/// which spends fewer bits on what's barely there.
const DEAD_ZONE_ROUNDING: f32 = 0.35;

/// Quantizes coefficients, with dead-zone rounding, dropping those under
/// `threshold` (but an intra block's DC).
#[cfg(not(target_arch = "aarch64"))]
fn quantize(coefficients: &[i32; 64], reciprocals: &[i32; 64], threshold: i32, intra: bool) -> [i32; 64] {
    let rounding = (DEAD_ZONE_ROUNDING * 65536.0) as i32;
    let mut levels = [0i32; 64];
    for k in 0..64 {
        let c = coefficients[k];
        let magnitude = ((c.abs() * reciprocals[k] + rounding) >> 16).min(syntax::MOST_LEVEL);
        let kept = c.abs() >= threshold || (intra && k == 0);
        levels[k] = if kept { if c < 0 { -magnitude } else { magnitude } } else { 0 };
    }
    levels
}

#[cfg(target_arch = "aarch64")]
fn quantize(coefficients: &[i32; 64], reciprocals: &[i32; 64], threshold: i32, intra: bool) -> [i32; 64] {
    use std::arch::aarch64::*;
    let mut levels = [0i32; 64];
    // SAFETY: NEON is part of every aarch64 target; the loads and stores are
    // of the 64-element arrays, four at a time.
    unsafe {
        let rounding = vdupq_n_s32((DEAD_ZONE_ROUNDING * 65536.0) as i32);
        let most = vdupq_n_s32(syntax::MOST_LEVEL);
        let threshold = vdupq_n_s32(threshold);
        for k in (0..64).step_by(4) {
            let c = vld1q_s32(coefficients.as_ptr().add(k));
            let magnitude = vabsq_s32(c);
            let level = vminq_s32(vshrq_n_s32::<16>(vmlaq_s32(rounding, magnitude, vld1q_s32(reciprocals.as_ptr().add(k)))), most);
            // Negated where the coefficient is: (level ^ sign) - sign.
            let sign = vshrq_n_s32::<31>(c);
            let signed = vsubq_s32(veorq_s32(level, sign), sign);
            let kept = vcgeq_s32(magnitude, threshold);
            vst1q_s32(levels.as_mut_ptr().add(k), vreinterpretq_s32_u32(vandq_u32(vreinterpretq_u32_s32(signed), kept)));
        }
    }
    if intra {
        let c = coefficients[0];
        let magnitude = ((c.abs() * reciprocals[0] + (DEAD_ZONE_ROUNDING * 65536.0) as i32) >> 16).min(syntax::MOST_LEVEL);
        levels[0] = if c < 0 { -magnitude } else { magnitude };
    }
    levels
}

/// A mask of a block's nonzero levels, by raster position.
fn nonzero_mask(levels: &[i32; 64]) -> u64 {
    levels.iter().enumerate().fold(0, |mask, (k, &level)| mask | (((level != 0) as u64) << k))
}

/// Dequantizes and inverse transforms levels onto a base, as the decoder does.
pub(crate) fn reconstruct(levels: &[i32; 64], steps: &[i32; 64], base: &[i32; 64]) -> [u8; 64] {
    if levels.iter().all(|&level| level == 0) {
        return base.map(|b| b.clamp(0, 255) as u8);
    }
    let coefficients: [i32; 64] =
        std::array::from_fn(|k| (levels[k] * steps[k]).clamp(-transform::MOST_COEFFICIENT, transform::MOST_COEFFICIENT));
    let residual = transform::inverse(&coefficients);
    std::array::from_fn(|k| (base[k] + residual[k]).clamp(0, 255) as u8)
}

pub(crate) fn plane_size(width: usize, height: usize, plane: usize) -> (usize, usize) {
    if plane == 0 { (width, height) } else { (width / 2, height / 2) }
}

/// A macroblock's blocks: four luma, then one of each chroma, as (plane,
/// block column, block row).
pub(crate) fn block_positions(mx: usize, my: usize) -> [(usize, usize, usize); 6] {
    [(0, mx * 2, my * 2), (0, mx * 2 + 1, my * 2), (0, mx * 2, my * 2 + 1), (0, mx * 2 + 1, my * 2 + 1), (1, mx, my), (2, mx, my)]
}

/// A macroblock's luma sum and squared difference from the aligned
/// reference, from every other row: plenty to tell noise from change. The
/// sum is of 128 luma samples; the difference is scaled up to the whole.
#[cfg(not(target_arch = "aarch64"))]
fn sample_macroblock(planes: [&[u8]; 3], aligned: [&[u8]; 3], width: usize, mx: usize, my: usize) -> (u32, u32) {
    let (mut sum, mut squared) = (0u32, 0u32);
    for (plane, size, w) in [(0, 16, width), (1, 8, width / 2), (2, 8, width / 2)] {
        for row in (0..size).step_by(2) {
            let start = (my * size + row) * w + mx * size;
            for (&s, &a) in planes[plane][start..start + size].iter().zip(&aligned[plane][start..start + size]) {
                if plane == 0 {
                    sum += s as u32;
                }
                squared += (s.abs_diff(a) as u32).pow(2);
            }
        }
    }
    (sum, 2 * squared)
}

#[cfg(target_arch = "aarch64")]
fn sample_macroblock(planes: [&[u8]; 3], aligned: [&[u8]; 3], width: usize, mx: usize, my: usize) -> (u32, u32) {
    use std::arch::aarch64::*;
    let (luma, luma_aligned) = (planes[0], aligned[0]);
    let chroma_width = width / 2;
    assert!((my * 16 + 15) * width + mx * 16 + 16 <= luma.len().min(luma_aligned.len()));
    assert!((my * 8 + 7) * chroma_width + mx * 8 + 8 <= planes[1].len().min(planes[2].len()).min(aligned[1].len()).min(aligned[2].len()));
    // SAFETY: NEON is part of every aarch64 target, and the assertions above
    // keep every load inside its plane.
    unsafe {
        let mut sum = vdupq_n_u32(0);
        let mut squared = vdupq_n_u32(0);
        for row in (0..16).step_by(2) {
            let start = (my * 16 + row) * width + mx * 16;
            let s = vld1q_u8(luma.as_ptr().add(start));
            let a = vld1q_u8(luma_aligned.as_ptr().add(start));
            sum = vpadalq_u16(sum, vpaddlq_u8(s));
            let d = vabdq_u8(s, a);
            squared = vpadalq_u16(squared, vmull_u8(vget_low_u8(d), vget_low_u8(d)));
            squared = vpadalq_u16(squared, vmull_high_u8(d, d));
        }
        for plane in 1..3 {
            for row in (0..8).step_by(2) {
                let start = (my * 8 + row) * chroma_width + mx * 8;
                let d = vabd_u8(vld1_u8(planes[plane].as_ptr().add(start)), vld1_u8(aligned[plane].as_ptr().add(start)));
                squared = vpadalq_u16(squared, vmull_u8(d, d));
            }
        }
        (vaddvq_u32(sum), 2 * vaddvq_u32(squared))
    }
}

/// A macroblock's blocks of the reference, displaced by `shift` eighths of a luma sample.
fn predict_macroblock(reference: &[Vec<u8>; 3], width: usize, height: usize, blocks: &[(usize, usize, usize); 6], shift: [i32; 2]) -> [[u8; 64]; 6] {
    let [dx, dy] = displacement(0, shift);
    let (_, bx, by) = blocks[0];
    let luma = predict_macroblock_luma(Plane { samples: &reference[0], width, height }, bx * 8, by * 8, dx, dy);
    std::array::from_fn(|b| {
        if b < 4 {
            return luma[b];
        }
        let (plane, bx, by) = blocks[b];
        let (w, h) = plane_size(width, height, plane);
        let [dx, dy] = displacement(plane, shift);
        predict(Plane { samples: &reference[plane], width: w, height: h }, bx * 8, by * 8, dx, dy)
    })
}

/// A macroblock's blocks of the frame being coded.
fn source_blocks(planes: [&[u8]; 3], width: usize, height: usize, blocks: &[(usize, usize, usize); 6]) -> [[u8; 64]; 6] {
    std::array::from_fn(|b| {
        let (plane, bx, by) = blocks[b];
        let (w, _) = plane_size(width, height, plane);
        let mut block = [0u8; 64];
        for y in 0..8 {
            let row = (by * 8 + y) * w + bx * 8;
            block[y * 8..y * 8 + 8].copy_from_slice(&planes[plane][row..row + 8]);
        }
        block
    })
}

/// Writes a macroblock's blocks into planes.
fn write_macroblock(planes: &mut [Vec<u8>; 3], width: usize, height: usize, blocks: &[(usize, usize, usize); 6], contents: &[[u8; 64]; 6]) {
    for (&(plane, bx, by), block) in blocks.iter().zip(contents) {
        let (w, _) = plane_size(width, height, plane);
        for y in 0..8 {
            let row = (by * 8 + y) * w + bx * 8;
            planes[plane][row..row + 8].copy_from_slice(&block[y * 8..y * 8 + 8]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantizing_rounds_into_the_dead_zone_and_drops_what_is_under_the_threshold() {
        let reciprocals: [i32; 64] = std::array::from_fn(|k| (1 << 16) / (4 + k as i32));
        let mut seed = 17u32;
        for case in 0..2000 {
            let coefficients: [i32; 64] = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 20) as i32 - 2048
            });
            let (threshold, intra) = (case % 40, case % 2 == 0);
            let levels = quantize(&coefficients, &reciprocals, threshold, intra);
            for k in 0..64 {
                let c = coefficients[k];
                let expected = if c.abs() < threshold && !(intra && k == 0) {
                    0
                } else {
                    c.signum() * ((c.abs() * reciprocals[k] + (DEAD_ZONE_ROUNDING * 65536.0) as i32) >> 16).min(syntax::MOST_LEVEL)
                };
                assert_eq!(levels[k], expected, "coefficient {k} of {coefficients:?}");
            }
            assert_eq!(nonzero_mask(&levels).count_ones() as usize, levels.iter().filter(|&&l| l != 0).count());
        }
    }
}
