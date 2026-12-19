//! evaluate <raw I420 2304x1296 clip of a still scene> <game MJPEG> <frames>
//!
//! A scene with a known truth and real sensor noise: the truth is the raw
//! clip's temporal mean with a 2x-downscaled region of game footage moving
//! in it, and each camera frame adds a raw frame's own noise (raw less mean).
//! Codes it with the codec and with JPEG quality 80, and compares both with
//! the truth where it is still and where it changes.
use std::io::Read;
use std::time::Instant;

mod common;
use common::settings_from_environment;

const W: usize = 2304;
const H: usize = 1296;
const FRAME: usize = W * H * 3 / 2;

fn planes(f: &[u8]) -> [&[u8]; 3] {
    let (y, rest) = f.split_at(W * H);
    let (u, v) = rest.split_at(W * H / 4);
    [y, u, v]
}

fn decode_jpeg(jpeg: &[u8]) -> Vec<u8> {
    let mut decompressor = turbojpeg::Decompressor::new().unwrap();
    let mut pixels = vec![0u8; FRAME];
    decompressor
        .decompress_to_yuv(jpeg, turbojpeg::YuvImage { pixels: &mut pixels[..], width: W, align: 1, height: H, subsamp: turbojpeg::Subsamp::Sub2x2 })
        .unwrap();
    pixels
}

