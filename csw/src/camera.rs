//! Captures both cameras with libcamera and JPEG-encodes their frames.
//!
//! The ISP produces two streams per frame: the full recording resolution and
//! a preview of the size the base station asks for. One thread owns
//! libcamera and recycles requests. While recording, every second recording
//! JPEG is also sent live without another encode. While idle, each camera
//! has a thread encoding every fourth preview frame. The right camera's
//! frames sent live are the ones nearest in time to the left camera's, so the
//! base station can pair them. Previews are only sent while the base station
//! streams them, or one pair when it asks. Streaming at full rate, every
//! frame is encoded at the recording resolution and sent live. While the
//! camera's own web page is watched, every fourth frame also goes there at
//! half the previews' size.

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
use protocol::{AutofocusOutcome, Focus, LiveMedia, PreviewFrame, Side, Timestamp, rig};
use tokio::sync::watch;
use turbojpeg::{Compressor, Subsamp, YuvPlanesImage};

use crate::clock::Clock;
use crate::dma::{self, Buffer, Heap};
use crate::recorder::{CameraFrame, Input};
use crate::stats::FrameCounters;

/// Frame buffers per stream per camera; bounds how far encoding may lag.
const BUFFERS: u32 = 8;
/// Threads encoding the full-resolution frames of both cameras.
const RECORD_ENCODERS: usize = 4;
/// How long autofocusing may take before the cameras still scanning count
/// as having found nothing to focus on.
const AUTOFOCUS_TIMEOUT: Duration = Duration::from_secs(10);
/// JPEG quality of the previews on the camera's own web page.
const WEB_PREVIEW_QUALITY: i32 = 60;
/// Frames between noticing a preview request and the earliest frame
/// answering it, so that neither camera's frame of that moment has been
/// passed over yet.
const REQUEST_LEAD_FRAMES: i64 = 2;

pub struct Outputs {
    /// Whether full-resolution frames are wanted (only while a match is on).
    pub recording: Arc<AtomicBool>,
    /// JPEG quality of the full-resolution frames.
    pub record_quality: Arc<AtomicU8>,
    /// The size the previews should be. Changing it restarts capturing, so
    /// it waits until nothing is being recorded.
    pub preview_size: watch::Receiver<(u32, u32)>,
    pub preview_quality: Arc<AtomicU8>,
    /// Which previews the base station wants.
    pub live: watch::Receiver<LiveMedia>,
    /// Where the lenses should be focused; `None` until the base station
    /// says.
    pub focus: watch::Receiver<Option<Focus>>,
    pub autofocus: watch::Sender<Option<AutofocusOutcome>>,
    pub frames: Sender<Input>,
    pub previews: tokio::sync::mpsc::Sender<PreviewFrame<Arc<[u8]>>>,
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
    preview_size: (u32, u32),
}

enum Event {
    Completed(Side, Request),
    Encoded(Side, Request),
}

struct Job {
    side: Side,
    streams: Streams,
    request: Request,
    /// Whether the full-resolution frame is to be encoded.
    full: bool,
    /// Whether the full-resolution frame is recorded.
    record: bool,
    /// Whether the encoded frame is also sent live.
    preview: bool,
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
    let (record_jobs_tx, record_jobs_rx) = unbounded();
    for i in 0..RECORD_ENCODERS {
        let (jobs, events, encoder) = (record_jobs_rx.clone(), events_tx.clone(), encoder.clone());
        thread::Builder::new()
            .name(format!("encode-{i}"))
            .spawn(move || {
                let error = encoder.run_records(jobs, events).unwrap_err();
                tracing::error!("encoder failed: {error:#}");
                std::process::exit(1);
            })?;
    }
    let preview_jobs = Side::BOTH
        .into_iter()
        .map(|side| {
            let (jobs_tx, jobs) = unbounded();
            let (events, encoder) = (events_tx.clone(), encoder.clone());
            thread::Builder::new()
                .name(format!("preview-{side:?}").to_lowercase())
                .spawn(move || {
                    let error = encoder.run_previews(jobs, events).unwrap_err();
                    tracing::error!("preview encoder failed: {error:#}");
                    std::process::exit(1);
                })?;
            Ok(jobs_tx)
        })
        .collect::<Result<Vec<_>>>()?;

