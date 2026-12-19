use anyhow::{Context, Result, bail, ensure};

use crate::encoder::{ROWS_PER_CHUNK, block_positions, plane_size, reconstruct};
use crate::predict::{Plane, displacement, predict};
use crate::rans::{self, Models};
use crate::syntax::{self, BitReader, Coder, Mode};
use crate::{INTER_FRAME, KEYFRAME, REPEAT};

/// Decodes frames from the first keyframe on.
pub struct Decoder {
    width: usize,
    height: usize,
    steps: [[i32; 64]; 2],
    reference: [Vec<u8>; 3],
    written: Vec<[i32; 2]>,
    modes: Vec<Mode>,
    models: Option<Models>,
}

struct Decoding<'a> {
    symbols: rans::Decoder<'a>,
    raw: BitReader<'a>,
}

impl Coder for Decoding<'_> {
    const DECODING: bool = true;

    #[inline]
    fn symbol(&mut self, models: &mut Models, context: usize, _: u32) -> u32 {
        self.symbols.decode(models, context)
    }

    #[inline]
    fn raw(&mut self, bits: u32, _: u32) -> u32 {
        self.raw.get(bits)
    }
}

fn take<'a>(data: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    ensure!(data.len() >= n, "frame cut short");
    let (taken, rest) = data.split_at(n);
    *data = rest;
    Ok(taken)
}

fn u16_at(data: &mut &[u8]) -> Result<u16> {
    Ok(u16::from_le_bytes(take(data, 2)?.try_into().expect("two bytes")))
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder {
            width: 0,
            height: 0,
            steps: [[1; 64]; 2],
            reference: Default::default(),
            written: Vec::new(),
            modes: Vec::new(),
            models: None,
        }
    }

    /// The reference picture, which the encoder's must match.
    #[doc(hidden)]
    pub fn reference(&self) -> [&[u8]; 3] {
        self.reference.each_ref().map(|plane| plane.as_slice())
    }

    /// The size of the frames, once a keyframe has been decoded.
    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Decodes a frame (a record less its length) into three planes of the
    /// frame's size (I420). A repeat leaves them as they are, so they should
    /// be the ones the frame before was decoded into.
    pub fn decode(&mut self, frame: &[u8], output: [&mut [u8]; 3]) -> Result<()> {
        let mut data = frame;
        let kind = take(&mut data, 1)?[0];
        match kind {
            REPEAT => {
                ensure!(self.models.is_some() && data.is_empty(), "a repeat with nothing to repeat");
                return Ok(());
            }
            KEYFRAME => {
                let width = u16_at(&mut data)? as usize;
                let height = u16_at(&mut data)? as usize;
                ensure!(width > 0 && height > 0 && width.is_multiple_of(16) && height.is_multiple_of(16), "bad frame size {width}x{height}");
                for steps in &mut self.steps {
                    for step in steps.iter_mut() {
                        *step = u16_at(&mut data)? as i32;
                    }
                }
                if (width, height) != (self.width, self.height) {
                    self.width = width;
                    self.height = height;
                    self.reference = [vec![0; width * height], vec![0; width * height / 4], vec![0; width * height / 4]];
                    self.written = vec![[0; 2]; (width / 16) * (height / 16)];
                    self.modes = vec![Mode::Intra; (width / 16) * (height / 16)];
                }
                self.models = Some(syntax::models());
            }
            INTER_FRAME => ensure!(self.models.is_some(), "no keyframe yet"),
            _ => bail!("unknown frame kind {kind}"),
        }
        let keyframe = kind == KEYFRAME;
        let (width, height) = (self.width, self.height);
        for (plane, out) in output.iter().enumerate() {
            let (w, h) = plane_size(width, height, plane);
            ensure!(out.len() == w * h, "output plane {plane} is the wrong size");
        }
        let offset = [u16_at(&mut data)? as i16 as i32, u16_at(&mut data)? as i16 as i32];
        let chunk_count = (height / 16).div_ceil(ROWS_PER_CHUNK);
        let mut lengths = Vec::with_capacity(chunk_count);
        for _ in 0..chunk_count {
            lengths.push(u32::from_le_bytes(take(&mut data, 4)?.try_into().expect("four bytes")) as usize);
        }
        let mut chunks = Vec::with_capacity(chunk_count);
        for length in lengths {
            chunks.push(take(&mut data, length)?);
        }
        let mut coder = Decoding { symbols: rans::Decoder::new(chunks[0]).context("frame's symbols")?, raw: BitReader::new(data) };
        let models = self.models.as_mut().expect("checked above");
        let outputs = output;
        let mbw = width / 16;
        let mut last_dc = [0i32; 3];
        for my in 0..height / 16 {
            if my > 0 && my % ROWS_PER_CHUNK == 0 {
                ensure!(coder.symbols.finished_cleanly(), "frame's symbols don't add up");
                models.adapt();
                coder.symbols = rans::Decoder::new(chunks[my / ROWS_PER_CHUNK]).context("frame's symbols")?;
            }
            for mx in 0..mbw {
                let index = my * mbw + mx;
                let mode = if keyframe {
                    Mode::Intra
                } else {
                    let left = if mx > 0 { self.modes[index - 1] } else { Mode::Skip };
                    let above = if my > 0 { self.modes[index - mbw] } else { Mode::Skip };
                    syntax::code_mode(&mut coder, models, left, above, Mode::Skip)
                };
                self.modes[index] = mode;
                let shift = [offset[0] - self.written[index][0], offset[1] - self.written[index][1]];
                if mode != Mode::Skip {
                    self.written[index] = offset;
                }
                let intra = mode == Mode::Intra;
                let mut previous_coded = false;
                // Every block is predicted from the reference as it was
                // before the macroblock, as displaced predictions reach into
                // the neighbouring blocks.
                let blocks = block_positions(mx, my);
                let predictions: [[u8; 64]; 6] = std::array::from_fn(|b| {
                    let (plane, bx, by) = blocks[b];
                    let (w, h) = plane_size(width, height, plane);
                    if intra {
                        [128u8; 64]
                    } else {
                        let [dx, dy] = displacement(plane, shift);
                        predict(Plane { samples: &self.reference[plane], width: w, height: h }, bx * 8, by * 8, dx, dy)
                    }
                });
                for ((plane, bx, by), block) in blocks.into_iter().zip(predictions) {
                    let (w, _) = plane_size(width, height, plane);
                    let block = if mode == Mode::Skip {
                        block
                    } else {
                        let chroma = plane > 0;
                        let mut levels = [0i32; 64];
                        previous_coded = syntax::code_block(&mut coder, models, chroma, intra, previous_coded, &mut levels);
                        if intra {
                            last_dc[plane] += levels[0];
                            levels[0] = last_dc[plane];
                        }
                        let reconstructed = reconstruct(&levels, &self.steps[chroma as usize], &block.map(|p| p as i32));
                        for y in 0..8 {
                            let row = (by * 8 + y) * w + bx * 8;
                            self.reference[plane][row..row + 8].copy_from_slice(&reconstructed[y * 8..y * 8 + 8]);
                        }
                        reconstructed
                    };
                    for y in 0..8 {
                        let row = (by * 8 + y) * w + bx * 8;
                        outputs[plane][row..row + 8].copy_from_slice(&block[y * 8..y * 8 + 8]);
                    }
                }
            }
        }
        ensure!(!coder.raw.overran() && coder.symbols.finished_cleanly(), "frame's data doesn't add up");
        models.adapt();
        Ok(())
    }
}
