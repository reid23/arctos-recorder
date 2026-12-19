//! Video coding for fixed cameras watching a mostly still scene.
//!
//! Each side keeps one reference picture, which encoder and decoder update
//! identically. A frame codes each macroblock (16x16 luma, 8x8 of each
//! chroma) as
//! - skipped: the reference, displaced by the frame's sway;
//! - inter: that plus a transform-coded residual;
//! - intra: coded afresh.
//!
//! The encoder's decisions are about the scene rather than the camera's
//! noise: a macroblock is skipped until its difference from the reference,
//! less what the camera's noise explains, shows a lasting or sudden change,
//! so a still scene costs almost nothing and its noise is never coded.
//!
//! The camera sways by fractions of a pixel. Frames carry one displacement
//! for the whole picture, and each macroblock of the reference remembers the
//! displacement it was coded at, so is predicted shifted by the difference:
//! texture written once stays aligned without being resampled again and
//! again. Luma is resampled with a four-tap Catmull-Rom filter; chroma
//! moves by whole samples.
//!
//! Keyframes code every macroblock intra and start the entropy models over,
//! so decoding can start at any of them.
//!
//! A stream is a sequence of records, each a frame's length (u32) and the
//! frame. A frame is: a byte of kind; a repeat (see [`REPEAT_RECORD`]) is
//! nothing more; for a keyframe, the width and height (u16)
//! and the luma then chroma quantizer steps (64 u16 each, raster order);
//! the displacement in eighths of a luma sample (two i16); the lengths
//! (u32) of the entropy-coded symbols of each four rows of macroblocks, those
//! symbols, then raw bits to the end. The models adapt after each four rows.
//! Numbers are little-endian.

mod decoder;
mod encoder;
mod noise;
mod predict;
mod rans;
mod syntax;
mod transform;

pub use decoder::Decoder;
pub use encoder::{Encoder, FrameSummary, Settings};

/// The version of the format, for the camera and base station to agree on.
pub const FORMAT: u32 = 1;

const KEYFRAME: u8 = 0;
const INTER_FRAME: u8 = 1;
const REPEAT: u8 = 2;

/// The record of a frame the same as the one before: for a frame the camera
/// missed, which the stream still has to count.
pub const REPEAT_RECORD: [u8; 5] = [1, 0, 0, 0, REPEAT];

/// The frames of a stream's records, in order; an error ends it where a
/// record is cut short.
pub fn frames(stream: &[u8]) -> impl Iterator<Item = anyhow::Result<&[u8]>> {
    let mut rest = stream;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let frame = rest.get(..4).and_then(|length| {
            let length = u32::from_le_bytes(length.try_into().expect("four bytes")) as usize;
            rest.get(4..4 + length)
        });
        match frame {
            Some(frame) => {
                rest = &rest[4 + frame.len()..];
                Some(Ok(frame))
            }
            None => {
                rest = &[];
                Some(Err(anyhow::anyhow!("a record is cut short")))
            }
        }
    })
}

/// The width and height of a keyframe's frames; `None` for other frames.
pub fn keyframe_size(frame: &[u8]) -> Option<(usize, usize)> {
    match frame {
        [KEYFRAME, w0, w1, h0, h1, ..] => Some((u16::from_le_bytes([*w0, *w1]) as usize, u16::from_le_bytes([*h0, *h1]) as usize)),
        _ => None,
    }
}

/// The quantizer scale with the detail of a JPEG of `quality` (1 to 100), as
/// libjpeg scales its tables.
pub fn quality_scale(quality: u8) -> f32 {
    let quality = quality.clamp(1, 100) as f32;
    if quality < 50.0 { 50.0 / quality } else { (200.0 - 2.0 * quality) / 100.0 }
}

/// JPEG's example quantization tables (ITU T.81 Annex K), which the
/// format's steps are scaled from.
const LUMA_TABLE: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51,
    87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87, 103, 121, 120, 101,
    72, 92, 95, 98, 112, 100, 103, 99,
];
const CHROMA_TABLE: [u16; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99,
];