fn encode_jpeg(compressor: &mut turbojpeg::Compressor, frame: &[u8]) -> Vec<u8> {
    compressor.set_quality(80).unwrap();
    compressor.set_subsamp(turbojpeg::Subsamp::Sub2x2).unwrap();
    compressor.compress_yuv_to_vec(turbojpeg::YuvImage { pixels: frame, width: W, align: 1, height: H, subsamp: turbojpeg::Subsamp::Sub2x2 }).unwrap()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let count: usize = args[3].parse().unwrap();
    let mut file = std::fs::File::open(&args[1]).unwrap();
    let mut raw = Vec::new();
    let mut buffer = vec![0u8; FRAME];
    while raw.len() < 300 && file.read_exact(&mut buffer).is_ok() {
        raw.push(buffer.clone());
    }
    let mut mean = vec![0u8; FRAME];
    for (i, m) in mean.iter_mut().enumerate() {
        let sum: u32 = raw.iter().map(|f| f[i] as u32).sum();
        *m = ((sum + raw.len() as u32 / 2) / raw.len() as u32) as u8;
    }
    // Distinct game frames, from the 200th on.
    let data = std::fs::read(&args[2]).unwrap();
    let mut game = Vec::new();
    let (mut start, mut seen, mut previous): (usize, usize, &[u8]) = (0, 0, &[]);
    while game.len() < count {
        let end = (start + 2..data.len() - 1).find(|&i| data[i] == 0xFF && data[i + 1] == 0xD9).unwrap() + 2;
        let jpeg = &data[start..end];
        if jpeg != previous {
            if seen >= 200 {
                game.push(decode_jpeg(jpeg));
            }
            seen += 1;
        }
        previous = jpeg;
        start = end;
    }
    // Game x 1024..2304, y 336..1296, halved to 640x480, placed at (1600, 700).
    let truths: Vec<Vec<u8>> = game
        .iter()
        .map(|g| {
            let mut t = mean.clone();
            for plane in 0..3 {
                let (offset, w, d) = match plane { 0 => (0, W, 1), 1 => (W * H, W / 2, 2), _ => (W * H * 5 / 4, W / 2, 2) };
                for y in 0..480 / d {
                    for x in 0..640 / d {
                        let (sx, sy) = (1024 / d + 2 * x, 336 / d + 2 * y);
                        let at = |xx: usize, yy: usize| g[offset + yy * w + xx] as u32;
                        let v = (at(sx, sy) + at(sx + 1, sy) + at(sx, sy + 1) + at(sx + 1, sy + 1) + 2) / 4;
                        t[offset + (700 / d + y) * w + 1600 / d + x] = v as u8;
                    }
                }
            }
            t
        })
        .collect();
    let cameras: Vec<Vec<u8>> = (0..count)
        .map(|t| truths[t].iter().zip(&raw[t]).zip(&mean).map(|((&v, &r), &m)| (v as i32 + r as i32 - m as i32).clamp(0, 255) as u8).collect())
        .collect();

    if let Ok(path) = std::env::var("WRITE_CAMERAS") {
        std::fs::write(path, cameras.concat()).unwrap();
    }
    let settings = settings_from_environment();
    let mut encoder = scene_codec::Encoder::new(W, H, settings);
    let mut decoder = scene_codec::Decoder::new();
    let mut compressor = turbojpeg::Compressor::new().unwrap();
    let mut decoded = vec![0u8; FRAME];
    let (mut bytes, mut jpeg_bytes, mut seconds, mut n) = (0usize, 0usize, 0f64, 0f64);
    let mut sums = [0f64; 6];
    for t in 0..count {
        let mut coded = Vec::new();
        let clock = Instant::now();
        encoder.encode(planes(&cameras[t]), t % common::keyframe_interval() == 0, None, &mut coded);
        seconds += clock.elapsed().as_secs_f64();
        {
            let (y, rest) = decoded.split_at_mut(W * H);
            let (u, v) = rest.split_at_mut(W * H / 4);
            decoder.decode(&coded[4..], [y, u, v]).unwrap();
        }
        if t == 0 {
            continue;
        }
        bytes += coded.len();
        let jpeg = encode_jpeg(&mut compressor, &cameras[t]);
        jpeg_bytes += jpeg.len();
        let jpeg_decoded = decode_jpeg(&jpeg);
        // Luma error against the truth where it changed since the last frame and where it didn't.
        let mut split = [[0f64; 2]; 2];
        let mut split_jpeg = [[0f64; 2]; 2];
        for by in 0..H / 8 {
            for bx in 0..W / 8 {
                let mut change = 0f64;
                for y in 0..8 {
                    for x in 0..8 {
                        let i = (by * 8 + y) * W + bx * 8 + x;
                        change += (truths[t][i] as f64 - truths[t - 1][i] as f64).powi(2);
                    }
                }
                let moving = (change / 64.0 > 2.0) as usize;
                for y in 0..8 {
                    for x in 0..8 {
                        let i = (by * 8 + y) * W + bx * 8 + x;
                        split[moving][0] += (decoded[i] as f64 - truths[t][i] as f64).powi(2);
                        split_jpeg[moving][0] += (jpeg_decoded[i] as f64 - truths[t][i] as f64).powi(2);
                        split[moving][1] += 1.0;
                        split_jpeg[moving][1] += 1.0;
                    }
                }
            }
        }
        let chroma = |f: &[u8]| f[W * H..].iter().zip(&truths[t][W * H..]).map(|(&a, &b)| (a as f64 - b as f64).powi(2)).sum::<f64>() / (W * H / 2) as f64;
        for (k, v) in [split[0][0] / split[0][1], split[1][0] / split[1][1].max(1.0), split_jpeg[0][0] / split_jpeg[0][1], split_jpeg[1][0] / split_jpeg[1][1].max(1.0), chroma(&decoded), chroma(&jpeg_decoded)].into_iter().enumerate() {
            sums[k] += v;
        }
        n += 1.0;
        if t == count - 1
            && let Ok(directory) = std::env::var("SAVE")
        {
            for (name, frame) in [("truth", &truths[t]), ("camera", &cameras[t]), ("codec", &decoded), ("jpeg", &jpeg_decoded)] {
                std::fs::write(format!("{directory}/{name}.yuv"), frame).unwrap();
            }
        }
    }
    println!("{settings:?}");
    println!(
        "{:.1} kB/frame vs JPEG q80 {:.0} kB ({:.1}x), encode {:.1} ms/frame; error vs truth, still: {:.2} (JPEG {:.2}), changing: {:.2} (JPEG {:.2}), chroma {:.2} (JPEG {:.2})",
        bytes as f64 / n / 1000.0, jpeg_bytes as f64 / n / 1000.0, jpeg_bytes as f64 / bytes as f64, seconds * 1000.0 / (n + 1.0),
        sums[0] / n, sums[2] / n, sums[1] / n, sums[3] / n, sums[4] / n, sums[5] / n
    );
}

