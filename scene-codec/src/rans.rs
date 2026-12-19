//! Range asymmetric numeral systems (rANS) over symbol alphabets, with each
//! context's frequencies counted over the frames before: the coder adapts
//! once a frame, so coding a symbol is a table lookup and some arithmetic.
//!
//! Two interleaved 64-bit states with 32-bit output, after Fabian Giesen's
//! rans64. The encoder works backwards, so a frame's symbols are gathered
//! and then encoded from the last.

use anyhow::{Result, ensure};

/// Frequencies of each context sum to this.
const SCALE_BITS: u32 = 14;
const SCALE: u32 = 1 << SCALE_BITS;
/// The lower bound of a normalized state.
const LOWER: u64 = 1 << 31;

/// The symbols' counts in each context, and the frequencies coding uses,
/// made from earlier frames' counts. Each context's symbols take a stretch
/// of the arrays.
pub struct Models {
    /// Each context's first symbol's index in the arrays, then the arrays' length.
    offsets: Vec<usize>,
    counts: Vec<u32>,
    frequencies: Vec<u32>,
    /// Running sums of each context's frequencies.
    starts: Vec<u32>,
    encodings: Vec<Encoding>,
    /// By context and each [`BUCKET_BITS`]-bit stretch of slots, the
    /// symbol holding the stretch's first slot, for decoding.
    buckets: Vec<[u8; 1 << BUCKET_BITS]>,
    /// Each context's total count when its frequencies were last made.
    adapted_totals: Vec<u64>,
}

const BUCKET_BITS: u32 = 8;
/// Contexts halve their counts once they pass this many.
const HALVING_TOTAL: u64 = 1 << 13;

/// What the encoder needs of a symbol: its frequency and start, and a
/// reciprocal to divide by the frequency with.
#[derive(Clone, Copy, Default)]
struct Encoding {
    frequency: u32,
    complement: u32,
    reciprocal: u64,
    shift: u32,
    bias: u64,
}

impl Encoding {
    fn new(start: u32, frequency: u32) -> Self {
        if frequency < 2 {
            return Encoding {
                frequency,
                complement: SCALE - frequency,
                reciprocal: u64::MAX,
                shift: 0,
                bias: (start + SCALE - 1) as u64,
            };
        }
        let mut shift = 0;
        while frequency > 1 << shift {
            shift += 1;
        }
        let high = (1u64 << (shift + 31)) / frequency as u64;
        let remainder = (1u64 << (shift + 31)) % frequency as u64;
        let low = (remainder << 32).div_ceil(frequency as u64);
        Encoding {
            frequency,
            complement: SCALE - frequency,
            reciprocal: low + (high << 32),
            shift: shift - 1,
            bias: start as u64,
        }
    }
}

impl Models {
    /// Contexts of the given numbers of symbols, starting out with every
    /// symbol about equally likely.
    pub fn new(alphabets: impl IntoIterator<Item = usize>) -> Self {
        let mut offsets = vec![0];
        for symbols in alphabets {
            offsets.push(offsets.last().expect("starts with 0") + symbols);
        }
        let total = *offsets.last().expect("starts with 0");
        let mut models = Models {
            offsets,
            counts: vec![1; total],
            frequencies: vec![0; total],
            starts: vec![0; total],
            encodings: vec![Encoding::default(); total],
            buckets: Vec::new(),
            adapted_totals: Vec::new(),
        };
        models.buckets = vec![[0; 1 << BUCKET_BITS]; models.offsets.len() - 1];
        models.adapted_totals = vec![u64::MAX; models.offsets.len() - 1];
        models.adapt();
        models
    }

    /// Takes the counts so far as the frequencies to code with. Contexts
    /// that have counted many symbols halve their counts, so what came
    /// lately counts for more. Every symbol keeps a frequency of at least
    /// 1, as any may come up.
    pub fn adapt(&mut self) {
        for model in 0..self.offsets.len() - 1 {
            let range = self.offsets[model]..self.offsets[model + 1];
            let counts = &mut self.counts[range.clone()];
            let frequencies = &mut self.frequencies[range.clone()];
            let total: u64 = counts.iter().map(|&count| count as u64).sum();
            // Nothing counted since: the frequencies stand.
            if total == self.adapted_totals[model] {
                continue;
            }
            let spare = (SCALE - counts.len() as u32) as u64;
            for (frequency, &count) in frequencies.iter_mut().zip(counts.iter()) {
                *frequency = 1 + (count as u64 * spare / total) as u32;
            }
            // Rounding down leaves some of the scale over; the likeliest symbol takes it.
            let assigned: u32 = frequencies.iter().sum();
            let likeliest = (0..frequencies.len())
                .max_by_key(|&i| (frequencies[i], std::cmp::Reverse(i)))
                .expect("symbols");
            frequencies[likeliest] += SCALE - assigned;
            let mut start = 0;
            for (i, &frequency) in frequencies.iter().enumerate() {
                self.starts[range.start + i] = start;
                self.encodings[range.start + i] = Encoding::new(start, frequency);
                start += frequency;
            }
            let mut symbol = 0;
            for (bucket, first) in self.buckets[model].iter_mut().enumerate() {
                let slot = (bucket as u32) << (SCALE_BITS - BUCKET_BITS);
                while slot >= self.starts[range.start + symbol] + frequencies[symbol] {
                    symbol += 1;
                }
                *first = symbol as u8;
            }
            if total > HALVING_TOTAL {
                for count in counts.iter_mut() {
                    *count = count.div_ceil(2);
                }
            }
            self.adapted_totals[model] = counts.iter().map(|&count| count as u64).sum();
        }
    }

