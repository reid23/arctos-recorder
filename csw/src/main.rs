//! csw: the camera software running on each field's Raspberry Pi.
//!
//! Registers with the base station and streams it every frame of both its
//! cameras, coded, and its microphone's audio, which the base station shows
//! live, streams, and keeps the play of each match from. Without a base
//! station, it hosts a Wi-Fi network and a web page to record from (see
//! [`standalone`]).

mod archive;
mod audio;
mod base;
mod camera;
mod clock;
mod discovery;
mod dma;
mod hotspot;
mod queue;
mod setup;
mod standalone;
mod stats;
mod stream;
mod web;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use crossbeam_channel::bounded;
use protocol::{DEFAULT_AUDIO_DEVICE, DEFAULT_BUFFER, DEFAULT_MARGINS, DEFAULT_RECORD_QUALITY, Focus, Registration, rig};
use recorder::Recorder;
use tokio::sync::{Notify, watch};
use tracing_subscriber::EnvFilter;

use crate::base::BaseStation;
use crate::clock::Clock;
use crate::queue::SendQueue;
use crate::setup::KeptSetup;
use crate::standalone::{SessionState, Standalone};
use crate::stats::{FrameCounters, Reporter};
use crate::web::Web;

const SOFTWARE_ID_FILE: &str = "/usr/share/csw/software-id";
/// The least time between polls for instructions that bring nothing new.
/// The base station holds a poll until there is news, so this only paces
/// one that answers at once.
const POLL: Duration = Duration::from_secs(1);
const RESYNC: Duration = Duration::from_secs(300);
/// How long instruction polls may fail before the camera looks for the base
/// station again. A busy Pi misses a poll or two; rediscovering on each of
/// those restarts the preview.
const REDISCOVER_AFTER: Duration = Duration::from_secs(15);
/// Previews held for the camera's web page while it catches up.
const WEB_PREVIEW_BACKLOG: usize = 4;
/// Bounds coded frames and audio waiting to be paired up and passed on to
/// about one second.
const CAPTURED_BACKLOG: usize = 128;
/// Bounds coded frames waiting for the recorder to about one second.
const RECORDER_INPUTS: usize = 128;
/// Memory left to the rest of the Pi while the recorder holds frames in
/// memory: the queues of frames, the kernel's writeback, and everything
/// else running.
const MEMORY_RESERVE: u64 = 192 << 20;

