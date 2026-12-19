//! What a frame's symbols are and the contexts that code them, shared by the
//! encoder and decoder through [`Coder`] so the two can't drift apart.

use crate::rans::Models;

/// How a macroblock (16x16 luma and its two 8x8 chroma blocks) is coded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// The reference, displaced by the frame's sway.
    Skip = 0,
    /// The displaced reference plus a coded residual.
    Inter = 1,
    /// Coded afresh, from mid-grey and the last intra block's DC.
    Intra = 2,
}

impl Mode {
    pub fn from_symbol(symbol: u32) -> Mode {
        match symbol {
            0 => Mode::Skip,
            1 => Mode::Inter,
            _ => Mode::Intra,
        }
    }
}

/// Each raster position's place in zigzag order.
pub const UNZIGZAG: [u8; 64] = {
    let mut inverse = [0u8; 64];
    let mut k = 0;
    while k < 64 {
        inverse[ZIGZAG[k]] = k as u8;
        k += 1;
    }
    inverse
};

/// A mask of nonzero levels by raster position, as one by zigzag position.
pub fn zigzag_mask(mut raster: u64) -> u64 {
    let mut zigzag = 0;
    while raster != 0 {
        zigzag |= 1 << UNZIGZAG[raster.trailing_zeros() as usize];
        raster &= raster - 1;
    }
    zigzag
}

/// Zigzag order of the 64 coefficients.
pub const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21,
    28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61,
    54, 47, 55, 62, 63,
];

/// Levels code as a magnitude class (1, 2-3, 4-7, ... up to this many
/// bits), its remaining bits and a sign, raw.
const CLASSES: u32 = 11;
/// The largest level a coefficient can have.
pub const MOST_LEVEL: i32 = (1 << CLASSES) - 1;
/// Token alphabet: end of block, sixteen zeros, then a run of up to 15
/// zeros and a magnitude class.
const TOKENS: usize = 2 + 16 * CLASSES as usize;
const END_OF_BLOCK: u32 = 0;
const SIXTEEN_ZEROS: u32 = 1;

const MODE_CONTEXTS: usize = 9;
const CODED_CONTEXTS: usize = 2 * 2 * 2;
const TOKEN_CONTEXTS: usize = 2 * 2 * 4;

/// Every context's model.
pub fn models() -> Models {
    Models::new(
        std::iter::repeat_n(3, MODE_CONTEXTS)
            .chain(std::iter::repeat_n(2, CODED_CONTEXTS))
            .chain(std::iter::repeat_n(TOKENS, TOKEN_CONTEXTS)),
    )
}

fn mode_context(left: Mode, above: Mode) -> usize {
    left as usize * 3 + above as usize
}

fn coded_context(chroma: bool, intra: bool, previous_coded: bool) -> usize {
    MODE_CONTEXTS + (chroma as usize * 2 + intra as usize) * 2 + previous_coded as usize
}

fn token_context(chroma: bool, intra: bool, position: usize) -> usize {
    let band = match position {
        0 => 0,
        1..=5 => 1,
        6..=20 => 2,
        _ => 3,
    };
    MODE_CONTEXTS + CODED_CONTEXTS + (chroma as usize * 2 + intra as usize) * 4 + band
}

/// Codes symbols one way or the other: the encoder takes the given value
/// and returns it, the decoder ignores it and returns what it reads.
pub trait Coder {
    /// Whether symbols are read, so blocks must be filled in from them.
    const DECODING: bool;
    fn symbol(&mut self, models: &mut Models, context: usize, value: u32) -> u32;
    fn raw(&mut self, bits: u32, value: u32) -> u32;
}

pub fn code_mode(coder: &mut impl Coder, models: &mut Models, left: Mode, above: Mode, mode: Mode) -> Mode {
    Mode::from_symbol(coder.symbol(models, mode_context(left, above), mode as u32))
}

/// Codes a block's quantized levels in raster order; returns whether any
/// is nonzero. Decoding fills in the nonzero levels of an all-zero block.
pub fn code_block<C: Coder>(
    coder: &mut C,
    models: &mut Models,
    chroma: bool,
    intra: bool,
    previous_coded: bool,
    levels: &mut [i32; 64],
) -> bool {
    let nonzero = levels.iter().any(|&level| level != 0);
    let coded = coder.symbol(models, coded_context(chroma, intra, previous_coded), nonzero as u32) == 1;
    if !coded {
        if C::DECODING {
            *levels = [0; 64];
        }
        return false;
    }
    let last = (0..64).rev().find(|&k| levels[ZIGZAG[k]] != 0).unwrap_or(0);
    let mut position = 0;
    while position < 64 {
        let context = token_context(chroma, intra, position);
        // The encoder's view of what comes next.
        let mut run = 0;
        while position + run <= last && levels[ZIGZAG[position + run]] == 0 {
            run += 1;
        }
        let value = if position > last {
            END_OF_BLOCK
        } else if run >= 16 {
            SIXTEEN_ZEROS
        } else {
            let magnitude = levels[ZIGZAG[position + run]].unsigned_abs();
            2 + run as u32 * CLASSES + (32 - magnitude.leading_zeros()) - 1
        };
        let token = coder.symbol(models, context, value);
        match token {
            END_OF_BLOCK => break,
            SIXTEEN_ZEROS => position += 16,
            _ => {
                let run = ((token - 2) / CLASSES) as usize;
                let class = (token - 2) % CLASSES + 1;
                position += run;
                if position >= 64 {
                    break;
                }
                let level = levels[ZIGZAG[position]];
                let rest = coder.raw(class - 1, level.unsigned_abs() & ((1 << (class - 1)) - 1));
                let negative = coder.raw(1, (level < 0) as u32) == 1;
                if C::DECODING {
                    let magnitude = ((1 << (class - 1)) | rest) as i32;
                    levels[ZIGZAG[position]] = if negative { -magnitude } else { magnitude };
                }
                position += 1;
            }
        }
    }
    true
}

