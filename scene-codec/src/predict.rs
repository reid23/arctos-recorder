//! Blocks of a reference plane displaced by fractions of a sample, with a
//! four-tap Catmull-Rom filter: sharp enough that a scene swaying by part of
//! a pixel still predicts its texture. Part of the format, so integer.

/// Taps for each sixteenth-of-a-sample phase, summing to 64: six bits, so
/// a row filtered with them fits in 16 bits.
const TAPS: [[i32; 4]; 16] = [
    [0, 64, 0, 0],
    [-2, 64, 2, 0],
    [-3, 61, 6, 0],
    [-4, 59, 10, -1],
    [-4, 56, 14, -2],
    [-5, 51, 20, -2],
    [-5, 47, 25, -3],
    [-4, 41, 30, -3],
    [-4, 36, 36, -4],
    [-3, 30, 41, -4],
    [-3, 25, 47, -5],
    [-2, 20, 51, -5],
    [-2, 14, 56, -4],
    [-1, 10, 59, -4],
    [0, 6, 61, -3],
    [0, 2, 64, -2],
];

/// A plane's displacement, in sixteenths of its samples, for a macroblock
/// displaced by `shift` eighths of a luma sample. Chroma moves by whole
/// samples only: the sway is well under one, and chroma has little detail
/// to lose, so its predictions stay copies.
pub fn displacement(plane: usize, shift: [i32; 2]) -> [i32; 2] {
    if plane == 0 { shift.map(|s| s * 2) } else { shift.map(|s| ((s + 8) >> 4) << 4) }
}

/// A plane of samples, one byte each, rows `width` apart.
#[derive(Clone, Copy)]
pub struct Plane<'a> {
    pub samples: &'a [u8],
    pub width: usize,
    pub height: usize,
}

/// The 8x8 block whose top-left sample is (`x`, `y`), taken from where the
/// plane is displaced by (`dx`, `dy`) sixteenths of a sample. Samples past
/// the plane's edges repeat the edge.
pub fn predict(plane: Plane, x: usize, y: usize, dx: i32, dy: i32) -> [u8; 64] {
    let mut out = [0u8; 64];
    let (left, phase_x) = (x as i32 + (dx >> 4), (dx & 15) as usize);
    let (top, phase_y) = (y as i32 + (dy >> 4), (dy & 15) as usize);
    let (width, height) = (plane.width as i32, plane.height as i32);
    if phase_x == 0 && phase_y == 0 && left >= 0 && top >= 0 && left + 8 <= width && top + 8 <= height {
        for row in 0..8 {
            let start = (top + row) as usize * plane.width + left as usize;
            out[row as usize * 8..row as usize * 8 + 8].copy_from_slice(&plane.samples[start..start + 8]);
        }
        return out;
    }
    // Away from the edges; the right margin leaves room for 16-sample loads.
    if left >= 1 && top >= 1 && left + 15 <= width && top + 10 <= height {
        interior(plane, left as usize, top as usize, phase_x, phase_y, &mut out);
        return out;
    }
    let columns: [usize; 11] = std::array::from_fn(|i| (left - 1 + i as i32).clamp(0, width - 1) as usize);
    let rows: [usize; 11] = std::array::from_fn(|i| (top - 1 + i as i32).clamp(0, height - 1) as usize);
    let (taps_x, taps_y) = (TAPS[phase_x], TAPS[phase_y]);
    let mut horizontal = [[0i32; 8]; 11];
    for (r, &row) in rows.iter().enumerate() {
        let line = &plane.samples[row * plane.width..row * plane.width + plane.width];
        for c in 0..8 {
            horizontal[r][c] = (0..4).map(|t| taps_x[t] * line[columns[c + t]] as i32).sum();
        }
    }
    for r in 0..8 {
        for c in 0..8 {
            let sum: i32 = (0..4).map(|t| taps_y[t] * horizontal[r + t][c]).sum();
            out[r * 8 + c] = ((sum + (1 << 11)) >> 12).clamp(0, 255) as u8;
        }
    }
    out
}

/// The four 8x8 luma blocks of the macroblock whose top-left sample is
/// (`x`, `y`), as [`predict`] gives them, in raster order.
pub fn predict_macroblock_luma(plane: Plane, x: usize, y: usize, dx: i32, dy: i32) -> [[u8; 64]; 4] {
    #[cfg(target_arch = "aarch64")]
    {
        let (left, phase_x) = (x as i32 + (dx >> 4), (dx & 15) as usize);
        let (top, phase_y) = (y as i32 + (dy >> 4), (dy & 15) as usize);
        let (width, height) = (plane.width as i32, plane.height as i32);
        // Two sixteen-sample loads from left - 1 a row, rows top - 1 to top + 17.
        if (phase_x, phase_y) != (0, 0) && left >= 1 && top >= 1 && left + 31 <= width && top + 18 <= height {
            return neon_macroblock(plane, left as usize, top as usize, phase_x, phase_y);
        }
    }
    std::array::from_fn(|b| predict(plane, x + (b % 2) * 8, y + (b / 2) * 8, dx, dy))
}

