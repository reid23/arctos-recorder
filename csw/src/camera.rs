//! Captures both cameras with libcamera and codes their frames.
//!
//! The ISP produces two streams per frame: the full recording resolution and
//! a smaller preview for the camera's own web page. One thread owns
//! libcamera and recycles requests. While the camera streams to a base
//! station or records on its own, the cameras' frames are matched into
//! pairs exposed together as they arrive, and each camera has a thread
//! coding its frames of the pairs, in order, with a keyframe every
//! [`rig::KEYFRAME_INTERVAL`] pairs (see [`scene_codec`]). While the camera's
//! own web page is watched, every fourth frame also goes there at half the
//! previews' size.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use crossbeam_channel::{Receiver, Sender, unbounded};
use libcamera::camera::{ActiveCamera, CameraConfigurationStatus};
use libcamera::camera_manager::CameraManager;
use libcamera::color_space::ColorSpace;
use libcamera::control::ControlList;
use libcamera::controls::{
    AfMode, AfState, AfTrigger, ExposureTime, FrameDuration, FrameDurationLimits, LensPosition, SensorTimestamp,
};
use libcamera::formats;
use libcamera::geometry::Size;
use libcamera::request::{Request, RequestStatus, ReuseFlag};
use libcamera::stream::{Stream, StreamRole};
use protocol::{AutofocusOutcome, Focus, Side, Timestamp, rig};
use recorder::CameraFrame;
use tokio::sync::watch;
use turbojpeg::{Compressor, Subsamp, YuvPlanesImage};

use crate::clock::Clock;
use crate::dma::{self, Heap};
use crate::stats::FrameCounters;
use crate::stream::Captured;

/// Frame buffers per stream per camera; bounds how far encoding may lag.
const BUFFERS: u32 = 8;
/// Frames waiting for a camera's coder at which it is falling behind: it
/// then codes no more than [`BEHIND_SHARE`] of a frame, leaving the rest of
/// what changed to the frames after, puts off keyframes, and makes no web
/// previews.
const BEHIND: usize = 2;
/// The share of a frame's macroblocks a coder that is behind may code: an
/// eighth of a frame where everything changes takes some 15 ms of the
/// 18 ms frames come in.
const BEHIND_SHARE: usize = 8;
/// How often each camera's coder reports how it keeps up.
const CODER_REPORT_INTERVAL: Duration = Duration::from_secs(30);
/// How long autofocusing may take before the cameras still scanning count
/// as having found nothing to focus on.
const AUTOFOCUS_TIMEOUT: Duration = Duration::from_secs(10);
/// JPEG quality of the previews on the camera's own web page.
const WEB_PREVIEW_QUALITY: i32 = 60;
/// Every this many sensor frames goes to the camera's own web page.
const WEB_PREVIEW_DECIMATION: u32 = 4;

pub struct Outputs {
    /// Whether the camera records on its own, so its frames are wanted.
    pub recording: Arc<AtomicBool>,
    /// Whether it streams to a base station, so its frames are wanted.
    pub streaming: Arc<AtomicBool>,
    /// The JPEG quality (1 to 100) whose detail the coded frames keep.
    pub record_quality: Arc<AtomicU8>,
    /// Where the lenses should be focused; `None` until the base station
    /// says.
    pub focus: watch::Receiver<Option<Focus>>,
    pub autofocus: watch::Sender<Option<AutofocusOutcome>>,
    pub frames: Sender<Captured>,
    /// Whether anyone is watching the camera's own web page's previews.
    pub web_previews: watch::Receiver<bool>,
    pub web_frames: tokio::sync::broadcast::Sender<WebPreview>,
    pub counters: Arc<FrameCounters>,
}

/// A preview for the camera's own web page: of every fourth frame, at half
/// the previews' size.
#[derive(Clone)]
pub struct WebPreview {
    pub side: Side,
    pub jpeg: Arc<[u8]>,
}

