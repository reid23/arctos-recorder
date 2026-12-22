//! Decodes a camera's stream for its live view: every frame, both cameras'
//! in parallel, while it streams live or is being calibrated, and otherwise
//! only its keyframes, about one a second, for its previews. Decoding can
//! only start at a keyframe, so a live view starts with the next.
//!
//! The previews of each camera, JPEGs of the latest frames decoded, are
//! made on a thread of their own, as often as [`PREVIEW_INTERVAL`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use protocol::{Side, rig};
use recorder::StereoFrame;
use stitching::live::StereoYuv;
use tokio::sync::broadcast;
use turbojpeg::{Compressor, Subsamp, YuvImage};

use crate::hub::{CameraLink, Hub};

/// Frames waiting to be decoded: half a second. A frame that doesn't fit is
/// dropped, and decoding starts again at the next keyframe.
const BACKLOG: usize = (rig::FPS / 2) as usize;
/// The least time between previews.
const PREVIEW_INTERVAL: Duration = Duration::from_millis(100);
const PREVIEW_QUALITY: i32 = 85;

/// Hands frames to a camera's decoder.
pub struct Decoding {
    frames: crossbeam_channel::Sender<StereoFrame>,
    /// Set when a frame was dropped, so frames until the next keyframe
    /// can't be decoded.
    dropped: Arc<AtomicBool>,
}

/// What a camera's decoder takes its frames from.
pub struct Frames {
    frames: crossbeam_channel::Receiver<StereoFrame>,
    dropped: Arc<AtomicBool>,
}

impl Decoding {
    pub fn new() -> (Decoding, Frames) {
        let (frames, frames_rx) = crossbeam_channel::bounded(BACKLOG);
        let dropped = Arc::new(AtomicBool::new(false));
        (Decoding { frames, dropped: dropped.clone() }, Frames { frames: frames_rx, dropped })
    }