#[cfg(target_arch = "aarch64")]
fn neon_macroblock(plane: Plane, left: usize, top: usize, phase_x: usize, phase_y: usize) -> [[u8; 64]; 4] {
    use std::arch::aarch64::*;
    let (taps_x, taps_y) = (TAPS[phase_x], TAPS[phase_y]);
    let mut out = [[0u8; 64]; 4];
    // SAFETY: the caller has checked that rows top - 1..top + 18 and columns
    // left - 1..left + 31 are inside the plane, which is all that is read.
    unsafe {
        let mut filtered = [[vdupq_n_s16(0); 2]; 19];
        for (r, row) in filtered.iter_mut().enumerate() {
            let start = plane.samples.as_ptr().add((top + r - 1) * plane.width + left - 1);
            let first = vld1q_u8(start);
            let second = vld1q_u8(start.add(16));
            let wide = [
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(first))),
                vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(first))),
                vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(second))),
            ];
            for half in 0..2 {
                let (low, high) = (wide[half], wide[half + 1]);
                let mut sum = vmulq_n_s16(low, taps_x[0] as i16);
                sum = vmlaq_n_s16(sum, vextq_s16::<1>(low, high), taps_x[1] as i16);
                sum = vmlaq_n_s16(sum, vextq_s16::<2>(low, high), taps_x[2] as i16);
                row[half] = vmlaq_n_s16(sum, vextq_s16::<3>(low, high), taps_x[3] as i16);
            }
        }
        for r in 0..16 {
            for half in 0..2 {
                let mut low = vmull_n_s16(vget_low_s16(filtered[r][half]), taps_y[0] as i16);
                let mut high = vmull_high_n_s16(filtered[r][half], taps_y[0] as i16);
                for t in 1..4 {
                    low = vmlal_n_s16(low, vget_low_s16(filtered[r + t][half]), taps_y[t] as i16);
                    high = vmlal_high_n_s16(high, filtered[r + t][half], taps_y[t] as i16);
                }
                let narrowed = vqmovn_u16(vcombine_u16(vqrshrun_n_s32::<12>(low), vqrshrun_n_s32::<12>(high)));
                vst1_u8(out[(r / 8) * 2 + half].as_mut_ptr().add((r % 8) * 8), narrowed);
            }
        }
    }
    out
}

/// [`predict`] away from the edges.
#[cfg(target_arch = "aarch64")]
fn interior(plane: Plane, left: usize, top: usize, phase_x: usize, phase_y: usize, out: &mut [u8; 64]) {
    use std::arch::aarch64::*;
    let (taps_x, taps_y) = (TAPS[phase_x], TAPS[phase_y]);
    // SAFETY: the caller has checked that rows top - 1..top + 10 and columns
    // left - 1..left + 15 are inside the plane, which is all that is read.
    unsafe {
        let mut filtered = [vdupq_n_s16(0); 11];
        for (r, row) in filtered.iter_mut().enumerate() {
            let start = plane.samples.as_ptr().add((top + r - 1) * plane.width + left - 1);
            // Sixteen samples from left - 1; the taps reach left + 9.
            let samples = vld1q_u8(start);
            let low = vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(samples)));
            let high = vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(samples)));
            let mut sum = vmulq_n_s16(low, taps_x[0] as i16);
            sum = vmlaq_n_s16(sum, vextq_s16::<1>(low, high), taps_x[1] as i16);
            sum = vmlaq_n_s16(sum, vextq_s16::<2>(low, high), taps_x[2] as i16);
            *row = vmlaq_n_s16(sum, vextq_s16::<3>(low, high), taps_x[3] as i16);
        }
        for r in 0..8 {
            let mut low = vmull_n_s16(vget_low_s16(filtered[r]), taps_y[0] as i16);
            let mut high = vmull_high_n_s16(filtered[r], taps_y[0] as i16);
            for t in 1..4 {
                low = vmlal_n_s16(low, vget_low_s16(filtered[r + t]), taps_y[t] as i16);
                high = vmlal_high_n_s16(high, filtered[r + t], taps_y[t] as i16);
            }
            let narrowed = vcombine_u16(vqrshrun_n_s32::<12>(low), vqrshrun_n_s32::<12>(high));
            vst1_u8(out.as_mut_ptr().add(r * 8), vqmovn_u16(narrowed));
        }
    }
}