#[derive(Parser)]
struct Args {
    /// Base station URL, e.g. `http://10.42.0.1:7700`. Discovered on the local
    /// network by default.
    #[arg(long, env = "CSW_BASE_URL")]
    base_url: Option<String>,
    /// Where the rig's setup, the recordings made without a base station,
    /// and the stream the base station has yet to take are kept.
    #[arg(long, env = "CSW_DATA_DIR", default_value = "/var/lib/csw")]
    data_dir: PathBuf,
    /// The rig's calibration (a `stitching::geometry::Calibration` JSON
    /// file).
    #[arg(
        long,
        env = "CSW_CALIBRATION",
        default_value = "/etc/csw/calibration.json"
    )]
    calibration: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    // Hands each freed frame straight back to the kernel instead of keeping
    // it for reuse, so the memory the kernel reports available, which the
    // recorder sizes its window by, includes what csw no longer holds.
    // SAFETY: called before any other thread starts.
    unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 128 << 10) };

    let camera = std::fs::read_to_string("/proc/sys/kernel/hostname")?
        .trim()
        .to_owned();
    let calibration: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&args.calibration)?)?;
    let software_id = std::fs::read_to_string(SOFTWARE_ID_FILE)
        .ok()
        .map(|software_id| software_id.trim().to_owned());
    let setup = KeptSetup::load(args.data_dir.join(setup::FILE));
    let discover = args.base_url.is_none();
    let base = BaseStation::new(args.base_url.unwrap_or_default(), camera);
    let clock = Arc::new(Clock::default());
    clock.follow_system_clock();

    let recordings = args.data_dir.join("recordings");
    std::fs::create_dir_all(&recordings)?;
    let recording = Arc::new(AtomicBool::new(false));
    let streaming = Arc::new(AtomicBool::new(false));
    let capturing_audio = Arc::new(AtomicBool::new(false));
    let queue = Arc::new(SendQueue::open(args.data_dir.join("queue"))?);
    let (recorder_inputs, recorder_inputs_rx) = bounded(RECORDER_INPUTS);
    let (captured, captured_rx) = bounded(CAPTURED_BACKLOG);
    let (web_previews, web_previews_rx) = watch::channel(false);
    let web_frames = tokio::sync::broadcast::Sender::new(WEB_PREVIEW_BACKLOG);
    let (base_connected, base_connected_rx) = watch::channel(false);
    Recorder {
        root: recordings.clone(),
        audio: capturing_audio.clone(),
        recording: recording.clone(),
        finished: Arc::new(Notify::new()),
        margins: watch::channel(DEFAULT_MARGINS).1,
        buffer: watch::channel(DEFAULT_BUFFER).1,
        open_match: watch::channel(None).0,
        keyframe_span: Duration::from_micros(rig::KEYFRAME_INTERVAL as u64 * rig::frame_micros() as u64),
        // Frames may take what the Pi can spare beyond the reserve.
        memory_budget: Box::new(|held| {
            stats::available_memory().map_or(u64::MAX, |available| (held + available).saturating_sub(MEMORY_RESERVE))
        }),
    }
    .spawn(recorder_inputs_rx);
    stream::spawn_dispatch(captured_rx, recorder_inputs.clone(), recording.clone(), streaming.clone(), queue.clone());
    let (audio_device, audio_device_rx) = watch::channel(DEFAULT_AUDIO_DEVICE.to_owned());
    audio::spawn(
        audio_device_rx,
        clock.clone(),
        audio::Outputs { captured: captured.clone(), capturing: capturing_audio.clone() },
    );
    let record_quality = Arc::new(AtomicU8::new(DEFAULT_RECORD_QUALITY));
    let (focus, focus_rx) = watch::channel(None);
    let (autofocus, autofocus_rx) = watch::channel(None);
    let counters = Arc::new(FrameCounters::default());
    camera::spawn(
        clock.clone(),
        camera::Outputs {
            recording: recording.clone(),
            streaming: streaming.clone(),
            record_quality: record_quality.clone(),
            focus: focus_rx,
            autofocus,
            frames: captured,
            web_previews: web_previews_rx,
            web_frames: web_frames.clone(),
            counters: counters.clone(),
        },
    );
    tokio::spawn(stream::send(base.clone(), queue.clone()));
    tokio::spawn(stats::log_load());
    let standalone = Arc::new(Standalone {
        root: recordings.clone(),
        data_dir: args.data_dir.clone(),
        camera: base.camera().to_owned(),
        software_id: software_id.clone(),
        calibration: calibration.clone(),
        clock: clock.clone(),
        recorder: recorder_inputs,
        recording: recording.clone(),
        base_connected: base_connected_rx.clone(),
        busy: watch::Sender::new(false),
        open: Mutex::default(),
        interrupted: Mutex::default(),
        last_reading: Mutex::default(),
    });
    let newest = standalone.sessions().ok().and_then(|sessions| sessions.into_iter().next());
    *standalone.interrupted.lock().unwrap() = newest.filter(|session| session.state == SessionState::Interrupted);
    let busy = standalone.busy.subscribe();
    tokio::spawn(hotspot::run(base.camera().to_owned(), base_connected_rx, busy.clone()));
    let web = Arc::new(Web::new(standalone, web_previews, web_frames));
    tokio::spawn(async move {
        if let Err(e) = web.serve().await {
            tracing::error!("serving the camera's page: {e:#}");
        }
    });
    let contacted = Arc::new(Mutex::new(None));
    tokio::spawn(follow_contact(contacted.clone(), busy.clone(), streaming));
    let controlled = Controlled {
        audio_device,
        record_quality,
        focus,
        recording,
    };
    let reporter = Reporter::new(counters, autofocus_rx, queue, capturing_audio, recordings);
    let connection = Connection {
        base: &base,
        discover,
        clock: &clock,
        calibration: &calibration,
        software_id: software_id.as_deref(),
        busy,
        connected: base_connected,
        contacted,
    };
    connection.connect(setup.current(), true).await;
    follow_instructions(connection, setup, controlled, reporter).await
}

/// What the base station's instructions control.
struct Controlled {
    audio_device: watch::Sender<String>,
    record_quality: Arc<AtomicU8>,
    focus: watch::Sender<Option<Focus>>,
    /// Set while a session is recorded without a base station. The clock is
    /// not stepped then.
    recording: Arc<AtomicBool>,
}

/// Streams to the base station while it has been heard from within
/// [`queue::RETENTION`], unless a session recorded without one is open:
/// what the camera codes while the base station is away waits for it to
/// come back, as long as it could still be used.
async fn follow_contact(contacted: Arc<Mutex<Option<Instant>>>, mut busy: watch::Receiver<bool>, streaming: Arc<AtomicBool>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    loop {
        let recent = contacted.lock().unwrap().is_some_and(|at: Instant| at.elapsed() < queue::RETENTION);
        let streams = recent && !*busy.borrow_and_update();
        if streaming.swap(streams, Ordering::Relaxed) != streams {
            tracing::info!("{} streaming to the base station", if streams { "started" } else { "stopped" });
        }
        tokio::select! {
            _ = ticker.tick() => {}
            _ = busy.changed() => {}
        }
    }
}