    /// Passes `frames` on to be decoded, unless the decoder is behind.
    pub fn offer(&self, frames: &StereoFrame) {
        if self.frames.try_send(frames.clone()).is_err() {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }
}

/// Starts decoding `camera`'s `frames` into [`CameraLink::live`], and
/// making its previews from them.
pub fn spawn(hub: Arc<Hub>, camera: String, link: Arc<CameraLink>, frames: Frames) {
    let decoder_link = link.clone();
    std::thread::Builder::new()
        .name(format!("decode-{camera}"))
        .spawn(move || decode(&hub, &camera, &decoder_link, frames.frames, &frames.dropped))
        .expect("spawn decoding thread");
    std::thread::Builder::new()
        .name("previews".into())
        .spawn(move || {
            if let Err(e) = make_previews(&link) {
                tracing::error!("making previews stopped: {e:#}");
            }
        })
        .expect("spawn preview thread");
}

fn decode(
    hub: &Hub,
    camera: &str,
    link: &CameraLink,
    frames: crossbeam_channel::Receiver<StereoFrame>,
    dropped: &AtomicBool,
) {
    let mut decoders = [scene_codec::Decoder::new(), scene_codec::Decoder::new()];
    // Whether the decoders are up to the frame before, so the next can be
    // decoded.
    let mut current = false;
    // Frames decoded into, which go to the live view; one is reused once
    // nothing else holds it.
    let mut pool: Vec<Arc<StereoYuv>> = Vec::new();
    for stereo in frames {
        if dropped.swap(false, Ordering::Relaxed) || stereo.after_gap {
            current = false;
        }
        let every_frame = hub.settings.borrow().streams_live(camera) || hub.calibrating.borrow().contains(camera);
        if !(stereo.keyframe || (every_frame && current)) {
            current = false;
            continue;
        }
        let free = pool.iter().position(|frame| Arc::strong_count(frame) == 1);
        let index = free.unwrap_or_else(|| {
            pool.push(Arc::new(StereoYuv::new(rig::RECORD_SIZE)));
            pool.len() - 1
        });
        let frame = Arc::get_mut(&mut pool[index]).expect("nothing else holds it");
        let [left, right] = frame.planes_mut();
        let [left_decoder, right_decoder] = &mut decoders;
        let [left_record, right_record] = &stereo.records;
        let decoded = std::thread::scope(|scope| {
            let right = scope.spawn(|| decode_side(right_decoder, right_record, right));
            let left = decode_side(left_decoder, left_record, left);
            left.and(right.join().unwrap_or_else(|_| Err(anyhow::anyhow!("decoding panicked"))))
        });
        if let Err(e) = decoded {
            tracing::warn!("decoding {camera}'s frame: {e:#}");
            current = false;
            continue;
        }
        current = true;
        // Nobody may be watching.
        let _ = link.live.send(pool[index].clone());
    }
}

/// Decodes one camera's frame (a stream record) into `planes`.
fn decode_side(decoder: &mut scene_codec::Decoder, record: &[u8], planes: [&mut [u8]; 3]) -> Result<()> {
    let frame = scene_codec::frames(record).next().context("an empty record")??;
    decoder.decode(frame, planes)?;
    anyhow::ensure!(
        decoder.size() == (rig::RECORD_SIZE.0 as usize, rig::RECORD_SIZE.1 as usize),
        "frames are {:?}, not the rig's size",
        decoder.size()
    );
    Ok(())
}

/// Keeps [`CameraLink::previews`] up to date with the newest frames
/// decoded.
fn make_previews(link: &CameraLink) -> Result<()> {
    let mut frames = link.live.subscribe();
    let mut compressor = Compressor::new()?;
    compressor.set_quality(PREVIEW_QUALITY)?;
    compressor.set_subsamp(Subsamp::Sub2x2)?;
    let mut last: Option<Instant> = None;
    loop {
        let frame = match frames.blocking_recv() {
            Ok(frame) => frame,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        };
        if last.is_some_and(|last| last.elapsed() < PREVIEW_INTERVAL) || !frames.is_empty() {
            continue;
        }
        last = Some(Instant::now());
        let (width, height) = (rig::RECORD_SIZE.0 as usize, rig::RECORD_SIZE.1 as usize);
        for (side, planes) in Side::BOTH.into_iter().zip(frame.planes()) {
            let mut pixels = Vec::with_capacity(width * height * 3 / 2);
            for plane in [planes.y, planes.u, planes.v] {
                pixels.extend_from_slice(plane);
            }
            let jpeg = compressor.compress_yuv_to_vec(YuvImage {
                pixels: pixels.as_slice(),
                width,
                align: 1,
                height,
                subsamp: Subsamp::Sub2x2,
            })?;
            link.previews[side.index()].send_replace(Some(Bytes::from(jpeg)));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use arctos::Arctos;
    use protocol::Timestamp;
    use stitching::geometry::{Calibration, Orientation};

    use super::*;
    use crate::account::Account;
    use crate::hub::Paths;
    use crate::settings::Settings;

    /// Frames `count` pairs of a scene whose left side brightens and right
    /// side darkens, a keyframe first.
    fn stream(count: usize) -> Vec<StereoFrame> {
        let (width, height) = (rig::RECORD_SIZE.0 as usize, rig::RECORD_SIZE.1 as usize);
        let mut encoders = [(); 2].map(|()| scene_codec::Encoder::new(width, height, scene_codec::Settings::default()));
        (0..count)
            .map(|n| {
                let records = [0, 1].map(|side| {
                    let shade = if side == 0 { 60 + 40 * n } else { 200 - 40 * n } as u8;
                    let luma = vec![shade; width * height];
                    let chroma = vec![128; width * height / 4];
                    let mut record = Vec::new();
                    encoders[side].encode([&luma, &chroma, &chroma], n == 0, None, &mut record);
                    Arc::from(record)
                });
                StereoFrame { timestamp: Timestamp(n as i64), keyframe: n == 0, records, after_gap: false }
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_frame_is_decoded_while_needed_and_otherwise_only_keyframes() -> Result<()> {
        let root = std::env::temp_dir().join(format!("bsw-decoding-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::new(root.clone(), root.join("recordings"))?;
        let arctos = Arctos::from_env()?;
        let account = Account::load(arctos.clone(), paths.account())?;
        let (job_queue, _jobs) = tokio::sync::mpsc::unbounded_channel();
        let hub = Arc::new(Hub::new(paths, arctos, account, Settings::default(), job_queue));
        let calibration = Calibration::nominal([Orientation::default(); 2]);
        hub.register("ar-1", IpAddr::from([10, 42, 0, 2]), None, calibration, None, Vec::new());
        let link = hub.link("ar-1").expect("registered");
        let mut live = link.live.subscribe();
        let mut previews = link.previews[Side::Right.index()].subscribe();
        let frames = stream(3);
        // What is decoded until nothing more comes for a while (decoding is
        // slow in debug builds).
        let decoded = async |live: &mut broadcast::Receiver<Arc<StereoYuv>>| {
            let mut shades = Vec::new();
            while let Ok(Ok(frame)) = tokio::time::timeout(Duration::from_secs(10), live.recv()).await {
                let [left, right] = frame.planes();
                shades.push((left.y[0], right.y[0]));
            }
            shades
        };
        for stereo in &frames {
            link.decoding.offer(stereo);
        }
        let near = |shades: Vec<(u8, u8)>, expected: &[(u8, u8)]| {
            shades.len() == expected.len()
                && shades.iter().zip(expected).all(|((l, r), (el, er))| l.abs_diff(*el) <= 4 && r.abs_diff(*er) <= 4)
        };
        let only_keyframes = decoded(&mut live).await;
        assert!(near(only_keyframes.clone(), &[(60, 200)]), "{only_keyframes:?}");
        hub.calibrating.send_modify(|cameras| {
            cameras.insert("ar-1".to_owned());
        });
        for stereo in &frames {
            link.decoding.offer(stereo);
        }
        let every_frame = decoded(&mut live).await;
        assert!(near(every_frame.clone(), &[(60, 200), (100, 160), (140, 120)]), "{every_frame:?}");
        tokio::time::timeout(Duration::from_secs(10), previews.wait_for(Option::is_some)).await??;
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }
}