/// [`predict`] away from the edges, filtering only along displaced axes.
#[cfg(not(target_arch = "aarch64"))]
fn interior(plane: Plane, left: usize, top: usize, phase_x: usize, phase_y: usize, out: &mut [u8; 64]) {
    let (taps_x, taps_y) = (TAPS[phase_x], TAPS[phase_y]);
    let line = |row: usize| &plane.samples[row * plane.width + left - 1..row * plane.width + left + 10];
    if phase_y == 0 {
        for r in 0..8 {
            let samples = line(top + r);
            for c in 0..8 {
                let sum: i32 = (0..4).map(|t| taps_x[t] * samples[c + t] as i32).sum();
                out[r * 8 + c] = ((sum + 32) >> 6).clamp(0, 255) as u8;
            }
        }
        return;
    }
    let mut filtered = [[0i32; 8]; 11];
    for (r, row) in filtered.iter_mut().enumerate() {
        let samples = line(top + r - 1);
        if phase_x == 0 {
            for c in 0..8 {
                row[c] = 64 * samples[c + 1] as i32;
            }
        } else {
            for c in 0..8 {
                row[c] = (0..4).map(|t| taps_x[t] * samples[c + t] as i32).sum();
            }
        }
    }
    for r in 0..8 {
        for c in 0..8 {
            let sum: i32 = (0..4).map(|t| taps_y[t] * filtered[r + t][c]).sum();
            out[r * 8 + c] = ((sum + (1 << 11)) >> 12).clamp(0, 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(width: usize, height: usize) -> Vec<u8> {
        (0..width * height).map(|i| ((i % width) * 4 + (i / width) * 2) as u8).collect()
    }

    #[test]
    fn whole_sample_displacements_copy() {
        let samples = ramp(32, 32);
        let plane = Plane { samples: &samples, width: 32, height: 32 };
        let block = predict(plane, 8, 8, 32, -16);
        assert_eq!(block[0], samples[7 * 32 + 10]);
        assert_eq!(block[63], samples[14 * 32 + 17]);
    }

    #[test]
    fn the_interior_shortcut_matches_the_general_case() {
        let samples: Vec<u8> = (0..64 * 64u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        let plane = Plane { samples: &samples, width: 64, height: 64 };
        for (dx, dy) in [(3, 0), (0, 5), (7, 9), (-13, 22), (16, -16)] {
            let shortcut = predict(plane, 24, 24, dx, dy);
            // The filter written out directly.
            let mut general = [0u8; 64];
            let (left, phase_x) = (24 + (dx >> 4), (dx & 15) as usize);
            let (top, phase_y) = (24 + (dy >> 4), (dy & 15) as usize);
            for r in 0..8 {
                for c in 0..8 {
                    let mut sum = 0;
                    for j in 0..4 {
                        let mut row = 0;
                        for i in 0..4 {
                            row += TAPS[phase_x][i] * samples[(top + r as i32 - 1 + j as i32) as usize * 64 + (left + c as i32 - 1 + i as i32) as usize] as i32;
                        }
                        sum += TAPS[phase_y][j] * row;
                    }
                    general[r * 8 + c] = ((sum + (1 << 11)) >> 12).clamp(0, 255) as u8;
                }
            }
            assert_eq!(shortcut, general, "displacement ({dx}, {dy})");
        }
    }

    #[test]
    fn whole_macroblocks_are_their_blocks() {
        let samples: Vec<u8> = (0..96 * 96u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        let plane = Plane { samples: &samples, width: 96, height: 96 };
        for (x, y) in [(32, 32), (0, 0), (80, 80), (48, 16)] {
            for (dx, dy) in [(3, 0), (0, 5), (7, 9), (-13, 22), (16, -16), (0, 0)] {
                let blocks = predict_macroblock_luma(plane, x, y, dx, dy);
                for (b, block) in blocks.iter().enumerate() {
                    assert_eq!(*block, predict(plane, x + (b % 2) * 8, y + (b / 2) * 8, dx, dy), "({x}, {y}) displaced ({dx}, {dy})");
                }
            }
        }
    }

    #[test]
    fn half_sample_displacement_of_a_ramp_lands_between() {
        let samples = ramp(32, 32);
        let plane = Plane { samples: &samples, width: 32, height: 32 };
        let block = predict(plane, 8, 8, 8, 0);
        // Halfway between 4 * 8 + 16 and 4 * 9 + 16.
        assert_eq!(block[0], 50);
    }
}