    let heap = Heap::open()?;
    let mut preview_size = rig::DEFAULT_PREVIEW_SIZE;
    let (mut rigs, requests): (Vec<_>, Vec<_>) = Side::BOTH
        .into_iter()
        .map(|side| {
            let camera = cameras.get(side.index()).expect("checked camera count");
            tracing::info!("{side:?} camera: {}", camera.id());
            Rig::open(camera.acquire()?, side, &heap, events_tx.clone(), preview_size)
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .unzip();
    start_all(&mut rigs, requests)?;

    let mut stats = [Stats::default(), Stats::default()];
    let mut picker = PreviewPicker::default();
    let mut web_picker = PreviewPicker::default();
    let mut requested = RequestedPreview::default();
    let mut focuser = Focuser::default();
    // Preview sizes the cameras couldn't be set up for, which aren't tried
    // again.
    let mut refused = Vec::new();
    // While the cameras are stopped to change the previews' size: the
    // requests each has back, and the size wanted.
    let mut stopped: Option<([Vec<Request>; 2], (u32, u32))> = None;
    for event in events_rx {
        match (event, &mut stopped) {
            (Event::Completed(side, request), None) => {
                let sensor_nanos = *request.metadata().get::<SensorTimestamp>()?;
                rigs[side.index()].queued -= 1;
                let dropped = stats[side.index()].record(
                    side,
                    sensor_nanos,
                    rigs[side.index()].queued,
                    request.metadata(),
                );
                encoder.outputs.counters.count_capture(side, dropped);
                if let Some(outcome) = focuser.observe(side, request.metadata()) {
                    encoder.outputs.autofocus.send_replace(Some(outcome));
                }
                let complete = request.status() == RequestStatus::Complete;
                let live = *encoder.outputs.live.borrow();
                let record = complete && encoder.outputs.recording.load(Ordering::Relaxed);
                let full = record || (complete && live.full_rate);
                let preview_decimation = if live.full_rate {
                    1
                } else if record {
                    rig::RECORD_PREVIEW_DECIMATION
                } else {
                    rig::IDLE_PREVIEW_DECIMATION
                };
                let pick = complete
                    .then(|| picker.pick(side, request.sequence(), sensor_nanos, preview_decimation))
                    .flatten();
                let answers_request = requested.answers(live.preview_requests, side, sensor_nanos, pick);
                let preview = pick.is_some() && (live.previews || answers_request);
                let web = complete
                    && *encoder.outputs.web_previews.borrow()
                    && web_picker
                        .pick(side, request.sequence(), sensor_nanos, rig::IDLE_PREVIEW_DECIMATION)
                        .is_some();
                let job = Job {
                    side,
                    streams: rigs[side.index()].streams,
                    request,
                    full,
                    record,
                    preview,
                    web,
                };
                if job.full {
                    record_jobs_tx.send(job).map_err(|_| anyhow!("encoders stopped"))?;
                } else if job.preview || job.web {
                    preview_jobs[side.index()]
                        .send(job)
                        .map_err(|_| anyhow!("preview encoders stopped"))?;
                } else {
                    rigs[side.index()].requeue(job.request)?;
                }
            }
            (Event::Encoded(side, request), None) => rigs[side.index()].requeue(request)?,
            (Event::Completed(side, request), Some((returned, _))) => {
                rigs[side.index()].queued -= 1;
                returned[side.index()].push(request);
            }
            (Event::Encoded(side, request), Some((returned, _))) => {
                returned[side.index()].push(request);
            }
        }
        match &stopped {
            None => {
                let recording = encoder.outputs.recording.load(Ordering::Relaxed);
                focuser.follow(*encoder.outputs.focus.borrow(), recording, &mut rigs);
                let wanted = *encoder.outputs.preview_size.borrow();
                if wanted != preview_size && !refused.contains(&wanted) && !recording {
                    tracing::info!("changing the previews to {} by {}", wanted.0, wanted.1);
                    // The requests queued come back cancelled.
                    for rig in &mut rigs {
                        rig.camera.stop()?;
                    }
                    stopped = Some((Default::default(), wanted));
                }
            }
            Some((returned, wanted)) if returned.iter().all(|requests| requests.len() == BUFFERS as usize) => {
                let wanted = *wanted;
                // Frees the old buffers, making room for the new ones.
                stopped = None;
                let reconfigured = rigs
                    .iter_mut()
                    .map(|rig| rig.reconfigure(&heap, wanted))
                    .collect::<Result<Vec<_>>>();
                let requests = match reconfigured {
                    Ok(requests) => {
                        preview_size = wanted;
                        requests
                    }
                    Err(e) => {
                        tracing::error!(
                            "the cameras can't send {} by {} previews, so they stay {} by {}: {e:#}",
                            wanted.0,
                            wanted.1,
                            preview_size.0,
                            preview_size.1
                        );
                        refused.push(wanted);
                        rigs.iter_mut()
                            .map(|rig| rig.reconfigure(&heap, preview_size))
                            .collect::<Result<Vec<_>>>()?
                    }
                };
                focuser.restarting(&mut rigs);
                start_all(&mut rigs, requests)?;
                stats = [Stats::default(), Stats::default()];
                picker = PreviewPicker::default();
            }
            Some(_) => {}
        }
    }
    bail!("event channel closed")
}

/// Starts each rig with its requests.
fn start_all(rigs: &mut [Rig], requests: Vec<Vec<Request>>) -> Result<()> {
    for (rig, requests) in rigs.iter_mut().zip(requests) {
        rig.start(requests)?;
    }
    Ok(())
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

/// Answers the base station's requests for a pair of previews while it
/// isn't streaming them: with the first pick from a little after the
/// request that both cameras' frames make it for, whichever comes first.
#[derive(Default)]
struct RequestedPreview {
    /// The request last seen; `None` before the first, which is answered
    /// too, so the base station has a preview from the start.
    seen: Option<u32>,
    /// Picks from this sensor time on answer the last request.
    from: i64,
    /// The left camera's pick answering it, and which cameras' frames have
    /// been sent for it, by [`Side::index`].
    answer: Option<(i64, [bool; 2])>,
}

impl RequestedPreview {
    /// Whether `side`'s frame at `sensor_nanos`, picked as going with the
    /// left camera's pick at `pick`, answers a request.
    fn answers(&mut self, request: u32, side: Side, sensor_nanos: i64, pick: Option<i64>) -> bool {
        let frame_nanos = rig::frame_micros() * 1000;
        if self.seen != Some(request) {
            self.seen = Some(request);
            self.from = sensor_nanos + REQUEST_LEAD_FRAMES * frame_nanos;
            self.answer = None;
        }
        let Some(pick) = pick.filter(|pick| *pick >= self.from) else {
            return false;
        };
        let mut sent = [false; 2];
        if let Some((answer, answer_sent)) = self.answer {
            if (pick - answer).abs() < frame_nanos / 2 {
                if answer_sent[side.index()] {
                    return false;
                }
                sent = answer_sent;
            } else if pick < answer || answer_sent == [true; 2] {
                return false;
            }
            // Otherwise the other camera's frame for the answer was lost,
            // so this pick answers instead.
        }
        sent[side.index()] = true;
        self.answer = Some((pick, sent));
        true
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

    /// Before the cameras restart, which cuts an autofocus short: has them
    /// start with the lenses where they were told to stay, and has an
    /// autofocus cut short done again.
    fn restarting(&mut self, rigs: &mut [Rig]) {
        if self.scan.take().is_some() {
            self.requested = None;
        }
        for (rig, side) in rigs.iter_mut().zip(Side::BOTH) {
            rig.lens_command = self.held.map(|positions| LensCommand::Hold(positions[side.index()]));
        }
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
    /// Sets `camera` up for `preview_size` previews, returning it with the
    /// requests to start it with.
    fn open(
        mut camera: ActiveCamera<'d>,
        side: Side,
        heap: &Heap,
        events: Sender<Event>,
        preview_size: (u32, u32),
    ) -> Result<(Self, Vec<Request>)> {
        camera.on_request_completed(move |request| {
            // Only fails during shutdown.
            let _ = events.send(Event::Completed(side, request));
        });
        let streams = configure(&mut camera, preview_size)?;
        let mut rig = Rig {
            camera,
            streams,
            lens_command: None,
            queued: 0,
        };
        let requests = rig.create_requests(heap)?;
        Ok((rig, requests))
    }

    /// Sets the stopped camera up for `preview_size` previews, returning the
    /// requests to start it with.
    fn reconfigure(&mut self, heap: &Heap, preview_size: (u32, u32)) -> Result<Vec<Request>> {
        self.streams = configure(&mut self.camera, preview_size)?;
        self.create_requests(heap)
    }

    fn create_requests(&mut self, heap: &Heap) -> Result<Vec<Request>> {
        (0..BUFFERS)
            .map(|i| {
                let mut request = self
                    .camera
                    .create_request(Some(u64::from(i)))
                    .context("create request")?;
                request.add_buffer(&self.streams.record, heap.yuv420(rig::RECORD_SIZE)?)?;
                request.add_buffer(&self.streams.preview, heap.yuv420(self.streams.preview_size)?)?;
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

/// Configures the stopped `camera` for full-size frames to record and
/// `preview_size` previews.
fn configure(camera: &mut ActiveCamera, preview_size: (u32, u32)) -> Result<Streams> {
    let mut config = camera
        .generate_configuration(&[StreamRole::VideoRecording, StreamRole::ViewFinder])
        .context("camera has no two-stream configuration")?;
    let sizes = [rig::RECORD_SIZE, preview_size];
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
        preview_size,
    })
}

struct Encoder {
    clock: Arc<Clock>,
    outputs: Outputs,
}

impl Encoder {
    fn run_records(&self, jobs: Receiver<Job>, events: Sender<Event>) -> Result<()> {
        let mut compressor = Compressor::new()?;
        for job in jobs {
            let frame = self.encode_record(&mut compressor, &job)?;
            if job.web {
                self.encode_web(&mut compressor, &job)?;
            }
            events
                .send(Event::Encoded(job.side, job.request))
                .map_err(|_| anyhow!("capture stopped"))?;
            if job.preview {
                let sent = self
                    .outputs
                    .previews
                    .try_send(PreviewFrame {
                        side: frame.side,
                        timestamp: frame.timestamp,
                        jpeg: Arc::clone(&frame.jpeg),
                    })
                    .is_ok();
                self.outputs.counters.count_preview(frame.side, sent);
            }
            if job.record {
                self.outputs.frames.send(Input::Frame(frame))?;
            }
        }
        bail!("job channel closed")
    }

    fn run_previews(&self, jobs: Receiver<Job>, events: Sender<Event>) -> Result<()> {
        let mut compressor = Compressor::new()?;
        while let Ok(mut job) = jobs.recv() {
            // Previews are the live stream, so ones with newer ones waiting
            // behind them aren't worth encoding.
            for newer in jobs.try_iter() {
                if job.preview {
                    self.outputs.counters.count_preview(job.side, false);
                }
                events
                    .send(Event::Encoded(job.side, job.request))
                    .map_err(|_| anyhow!("capture stopped"))?;
                job = newer;
            }
            if job.preview {
                self.encode_preview(&mut compressor, &job)?;
            }
            if job.web {
                self.encode_web(&mut compressor, &job)?;
            }
            events
                .send(Event::Encoded(job.side, job.request))
                .map_err(|_| anyhow!("capture stopped"))?;
        }
        bail!("preview job channel closed")
    }

    fn encode_record(&self, compressor: &mut Compressor, job: &Job) -> Result<CameraFrame> {
        let sensor_nanos = *job.request.metadata().get::<SensorTimestamp>()?;
        let timestamp = self.clock.boottime_to_timestamp(sensor_nanos / 1000);
        let buffer = job
            .request
            .buffer(&job.streams.record)
            .expect("record buffer attached");
        let quality = self.outputs.record_quality.load(Ordering::Relaxed).into();
        let jpeg = compress(compressor, buffer, rig::RECORD_SIZE, quality)?.into();
        Ok(CameraFrame {
            side: job.side,
            timestamp,
            jpeg,
        })
    }

    fn encode_preview(&self, compressor: &mut Compressor, job: &Job) -> Result<()> {
        let buffer = job
            .request
            .buffer(&job.streams.preview)
            .expect("preview buffer attached");
        let quality = self.outputs.preview_quality.load(Ordering::Relaxed).into();
        let jpeg = compress(compressor, buffer, job.streams.preview_size, quality)?;
        let sensor_nanos = *job.request.metadata().get::<SensorTimestamp>()?;
        let timestamp = self.clock.boottime_to_timestamp(sensor_nanos / 1000);
        // Previews are dropped while the base station isn't keeping up.
        let sent = self
            .outputs
            .previews
            .try_send(PreviewFrame {
                side: job.side,
                timestamp,
                jpeg: jpeg.into(),
            })
            .is_ok();
        self.outputs.counters.count_preview(job.side, sent);
        Ok(())
    }

    fn encode_web(&self, compressor: &mut Compressor, job: &Job) -> Result<()> {
        let buffer = job
            .request
            .buffer(&job.streams.preview)
            .expect("preview buffer attached");
        let jpeg = dma::read(buffer, |planes| half_size_jpeg(compressor, planes, job.streams.preview_size))??;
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

fn compress(
    compressor: &mut Compressor,
    buffer: &Buffer,
    (width, height): (u32, u32),
    quality: i32,
) -> Result<Vec<u8>> {
    let (width, height) = (width as usize, height as usize);
    compressor.set_quality(quality)?;
    let jpeg = dma::read(buffer, |[y_plane, u_plane, v_plane]| {
        compressor.compress_yuv_planes_to_vec(&YuvPlanesImage {
            y_plane,
            u_plane,
            v_plane,
            width,
            height,
            y_stride: width,
            u_stride: width / 2,
            v_stride: width / 2,
            subsamp: Subsamp::Sub2x2,
        })
    })??;
    Ok(jpeg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_right_camera_picks_the_frames_nearest_the_left_cameras_picks() {
        let frame_nanos = rig::frame_micros() * 1000;
        for (right_sequence_offset, right_phase_nanos) in [(0, 0), (1, 3_000_000), (3, -8_000_000), (2, 8_500_000)] {
            let mut picker = PreviewPicker::default();
            let mut left_picks = Vec::new();
            let mut right_picks = Vec::new();
            for frame in 0..200_i64 {
                let left_nanos = frame * frame_nanos;
                if picker.pick(Side::Left, frame as u32, left_nanos, rig::IDLE_PREVIEW_DECIMATION).is_some() {
                    left_picks.push(left_nanos);
                }
                let right_nanos = left_nanos + right_phase_nanos;
                let right_sequence = (frame + right_sequence_offset) as u32;
                if picker.pick(Side::Right, right_sequence, right_nanos, rig::IDLE_PREVIEW_DECIMATION).is_some() {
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

    #[test]
    fn a_request_is_answered_with_one_pair_whichever_side_comes_first() {
        let frame_nanos = rig::frame_micros() * 1000;
        for (right_phase_nanos, right_first, dropped) in [
            (3_000_000, false, None),
            (-3_000_000, true, None),
            (8_000_000, true, None),
            (-8_000_000, false, None),
            (3_000_000, false, Some(Side::Left)),
            (-3_000_000, true, Some(Side::Right)),
            (3_000_000, true, Some(Side::Left)),
        ] {
            let mut picker = PreviewPicker::default();
            let mut requested = RequestedPreview::default();
            let mut sent = Vec::new();
            let mut dropped_once = dropped;
            for frame in 0..200_i64 {
                // The first request is answered as the camera starts; the
                // second comes at frame 100.
                let request = u32::from(frame >= 100);
                // Sensor timestamps jitter a little.
                let jitter = (frame * 7_919 % 13) * 1_000;
                let left_nanos = frame * frame_nanos + jitter;
                let right_nanos = frame * frame_nanos + right_phase_nanos - jitter;
                let mut frames = [(Side::Left, left_nanos), (Side::Right, right_nanos)];
                if right_first {
                    frames.reverse();
                }
                for (side, nanos) in frames {
                    let pick = picker.pick(side, frame as u32, nanos, rig::IDLE_PREVIEW_DECIMATION);
                    if pick.is_some() && frame >= 100 && dropped_once == Some(side) {
                        dropped_once = None;
                        continue;
                    }
                    if requested.answers(request, side, nanos, pick) {
                        sent.push((frame, side, nanos));
                    }
                }
            }
            let case = format!("phase {right_phase_nanos}, right first {right_first}, dropped {dropped:?}: {sent:?}");
            let before: Vec<_> = sent.iter().filter(|(frame, ..)| *frame < 100).collect();
            let after: Vec<_> = sent.iter().filter(|(frame, ..)| *frame >= 100).collect();
            for answer in [before, after] {
                let left: Vec<_> = answer.iter().filter(|(_, side, _)| *side == Side::Left).collect();
                let right: Vec<_> = answer.iter().filter(|(_, side, _)| *side == Side::Right).collect();
                // A frame whose partner was lost goes unanswered; one more
                // pair follows.
                assert!(!left.is_empty() && !right.is_empty() && answer.len() <= 3, "{case}");
                let (last_left, last_right) = (left.last().unwrap().2, right.last().unwrap().2);
                assert!((last_left - last_right).abs() < frame_nanos / 2, "{case}");
            }
        }
    }
}