/// Starts capturing in the background. Camera failures are unrecoverable, so
/// they terminate the process (systemd restarts it).
pub fn spawn(clock: Arc<Clock>, outputs: Outputs) {
    thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            let error = capture(Arc::new(Encoder { clock, outputs })).unwrap_err();
            tracing::error!("capture failed: {error:#}");
            std::process::exit(1);
        })
        .expect("spawn capture thread");
}

#[derive(Clone, Copy)]
struct Streams {
    record: Stream,
    preview: Stream,
}

enum Event {
    Completed(Side, Request),
    Encoded(Side, Request),
}

struct Job {
    side: Side,
    streams: Streams,
    request: Request,
    /// The pair a coded frame belongs to.
    pair: Option<Pair>,
    /// Whether a preview of it goes to the camera's web page.
    web: bool,
}

fn capture(encoder: Arc<Encoder>) -> Result<()> {
    let manager = CameraManager::new()?;
    let cameras = manager.cameras();
    ensure!(
        cameras.len() == 2,
        "expected two cameras, found {}",
        cameras.len()
    );
    let (events_tx, events_rx) = unbounded();
    let coding_jobs = Side::BOTH
        .into_iter()
        .map(|side| {
            let (jobs_tx, jobs) = unbounded();
            let (events, encoder) = (events_tx.clone(), encoder.clone());
            thread::Builder::new()
                .name(format!("code-{side:?}").to_lowercase())
                .spawn(move || {
                    let error = encoder.run_coding(side, jobs, events).unwrap_err();
                    tracing::error!("coder failed: {error:#}");
                    std::process::exit(1);
                })?;
            Ok(jobs_tx)
        })
        .collect::<Result<Vec<_>>>()?;
    let web_jobs = Side::BOTH
        .into_iter()
        .map(|side| {
            let (jobs_tx, jobs) = unbounded();
            let (events, encoder) = (events_tx.clone(), encoder.clone());
            thread::Builder::new()
                .name(format!("web-{side:?}").to_lowercase())
                .spawn(move || {
                    let error = encoder.run_web_previews(jobs, events).unwrap_err();
                    tracing::error!("web preview encoder failed: {error:#}");
                    std::process::exit(1);
                })?;
            Ok(jobs_tx)
        })
        .collect::<Result<Vec<_>>>()?;
    let heap = Heap::open()?;
    let (mut rigs, requests): (Vec<_>, Vec<_>) = Side::BOTH
        .into_iter()
        .map(|side| {
            let camera = cameras.get(side.index()).expect("checked camera count");
            tracing::info!("{side:?} camera: {}", camera.id());
            Rig::open(camera.acquire()?, side, &heap, events_tx.clone())
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .unzip();
    for (rig, requests) in rigs.iter_mut().zip(requests) {
        rig.start(requests)?;
    }
    let mut stats = [Stats::default(), Stats::default()];
    let mut web_picker = PreviewPicker::default();
    let mut pairer = CapturePairer::<Job>::default();
    let mut focuser = Focuser::default();
    for event in events_rx {
        let (side, request) = match event {
            Event::Encoded(side, request) => {
                rigs[side.index()].requeue(request)?;
                continue;
            }
            Event::Completed(side, request) => (side, request),
        };
        let sensor_nanos = *request.metadata().get::<SensorTimestamp>()?;
        rigs[side.index()].queued -= 1;
        let dropped = stats[side.index()].record(side, sensor_nanos, rigs[side.index()].queued, request.metadata());
        encoder.outputs.counters.count_capture(side, dropped);
        if let Some(outcome) = focuser.observe(side, request.metadata()) {
            encoder.outputs.autofocus.send_replace(Some(outcome));
        }
        let complete = request.status() == RequestStatus::Complete;
        let recording = encoder.outputs.recording.load(Ordering::Relaxed);
        let coding = recording || encoder.outputs.streaming.load(Ordering::Relaxed);
        let web = complete
            && *encoder.outputs.web_previews.borrow()
            && web_picker.pick(side, request.sequence(), sensor_nanos, WEB_PREVIEW_DECIMATION).is_some();
        let job = Job { side, streams: rigs[side.index()].streams, request, pair: None, web };
        if !coding {
            for job in pairer.stop() {
                rigs[job.side.index()].requeue(job.request)?;
            }
        }
        if complete && coding {
            let (paired, unpaired) = pairer.offer(side, job, sensor_nanos);
            for job in unpaired {
                rigs[job.side.index()].requeue(job.request)?;
            }
            if let Some((pair, jobs)) = paired {
                for mut job in jobs {
                    job.pair = Some(pair);
                    coding_jobs[job.side.index()].send(job).map_err(|_| anyhow!("coders stopped"))?;
                }
            }
        } else if job.web {
            web_jobs[side.index()].send(job).map_err(|_| anyhow!("web preview encoders stopped"))?;
        } else {
            rigs[side.index()].requeue(job.request)?;
        }
        focuser.follow(*encoder.outputs.focus.borrow(), recording, &mut rigs);
    }
    bail!("event channel closed")
}

/// Periodically logs how many frames a camera delivered, and how many it
/// dropped.
#[derive(Default)]
struct Stats {
    first: Option<i64>,
    last: i64,
    frames: u32,
    dropped: i64,
}

impl Stats {
    const INTERVAL_NANOS: i64 = 30_000_000_000;

    /// Records a frame, with the requests still queued with the camera,
    /// returning how many were dropped since the last.
    fn record(&mut self, side: Side, sensor_nanos: i64, queued: u32, metadata: &ControlList) -> u64 {
        let frame_nanos = rig::frame_micros() * 1000;
        let dropped = match self.first {
            None => {
                self.first = Some(sensor_nanos);
                0
            }
            Some(_) => {
                let gap = sensor_nanos - self.last;
                ((gap + frame_nanos / 2) / frame_nanos - 1).max(0)
            }
        };
        self.dropped += dropped;
        self.last = sensor_nanos;
        self.frames += 1;
        let elapsed = sensor_nanos - self.first.expect("set above");
        if elapsed >= Self::INTERVAL_NANOS {
            let fps = f64::from(self.frames) * 1e9 / elapsed as f64;
            tracing::info!(
                "{side:?} camera: {fps:.1} fps, {} frames dropped, {queued} requests queued, \
                 frame duration {:?} us, exposure {:?} us",
                self.dropped,
                metadata.get::<FrameDuration>().ok().map(|duration| duration.0),
                metadata.get::<ExposureTime>().ok().map(|exposure| exposure.0),
            );
            // Keeps `last`, so frames dropped between intervals still count.
            self.first = Some(sensor_nanos);
            self.frames = 0;
            self.dropped = 0;
        }
        dropped as u64
    }
}

/// Picks the frames sent live: every `decimation`th of the left camera's,
/// and the right camera's nearest in time to those. The cameras aren't
/// synchronized, so their own frame numbers don't line up.
#[derive(Default)]
struct PreviewPicker {
    /// When the left camera's last pick was taken.
    left_nanos: Option<i64>,
}

impl PreviewPicker {
    /// When the left camera's pick this frame is or goes with was taken, if
    /// the frame is picked.
    fn pick(&mut self, side: Side, sequence: u32, sensor_nanos: i64, decimation: u32) -> Option<i64> {
        match side {
            Side::Left => {
                let picked = sequence.is_multiple_of(decimation);
                if picked {
                    self.left_nanos = Some(sensor_nanos);
                }
                picked.then_some(sensor_nanos)
            }
            Side::Right => {
                let left_nanos = self.left_nanos?;
                let frame_nanos = rig::frame_micros() * 1000;
                let interval_nanos = frame_nanos * i64::from(decimation);
                let offset = (sensor_nanos - left_nanos).rem_euclid(interval_nanos);
                if offset < frame_nanos / 2 {
                    Some(sensor_nanos - offset)
                } else if interval_nanos - offset < frame_nanos / 2 {
                    Some(sensor_nanos + interval_nanos - offset)
                } else {
                    None
                }
            }
        }
    }
}

/// Which pair a recorded frame belongs to.
#[derive(Clone, Copy)]
struct Pair {
    index: u64,
    /// Whether both cameras' frames of it are to be keyframes.
    keyframe: bool,
}

/// Matches the two cameras' recorded frames exposed together into pairs as
/// they arrive, so each camera's coder codes the same pairs and their
/// keyframes fall on the same ones. A frame no frame of the other camera is
/// near is passed back unrecorded.
struct CapturePairer<T> {
    /// Each camera's frames waiting for the other's, with their sensor
    /// times, oldest first.
    waiting: [std::collections::VecDeque<(i64, T)>; 2],
    next: u64,
    /// Pairs since the last keyframe; `None` until the first after
    /// recording starts.
    since_keyframe: Option<u32>,
}

impl<T> Default for CapturePairer<T> {
    fn default() -> Self {
        CapturePairer { waiting: Default::default(), next: 0, since_keyframe: None }
    }
}

impl<T> CapturePairer<T> {
    /// Takes `side`'s recorded frame exposed at `sensor_nanos`, returning a
    /// pair it completes (indexed by [`Side::index`]) and the frames now
    /// known to have no partner.
    fn offer(&mut self, side: Side, frame: T, sensor_nanos: i64) -> (Option<(Pair, [T; 2])>, Vec<T>) {
        let skew = rig::frame_micros() * 1000 / 2;
        let other = &mut self.waiting[side.opposite().index()];
        let mut unpaired = Vec::new();
        while other.front().is_some_and(|(nanos, _)| *nanos < sensor_nanos - skew) {
            unpaired.push(other.pop_front().expect("checked").1);
        }
        if other.front().is_none_or(|(nanos, _)| (*nanos - sensor_nanos).abs() > skew) {
            self.waiting[side.index()].push_back((sensor_nanos, frame));
            return (None, unpaired);
        }
        let (_, partner) = other.pop_front().expect("checked");
        let keyframe = self.since_keyframe.is_none_or(|since| since + 1 >= rig::KEYFRAME_INTERVAL);
        self.since_keyframe = Some(if keyframe { 0 } else { self.since_keyframe.expect("checked") + 1 });
        let pair = Pair { index: self.next, keyframe };
        self.next += 1;
        let frames = match side {
            Side::Left => [frame, partner],
            Side::Right => [partner, frame],
        };
        (Some((pair, frames)), unpaired)
    }

    /// Recording stopped: the next pair is a keyframe, and frames waiting
    /// go back unrecorded.
    fn stop(&mut self) -> Vec<T> {
        self.since_keyframe = None;
        self.waiting.iter_mut().flat_map(|waiting| waiting.drain(..).map(|(_, frame)| frame)).collect()
    }
}

/// Follows the base station's focus instructions: holds the lenses where
/// told, or autofocuses them once for each request.
#[derive(Default)]
struct Focuser {
    /// Where the lenses were last told to stay.
    held: Option<[f32; 2]>,
    /// The last autofocus request started.
    requested: Option<Timestamp>,
    scan: Option<Scan>,
}

/// An autofocus of both cameras under way.
struct Scan {
    requested: Timestamp,
    started: Instant,
    progress: [ScanProgress; 2],
}

#[derive(Clone, Copy)]
enum ScanProgress {
    /// Not seen scanning yet: frames asked for before the scan report the
    /// state from before it.
    Waiting,
    Scanning,
    Focused(f32),
    Failed,
}

/// Focus controls to send with a camera's next request.
#[derive(Clone, Copy)]
enum LensCommand {
    Hold(f32),
    Autofocus,
}

impl LensCommand {
    fn add_to(self, controls: &mut ControlList) -> Result<()> {
        match self {
            LensCommand::Hold(position) => {
                controls.set(AfMode::Manual)?;
                controls.set(LensPosition(position))?;
            }
            LensCommand::Autofocus => {
                controls.set(AfMode::Auto)?;
                controls.set(AfTrigger::Start)?;
            }
        }
        Ok(())
    }
}

impl Focuser {
    /// Acts on the base station's latest instructions. Autofocusing waits
    /// until nothing is being recorded.
    fn follow(&mut self, focus: Option<Focus>, recording: bool, rigs: &mut [Rig]) {
        match focus {
            Some(Focus::Fixed { lens_positions }) if self.held != Some(lens_positions) => {
                tracing::info!("holding the lenses at {lens_positions:?}");
                for (rig, position) in rigs.iter_mut().zip(lens_positions) {
                    rig.lens_command = Some(LensCommand::Hold(position));
                }
                self.held = Some(lens_positions);
                self.scan = None;
            }
            Some(Focus::Auto { requested }) if self.requested != Some(requested) && !recording => {
                tracing::info!("autofocusing");
                for rig in rigs.iter_mut() {
                    rig.lens_command = Some(LensCommand::Autofocus);
                }
                self.held = None;
                self.requested = Some(requested);
                self.scan = Some(Scan {
                    requested,
                    started: Instant::now(),
                    progress: [ScanProgress::Waiting; 2],
                });
            }
            _ => {}
        }
    }

    /// Follows an autofocus in the metadata of `side`'s frames, returning
    /// its outcome once both cameras have finished.
    fn observe(&mut self, side: Side, metadata: &ControlList) -> Option<AutofocusOutcome> {
        let scan = self.scan.as_mut()?;
        let progress = &mut scan.progress[side.index()];
        if let Ok(state) = metadata.get::<AfState>() {
            *progress = match (*progress, state) {
                (ScanProgress::Waiting, AfState::Scanning) => ScanProgress::Scanning,
                (ScanProgress::Scanning, AfState::Focused) => match metadata.get::<LensPosition>() {
                    Ok(position) => ScanProgress::Focused(*position),
                    Err(_) => ScanProgress::Failed,
                },
                (ScanProgress::Scanning, AfState::Failed) => ScanProgress::Failed,
                (progress, _) => progress,
            };
        }
        let finished = scan
            .progress
            .iter()
            .all(|progress| matches!(progress, ScanProgress::Focused(_) | ScanProgress::Failed));
        if !finished && scan.started.elapsed() < AUTOFOCUS_TIMEOUT {
            return None;
        }
        let outcome = AutofocusOutcome {
            requested: scan.requested,
            lens_positions: scan.progress.map(|progress| match progress {
                ScanProgress::Focused(position) => Some(position),
                _ => None,
            }),
        };
        tracing::info!("autofocused the lenses to {:?}", outcome.lens_positions);
        self.scan = None;
        Some(outcome)
    }
}

/// One configured camera.
struct Rig<'d> {
    camera: ActiveCamera<'d>,
    streams: Streams,
    /// Focus controls to send with the next request.
    lens_command: Option<LensCommand>,
    /// The requests queued with the camera and not yet completed.
    queued: u32,
}

impl<'d> Rig<'d> {
    /// Sets `camera` up, returning it with the requests to start it with.
    fn open(mut camera: ActiveCamera<'d>, side: Side, heap: &Heap, events: Sender<Event>) -> Result<(Self, Vec<Request>)> {
        camera.on_request_completed(move |request| {
            // Only fails during shutdown.
            let _ = events.send(Event::Completed(side, request));
        });
        let streams = configure(&mut camera)?;
        let mut rig = Rig {
            camera,
            streams,
            lens_command: None,
            queued: 0,
        };
        let requests = rig.create_requests(heap)?;
        Ok((rig, requests))
    }

    fn create_requests(&mut self, heap: &Heap) -> Result<Vec<Request>> {
        (0..BUFFERS)
            .map(|i| {
                let mut request = self
                    .camera
                    .create_request(Some(u64::from(i)))
                    .context("create request")?;
                request.add_buffer(&self.streams.record, heap.yuv420(rig::RECORD_SIZE)?)?;
                request.add_buffer(&self.streams.preview, heap.yuv420(rig::PREVIEW_SIZE)?)?;
                Ok(request)
            })
            .collect()
    }

    fn start(&mut self, requests: Vec<Request>) -> Result<()> {
        // Controls without an info map are silently dropped on their way to
        // the (out-of-process) IPA.
        let mut controls =
            ControlList::from_info_map(self.camera.controls()).context("creating control list")?;
        controls.set(FrameDurationLimits([rig::frame_micros(); 2]))?;
        if let Some(command) = self.lens_command.take() {
            command.add_to(&mut controls)?;
        }
        self.camera.start(Some(&*controls))?;
        for request in requests {
            self.camera.queue_request(request).map_err(|(_, e)| e)?;
            self.queued += 1;
        }
        Ok(())
    }

    /// Queues `request` again, with any focus controls waiting.
    fn requeue(&mut self, mut request: Request) -> Result<()> {
        request.reuse(ReuseFlag::REUSE_BUFFERS);
        if let Some(command) = self.lens_command.take() {
            command.add_to(request.controls_mut())?;
        }
        self.camera.queue_request(request).map_err(|(_, e)| e)?;
        self.queued += 1;
        Ok(())
    }
}

/// Configures the stopped `camera` for full-size frames to code and
/// previews for the web page.
fn configure(camera: &mut ActiveCamera) -> Result<Streams> {
    let mut config = camera
        .generate_configuration(&[StreamRole::VideoRecording, StreamRole::ViewFinder])
        .context("camera has no two-stream configuration")?;
    let sizes = [rig::RECORD_SIZE, rig::PREVIEW_SIZE];
    for (i, (width, height)) in sizes.into_iter().enumerate() {
        let mut stream = config.get_mut(i).expect("two streams requested");
        stream.set_pixel_format(formats::YUV420);
        stream.set_size(Size { width, height });
        stream.set_buffer_count(BUFFERS);
        // Full-range BT.601 is what JPEG decoders assume.
        stream.set_color_space(Some(ColorSpace::sycc()));
    }
    ensure!(
        !matches!(config.validate(), CameraConfigurationStatus::Invalid),
        "invalid camera configuration"
    );
    for (i, (width, height)) in sizes.into_iter().enumerate() {
        let stream = config.get(i).expect("two streams requested");
        let size = stream.get_size();
        ensure!(
            stream.get_pixel_format() == formats::YUV420
                && (size.width, size.height) == (width, height)
                && stream.get_stride() == width,
            "camera adjusted stream {i}: {:?}",
            stream
        );
    }
    camera.configure(&mut config)?;

    let stream = |i: usize| config.get(i).and_then(|s| s.stream()).expect("configured");
    Ok(Streams {
        record: stream(0),
        preview: stream(1),
    })
}

struct Encoder {
    clock: Arc<Clock>,
    outputs: Outputs,
}

impl Encoder {
    /// Codes one camera's frames of the pairs, in order, and encodes their
    /// web previews.
    fn run_coding(&self, side: Side, jobs: Receiver<Job>, events: Sender<Event>) -> Result<()> {
        let mut compressor = Compressor::new()?;
        // The coder, and the quality it was made for.
        let mut coder: Option<(u8, scene_codec::Encoder)> = None;
        let (width, height) = (rig::RECORD_SIZE.0 as usize, rig::RECORD_SIZE.1 as usize);
        // Reported every so often: the slowest frame and the longest queue.
        let mut reported = Instant::now();
        let (mut slowest, mut most_waiting, mut behind_frames) = (Duration::ZERO, 0, 0);
        let macroblocks = (width / 16) * (height / 16);
        for job in jobs.iter() {
            let waiting = jobs.len();
            most_waiting = most_waiting.max(waiting);
            let behind = waiting >= BEHIND;
            behind_frames += behind as u32;
            let started = Instant::now();
            let pair = job.pair.expect("coded frames are paired");
            let quality = self.outputs.record_quality.load(Ordering::Relaxed);
            if coder.as_ref().is_none_or(|(made_for, _)| *made_for != quality) {
                let settings = scene_codec::Settings {
                    quality_scale: scene_codec::quality_scale(quality),
                    ..Default::default()
                };
                coder = Some((quality, scene_codec::Encoder::new(width, height, settings)));
            }
            let (_, encoder) = coder.as_mut().expect("made above");
            let buffer = job
                .request
                .buffer(&job.streams.record)
                .expect("record buffer attached");
            let mut record = Vec::new();
            // A new coder's first frame is a keyframe, whatever the pair's.
            let summary = dma::read(buffer, |planes| {
                encoder.encode(planes, pair.keyframe && !behind, behind.then_some(macroblocks / BEHIND_SHARE), &mut record)
            })?;
            // Web previews are what give way while the coder is behind.
            if job.web && !behind {
                self.encode_web(&mut compressor, &job)?;
            }
            let timestamp = self.timestamp(&job)?;
            events
                .send(Event::Encoded(side, job.request))
                .map_err(|_| anyhow!("capture stopped"))?;
            self.outputs.frames.send(Captured::Frame(CameraFrame {
                side,
                timestamp,
                pair: pair.index,
                keyframe: summary.keyframe,
                record: record.into(),
            }))?;
            slowest = slowest.max(started.elapsed());
            if reported.elapsed() >= CODER_REPORT_INTERVAL {
                tracing::info!(
                    "{side:?} coder: slowest frame {} ms, at most {most_waiting} frames waiting, {behind_frames} coded behind",
                    slowest.as_millis()
                );
                reported = Instant::now();
                (slowest, most_waiting, behind_frames) = (Duration::ZERO, 0, 0);
            }
        }
        bail!("job channel closed")
    }

    fn timestamp(&self, job: &Job) -> Result<Timestamp> {
        let sensor_nanos = *job.request.metadata().get::<SensorTimestamp>()?;
        Ok(self.clock.boottime_to_timestamp(sensor_nanos / 1000))
    }

    fn run_web_previews(&self, jobs: Receiver<Job>, events: Sender<Event>) -> Result<()> {
        let mut compressor = Compressor::new()?;
        while let Ok(mut job) = jobs.recv() {
            // Previews with newer ones waiting behind them aren't worth
            // encoding.
            for newer in jobs.try_iter() {
                events
                    .send(Event::Encoded(job.side, job.request))
                    .map_err(|_| anyhow!("capture stopped"))?;
                job = newer;
            }
            self.encode_web(&mut compressor, &job)?;
            events
                .send(Event::Encoded(job.side, job.request))
                .map_err(|_| anyhow!("capture stopped"))?;
        }
        bail!("web preview job channel closed")
    }

    fn encode_web(&self, compressor: &mut Compressor, job: &Job) -> Result<()> {
        let buffer = job
            .request
            .buffer(&job.streams.preview)
            .expect("preview buffer attached");
        let jpeg = dma::read(buffer, |planes| half_size_jpeg(compressor, planes, rig::PREVIEW_SIZE))??;
        // Nobody may be listening any more.
        let _ = self.outputs.web_frames.send(WebPreview {
            side: job.side,
            jpeg: jpeg.into(),
        });
        Ok(())
    }
}

/// JPEG-encodes a YUV 4:2:0 image of `width` by `height` at half the size,
/// each pixel the average of four.
fn half_size_jpeg(compressor: &mut Compressor, [y, u, v]: [&[u8]; 3], (width, height): (u32, u32)) -> Result<Vec<u8>> {
    fn halve(plane: &[u8], width: usize, height: usize) -> Vec<u8> {
        let mut half = Vec::with_capacity(width / 2 * (height / 2));
        for row in 0..height / 2 {
            let top = &plane[2 * row * width..][..width];
            let bottom = &plane[(2 * row + 1) * width..][..width];
            for column in 0..width / 2 {
                let sum = u16::from(top[2 * column])
                    + u16::from(top[2 * column + 1])
                    + u16::from(bottom[2 * column])
                    + u16::from(bottom[2 * column + 1]);
                half.push(((sum + 2) / 4) as u8);
            }
        }
        half
    }
    let (width, height) = (width as usize, height as usize);
    let (y, u, v) = (
        halve(y, width, height),
        halve(u, width / 2, height / 2),
        halve(v, width / 2, height / 2),
    );
    compressor.set_quality(WEB_PREVIEW_QUALITY)?;
    Ok(compressor.compress_yuv_planes_to_vec(&YuvPlanesImage {
        y_plane: &y,
        u_plane: &u,
        v_plane: &v,
        width: width / 2,
        height: height / 2,
        y_stride: width / 2,
        u_stride: width / 4,
        v_stride: width / 4,
        subsamp: Subsamp::Sub2x2,
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_frames_pair_with_the_other_cameras_nearest_and_keyframes_fall_together() {
        let frame_nanos = rig::frame_micros() * 1000;
        let mut pairer = CapturePairer::default();
        let mut pairs = Vec::new();
        let mut unpaired = Vec::new();
        // The right camera runs a third of a frame behind, and its frame 5 is lost.
        for n in 0..(2 * rig::KEYFRAME_INTERVAL as i64 + 3) {
            for (side, nanos) in [(Side::Left, n * frame_nanos), (Side::Right, n * frame_nanos + frame_nanos / 3)] {
                if side == Side::Right && n == 5 {
                    continue;
                }
                let (paired, lost) = pairer.offer(side, (side, n), nanos);
                pairs.extend(paired);
                unpaired.extend(lost);
            }
        }
        assert_eq!(unpaired, [(Side::Left, 5)]);
        assert!(pairs.iter().all(|(_, [left, right])| left.0 == Side::Left && right.0 == Side::Right && left.1 == right.1));
        assert!(pairs.iter().enumerate().all(|(i, (pair, _))| pair.index == i as u64));
        let keyframes: Vec<i64> = pairs.iter().filter(|(pair, _)| pair.keyframe).map(|(_, [left, _])| left.1).collect();
        let interval = rig::KEYFRAME_INTERVAL as i64;
        // Counted in pairs, so the lost frame puts later keyframes a frame later.
        assert_eq!(keyframes, [0, interval + 1, 2 * interval + 1]);
        let (paired, _) = pairer.offer(Side::Left, (Side::Left, 1000), 1000 * frame_nanos);
        assert!(paired.is_none());
        assert_eq!(pairer.stop(), [(Side::Left, 1000)]);
        let (paired, _) = pairer.offer(Side::Right, (Side::Right, 0), 0);
        assert!(paired.is_none());
        let (paired, _) = pairer.offer(Side::Left, (Side::Left, 0), 0);
        assert!(paired.expect("paired").0.keyframe, "recording again starts with a keyframe");
    }

    #[test]
    fn the_right_camera_picks_the_frames_nearest_the_left_cameras_picks() {
        let frame_nanos = rig::frame_micros() * 1000;
        for (right_sequence_offset, right_phase_nanos) in [(0, 0), (1, 3_000_000), (3, -8_000_000), (2, 8_500_000)] {
            let mut picker = PreviewPicker::default();
            let mut left_picks = Vec::new();
            let mut right_picks = Vec::new();
            for frame in 0..200_i64 {
                let left_nanos = frame * frame_nanos;
                if picker.pick(Side::Left, frame as u32, left_nanos, WEB_PREVIEW_DECIMATION).is_some() {
                    left_picks.push(left_nanos);
                }
                let right_nanos = left_nanos + right_phase_nanos;
                let right_sequence = (frame + right_sequence_offset) as u32;
                if picker.pick(Side::Right, right_sequence, right_nanos, WEB_PREVIEW_DECIMATION).is_some() {
                    right_picks.push(right_nanos);
                }
            }
            assert_eq!(left_picks.len(), 50);
            assert_eq!(right_picks.len(), 50);
            for (left, right) in left_picks.iter().zip(&right_picks) {
                assert!((right - left).abs() < frame_nanos / 2);
            }
        }
    }
}
