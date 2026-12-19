//! decode <stream>: writes a scene-codec stream's frames to stdout as raw
//! I420 (full-range 4:2:0), for ffmpeg's `-f rawvideo -pix_fmt yuv420p`.
use std::io::Write;

use anyhow::Context;

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).context("usage: decode <stream>")?;
    let stream = std::fs::read(&path)?;
    let mut decoder = scene_codec::Decoder::new();
    let mut frame = Vec::new();
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for record in scene_codec::frames(&stream) {
        let record = record?;
        if let Some((width, height)) = scene_codec::keyframe_size(record) {
            frame.resize(width * height * 3 / 2, 0);
        }
        let luma = frame.len() * 2 / 3;
        let (y, rest) = frame.split_at_mut(luma);
        let (u, v) = rest.split_at_mut(luma / 4);
        decoder.decode(record, [y, u, v])?;
        out.write_all(&frame)?;
    }
    Ok(())
}
