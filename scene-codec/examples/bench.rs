//! bench <I420 file> <width> <height> <frames>: encodes, decodes, and
//! reports size, speed and PSNR against the source.
use std::io::Read;
use std::time::Instant;

mod common;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (width, height): (usize, usize) = (args[2].parse().unwrap(), args[3].parse().unwrap());
    let count: usize = args[4].parse().unwrap();
    let frame_bytes = width * height * 3 / 2;
    let mut file = std::fs::File::open(&args[1]).unwrap();
    let mut frames = Vec::new();
    let mut buffer = vec![0u8; frame_bytes];
    while frames.len() < count && file.read_exact(&mut buffer).is_ok() {
        frames.push(buffer.clone());
    }
    // ALTERNATE: every other frame its negative, so the whole picture changes every frame.
    if std::env::var("ALTERNATE").is_ok() {
        for frame in frames.iter_mut().skip(1).step_by(2) {
            frame.iter_mut().for_each(|v| *v = 255 - *v);
        }
    }
    // BUDGET: the share of macroblocks each frame may code, as a camera that's behind does.
    let budget = std::env::var("BUDGET").ok().map(|share| ((width / 16) * (height / 16)) as f64 * share.parse::<f64>().unwrap());
    fn planes(f: &[u8], width: usize, height: usize) -> [&[u8]; 3] {
        let (y, rest) = f.split_at(width * height);
        let (u, v) = rest.split_at(width * height / 4);
        [y, u, v]
    }
    let mut encoder = scene_codec::Encoder::new(width, height, common::settings_from_environment());
    let mut coded = Vec::new();
    let start = Instant::now();
    let mut summaries = Vec::new();
    let mut times = Vec::new();
    let interval = common::keyframe_interval();
    for (i, f) in frames.iter().enumerate() {
        let mut out = Vec::new();
        let clock = Instant::now();
        summaries.push(encoder.encode(planes(f, width, height), i % interval == 0, budget.map(|most| most as usize), &mut out));
        times.push(clock.elapsed().as_secs_f64() * 1000.0);
        coded.push(out);
    }
    let keyframe_ms: Vec<String> = times.iter().zip(&summaries).filter(|(_, s)| s.keyframe).map(|(t, _)| format!("{t:.1}")).collect();
    let mut inter_ms: Vec<f64> = times.iter().zip(&summaries).filter(|(_, s)| !s.keyframe).map(|(t, _)| *t).collect();
    inter_ms.sort_by(f64::total_cmp);
    if let Some(slowest) = inter_ms.last() {
        println!("keyframes {} ms; inter frames median {:.1} ms, slowest {slowest:.1} ms", keyframe_ms.join(", "), inter_ms[inter_ms.len() / 2]);
    } else {
        println!("keyframes {} ms", keyframe_ms.join(", "));
    }
    let encode_seconds = start.elapsed().as_secs_f64();
    if let Ok(path) = std::env::var("WRITE_STREAM") {
        std::fs::write(path, coded.concat()).unwrap();
    }
    if std::env::var("FRAMES").is_ok() {
        for (i, summary) in summaries.iter().enumerate() {
            println!("frame {i}: {summary:?}");
        }
    }
    if std::env::var("OFFSETS").is_ok() {
        println!("offsets: {:?}", summaries.iter().map(|s| s.offset).collect::<Vec<_>>());
    }
    if std::env::var("NO_DECODE").is_ok() {
        println!("encode {:.1} ms/frame", encode_seconds * 1000.0 / frames.len() as f64);

        return;
    }
    let mut decoder = scene_codec::Decoder::new();
    let mut output = vec![0u8; frame_bytes];
    let start = Instant::now();
    let mut squared = 0f64;
    for (f, data) in frames.iter().zip(&coded) {
        {
            let (y, rest) = output.split_at_mut(width * height);
            let (u, v) = rest.split_at_mut(width * height / 4);
            decoder.decode(&data[4..], [y, u, v]).unwrap();
        }
        squared += f[..width * height].iter().zip(&output[..width * height]).map(|(&a, &b)| ((a as i32 - b as i32).pow(2)) as f64).sum::<f64>();
    }
    let decode_seconds = start.elapsed().as_secs_f64();
    let n = frames.len() as f64;
    let keyframe_bytes: usize = summaries.iter().filter(|s| s.keyframe).map(|s| s.bytes).sum();
    let inter: Vec<_> = summaries.iter().filter(|s| !s.keyframe).collect();
    let inter_bytes: usize = inter.iter().map(|s| s.bytes).sum();
    let skipped: usize = inter.iter().map(|s| s.skipped).sum();
    let total: usize = inter.iter().map(|s| s.skipped + s.inter + s.intra).sum();
    println!(
        "{:.1} kB/frame ({:.0} kB keyframes, {:.1} kB inter frames, {:.0}% skipped); encode {:.1} ms/frame, decode {:.1} ms/frame; luma mse vs source {:.2}",
        (keyframe_bytes + inter_bytes) as f64 / n / 1000.0,
        keyframe_bytes as f64 / summaries.iter().filter(|s| s.keyframe).count() as f64 / 1000.0,
        inter_bytes as f64 / inter.len().max(1) as f64 / 1000.0,
        100.0 * skipped as f64 / total.max(1) as f64,
        encode_seconds * 1000.0 / n,
        decode_seconds * 1000.0 / n,
        squared / n / (width * height) as f64,
    );
}