/// How the camera reaches the base station.
struct Connection<'a> {
    base: &'a BaseStation,
    discover: bool,
    clock: &'a Clock,
    calibration: &'a serde_json::Value,
    software_id: Option<&'a str>,
    /// Set while a session recorded without a base station is open, which
    /// keeps the camera from connecting.
    busy: watch::Receiver<bool>,
    connected: watch::Sender<bool>,
    /// When the base station last answered.
    contacted: Arc<Mutex<Option<Instant>>>,
}

impl Connection<'_> {
    /// Syncs clocks and registers, retrying until the base station is
    /// reachable and no session recorded without one is open.
    async fn connect(&self, setup: Option<&serde_json::Value>, sync_clock: bool) {
        let Connection { base, discover, clock, calibration, software_id, .. } = *self;
        self.connected.send_replace(false);
        let mut busy = self.busy.clone();
        loop {
            if *busy.borrow_and_update() {
                tracing::info!("waiting for the recording made without a base station to stop");
                while *busy.borrow_and_update() {
                    if busy.changed().await.is_err() {
                        return;
                    }
                }
            }
            let attempt = async {
                if discover {
                    base.set_url(discovery::base_station_url().await?);
                }
                if sync_clock {
                    base.sync_clock(clock).await?;
                }
                anyhow::ensure!(!*self.busy.borrow(), "a recording made without a base station started");
                base.register(&Registration {
                    software_id: software_id.map(str::to_owned),
                    calibration: calibration.clone(),
                    setup: setup.cloned(),
                    audio_devices: audio::devices(),
                })
                .await
            };
            match attempt.await {
                Ok(()) => {
                    tracing::info!(
                        "registered with the base station at {} as {}",
                        base.url(),
                        base.camera()
                    );
                    self.connected.send_replace(true);
                    *self.contacted.lock().unwrap() = Some(Instant::now());
                    return;
                }
                Err(e) => {
                    tracing::warn!("waiting for the base station: {e:#}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    }
}

/// Polls the base station for what to do, telling it how the camera is
/// doing, forwards changes to what the instructions control, and keeps the
/// rig's setup they carry. A failed poll keeps the last instructions and
/// retries; the base station is only rediscovered once it has stayed silent.
async fn follow_instructions(
    connection: Connection<'_>,
    mut setup: KeptSetup,
    controlled: Controlled,
    mut reporter: Reporter,
) -> Result<()> {
    let (base, clock) = (connection.base, connection.clock);
    let mut synced = Instant::now();
    let mut lost_at: Option<Instant> = None;
    loop {
        let polled = tokio::time::Instant::now();
        let mut news = false;
        match base.instructions(&reporter.stats(&base.url())).await {
            Ok(instructions) => {
                lost_at = None;
                *connection.contacted.lock().unwrap() = Some(Instant::now());
                news |= controlled.audio_device.send_if_modified(|device| {
                    let changed = *device != instructions.audio_device;
                    *device = instructions.audio_device;
                    changed
                });
                controlled
                    .record_quality
                    .store(instructions.record_quality.clamp(1, 100), Ordering::Relaxed);
                news |= controlled.focus.send_replace(Some(instructions.focus)) != Some(instructions.focus);
                if let Err(e) = setup.keep(instructions.setup) {
                    tracing::warn!("keeping the rig's setup: {e:#}");
                }
            }
            Err(error) => {
                tracing::warn!("instruction poll failed: {error:#}");
                let lost = lost_at.get_or_insert_with(Instant::now);
                if lost.elapsed() >= REDISCOVER_AFTER {
                    tracing::warn!(
                        "the base station has not answered for {}s; reconnecting",
                        REDISCOVER_AFTER.as_secs()
                    );
                    let recording = controlled.recording.load(Ordering::Relaxed);
                    connection.connect(setup.current(), !recording).await;
                    lost_at = None;
                    if !recording {
                        synced = Instant::now();
                    }
                }
            }
        }
        if !news {
            tokio::time::sleep_until(polled + POLL).await;
        }
        if synced.elapsed() > RESYNC && !controlled.recording.load(Ordering::Relaxed) {
            if let Err(error) = base.sync_clock(clock).await {
                tracing::warn!("clock sync failed: {error:#}");
            }
            synced = Instant::now();
        }
    }
}