    /// Where the context `model`'s symbols start in the arrays.
    #[inline]
    pub fn offset(&self, model: usize) -> usize {
        self.offsets[model]
    }

    /// The symbol of the context `model`, at `offset`, whose range holds `slot`.
    #[inline]
    fn find(&self, model: usize, offset: usize, slot: u32) -> u32 {
        let mut symbol =
            self.buckets[model][(slot >> (SCALE_BITS - BUCKET_BITS)) as usize] as usize;
        while slot >= self.starts[offset + symbol] + self.frequencies[offset + symbol] {
            symbol += 1;
        }
        symbol as u32
    }
}

/// Symbols gathered for encoding, each as its context's offset plus the symbol.
#[derive(Default)]
pub struct Encoder {
    symbols: Vec<u16>,
}

impl Encoder {
    #[inline]
    pub fn push(&mut self, at: usize) {
        self.symbols.push(at as u16);
    }

    /// Encodes the gathered symbols with `models` into `out`, counting them
    /// in `models`, and clears them.
    pub fn finish(&mut self, models: &mut Models, out: &mut Vec<u8>) {
        let mut words: Vec<u32> = Vec::with_capacity(self.symbols.len() / 2 + 4);
        let mut states = [LOWER, LOWER];
        for (i, &at) in self.symbols.iter().enumerate().rev() {
            models.counts[at as usize] += 1;
            let encoding = models.encodings[at as usize];
            let state = &mut states[i & 1];
            let limit = ((LOWER >> SCALE_BITS) << 32) * encoding.frequency as u64;
            if *state >= limit {
                words.push(*state as u32);
                *state >>= 32;
            }
            let quotient =
                ((*state as u128 * encoding.reciprocal as u128) >> 64) as u64 >> encoding.shift;
            *state += encoding.bias + quotient * encoding.complement as u64;
        }
        for state in states.iter().rev() {
            words.push((*state >> 32) as u32);
            words.push(*state as u32);
        }
        out.reserve(words.len() * 4);
        for word in words.iter().rev() {
            out.extend_from_slice(&word.to_le_bytes());
        }
        self.symbols.clear();
    }
}

pub struct Decoder<'a> {
    words: &'a [u8],
    at: usize,
    states: [u64; 2],
    next: usize,
}

impl<'a> Decoder<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self> {
        ensure!(
            data.len() >= 16 && data.len().is_multiple_of(4),
            "coded symbols too short"
        );
        let mut decoder = Decoder {
            words: data,
            at: 0,
            states: [0, 0],
            next: 0,
        };
        for i in 0..2 {
            let low = decoder.word() as u64;
            let high = decoder.word() as u64;
            decoder.states[i] = low | (high << 32);
        }
        Ok(decoder)
    }

    #[inline]
    fn word(&mut self) -> u32 {
        let word = self.words.get(self.at..self.at + 4).map_or(0, |bytes| {
            u32::from_le_bytes(bytes.try_into().expect("four bytes"))
        });
        self.at += 4;
        word
    }

    /// Decodes a symbol of the context `model`, and counts it.
    #[inline]
    pub fn decode(&mut self, models: &mut Models, model: usize) -> u32 {
        let offset = models.offsets[model];
        let state = self.states[self.next];
        let slot = (state & (SCALE as u64 - 1)) as u32;
        let symbol = models.find(model, offset, slot);
        let at = offset + symbol as usize;
        models.counts[at] += 1;
        let (start, frequency) = (models.starts[at], models.frequencies[at]);
        let mut state = frequency as u64 * (state >> SCALE_BITS) + slot as u64 - start as u64;
        if state < LOWER {
            state = (state << 32) | self.word() as u64;
        }
        self.states[self.next] = state;
        self.next ^= 1;
        symbol
    }

    /// Whether the data was exactly used up, ending as the encoder started.
    pub fn finished_cleanly(&self) -> bool {
        self.at == self.words.len() && self.states == [LOWER, LOWER]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_what_it_encodes_as_the_models_adapt() {
        let mut encoder_models = Models::new([3, 40]);
        let mut decoder_models = Models::new([3, 40]);
        for frame in 0..4u32 {
            let symbols: Vec<(u32, u32)> = (0..20_000u32)
                .map(|i| {
                    let mixed = (i ^ frame).wrapping_mul(2_654_435_761) >> 9;
                    let model = mixed % 2;
                    let symbol = if model == 0 {
                        (mixed % 7 == 0) as u32 * 2
                    } else {
                        (mixed >> 3) % (5 + frame * 10)
                    };
                    (model, symbol)
                })
                .collect();
            let mut encoder = Encoder::default();
            let offset = |model: u32| [0, 3][model as usize];
            for &(model, symbol) in &symbols {
                encoder.push(offset(model) + symbol as usize);
            }
            let mut data = Vec::new();
            encoder.finish(&mut encoder_models, &mut data);
            let mut decoder = Decoder::new(&data).unwrap();
            for &(model, symbol) in &symbols {
                assert_eq!(decoder.decode(&mut decoder_models, model as usize), symbol);
            }
            assert!(decoder.finished_cleanly());
            encoder_models.adapt();
            decoder_models.adapt();
        }
    }
}