/// The encoder's [`code_block`], from levels in raster order and a mask of
/// which are nonzero, by zigzag position: the same symbols, without
/// searching for them.
pub fn encode_block(
    coder: &mut impl Coder,
    models: &mut Models,
    chroma: bool,
    intra: bool,
    previous_coded: bool,
    levels: &[i32; 64],
    nonzero: u64,
) -> bool {
    coder.symbol(models, coded_context(chroma, intra, previous_coded), (nonzero != 0) as u32);
    if nonzero == 0 {
        return false;
    }
    let mut position = 0;
    let mut remaining = nonzero;
    while remaining != 0 {
        let next = remaining.trailing_zeros() as usize;
        let mut run = next - position;
        while run >= 16 {
            coder.symbol(models, token_context(chroma, intra, position), SIXTEEN_ZEROS);
            position += 16;
            run -= 16;
        }
        let level = levels[ZIGZAG[next]];
        let magnitude = level.unsigned_abs();
        let class = 32 - magnitude.leading_zeros();
        coder.symbol(models, token_context(chroma, intra, position), 2 + run as u32 * CLASSES + class - 1);
        // The magnitude's bits below its top one, then the sign.
        coder.raw(class, (magnitude & ((1 << (class - 1)) - 1)) | (((level < 0) as u32) << (class - 1)));
        position = next + 1;
        remaining &= remaining - 1;
    }
    if position < 64 {
        coder.symbol(models, token_context(chroma, intra, position), END_OF_BLOCK);
    }
    true
}

/// Bits written least significant first.
#[derive(Default)]
pub struct BitWriter {
    pub bytes: Vec<u8>,
    pending: u64,
    count: u32,
}

impl BitWriter {
    /// Writes the low `bits` (at most 32) of `value`.
    #[inline]
    pub fn put(&mut self, bits: u32, value: u32) {
        self.pending |= (value as u64) << self.count;
        self.count += bits;
        if self.count >= 32 {
            self.bytes.extend_from_slice(&(self.pending as u32).to_le_bytes());
            self.pending >>= 32;
            self.count -= 32;
        }
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let bytes = self.count.div_ceil(8) as usize;
        self.bytes.extend_from_slice(&self.pending.to_le_bytes()[..bytes]);
        self.pending = 0;
        self.count = 0;
        std::mem::take(&mut self.bytes)
    }
}

pub struct BitReader<'a> {
    bytes: &'a [u8],
    at: usize,
    pending: u64,
    count: u32,
}

impl<'a> BitReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        BitReader { bytes, at: 0, pending: 0, count: 0 }
    }

    /// Reads bits; past the end they are zero, which the decoder catches
    /// with [`Self::overran`].
    #[inline]
    pub fn get(&mut self, bits: u32) -> u32 {
        while self.count < bits {
            self.pending |= (*self.bytes.get(self.at).unwrap_or(&0) as u64) << self.count;
            self.at += 1;
            self.count += 8;
        }
        let value = (self.pending & ((1u64 << bits) - 1)) as u32;
        self.pending >>= bits;
        self.count -= bits;
        value
    }

    pub fn overran(&self) -> bool {
        self.at > self.bytes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records what is coded, as the encoder would send it.
    #[derive(Default, PartialEq, Debug)]
    struct Recording {
        symbols: Vec<(usize, u32)>,
        bits: BitWriter,
    }

    impl PartialEq for BitWriter {
        fn eq(&self, other: &Self) -> bool {
            (&self.bytes, self.pending, self.count) == (&other.bytes, other.pending, other.count)
        }
    }

    impl std::fmt::Debug for BitWriter {
        fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "{:?} + {} bits", self.bytes, self.count)
        }
    }

    impl Coder for Recording {
        const DECODING: bool = false;
        fn symbol(&mut self, _: &mut Models, context: usize, value: u32) -> u32 {
            self.symbols.push((context, value));
            value
        }
        fn raw(&mut self, bits: u32, value: u32) -> u32 {
            self.bits.put(bits, value);
            value
        }
    }

    #[test]
    fn the_encoders_shortcut_codes_what_the_shared_syntax_does() {
        let mut models = models();
        let mut seed = 5u32;
        for case in 0..2000 {
            let mut levels = [0i32; 64];
            let density = case % 7;
            for level in levels.iter_mut() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                if (seed >> 28) as usize <= density {
                    *level = ((seed >> 8) % 4095) as i32 - 2047;
                }
            }
            if case % 5 == 0 {
                levels[63] = 3;
            }
            let raster = (0..64).fold(0u64, |mask, k| mask | (((levels[k] != 0) as u64) << k));
            let (chroma, intra, previous) = (case % 2 == 0, case % 3 == 0, case % 5 == 1);
            let mut shared = Recording::default();
            code_block(&mut shared, &mut models, chroma, intra, previous, &mut levels.clone());
            let mut shortcut = Recording::default();
            encode_block(&mut shortcut, &mut models, chroma, intra, previous, &levels, zigzag_mask(raster));
            assert_eq!(shared, shortcut, "levels {levels:?}");
        }
    }
}
