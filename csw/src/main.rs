//! csw: the camera software running on each field's Raspberry Pi.
//!
//! Registers with the base station, streams it the previews and audio it
//! wants, records the play of each match on its field, and uploads each
//! point's recording once the point is over. Without a base station, it
//! hosts a Wi-Fi network and a web page to record from (see [`standalone`]).

mod archive;
mod audio;
mod base;
mod camera;
mod clock;
mod discovery;
mod dma;
mod hotspot;
mod pairing;
mod preview;
mod recorder;
mod setup;
mod standalone;
mod stats;
mod upload;
mod web;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use crossbeam_channel::{Sender, bounded};
use protocol::{
    DEFAULT_AUDIO_DEVICE, DEFAULT_BUFFER, DEFAULT_MARGINS, DEFAULT_PREVIEW_QUALITY,
    DEFAULT_RECORD_QUALITY, Directive, Focus, LiveMedia, Margins, Registration, Timestamp, rig,
};
use tokio::sync::{Notify, watch};
use tracing_subscriber::EnvFilter;

use crate::base::BaseStation;
use crate::clock::Clock;
use crate::recorder::{Input, Recorder};
use crate::setup::KeptSetup;
use crate::standalone::{SessionState, Standalone};
use crate::web::Web;
use crate::stats::{FrameCounters, Reporter};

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
/// Chunks of live audio (about 21 ms each) held while the preview stream
/// catches up.
const LIVE_AUDIO_BUFFER: usize = 50;
/// Half a second of live messages at the in-match rate.
const LIVE_VIDEO_BUFFER: usize = (rig::FPS / 2) as usize;
/// Previews held for the camera's web page while it catches up.
const WEB_PREVIEW_BACKLOG: usize = 4;
/// Bounds encoded frames waiting for the recorder to about one second.
const RECORDER_INPUTS: usize = 128;

#[derive(Parser)]
struct Args {
    /// Base station URL, e.g. `http://10.42.0.1:7700`. Discovered on the local
    /// network by default.
    #[arg(long, env = "CSW_BASE_URL")]
    base_url: Option<String>,
    /// Where the rig's setup is kept, and recordings until they are
    /// uploaded.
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
    let recordings_dir = recordings.clone();
    let recording = Arc::new(AtomicBool::new(false));
    let capturing_audio = Arc::new(AtomicBool::new(false));
    let uploads = Arc::new(Notify::new());
    let (inputs, inputs_rx) = bounded(RECORDER_INPUTS);
    let (margins, margins_rx) = watch::channel(DEFAULT_MARGINS);
    let (buffer, buffer_rx) = watch::channel(DEFAULT_BUFFER);
    let (open_match, open_match_rx) = watch::channel(None);
    let (upload_megabits, upload_megabits_rx) = watch::channel(None);
    let (web_previews, web_previews_rx) = watch::channel(false);
    let web_frames = tokio::sync::broadcast::Sender::new(WEB_PREVIEW_BACKLOG);
    let (base_connected, base_connected_rx) = watch::channel(false);
    let (live, live_rx) = watch::channel(LiveMedia::default());
    Recorder {
        root: recordings.clone(),
        audio: capturing_audio.clone(),
        recording: recording.clone(),
        uploads: uploads.clone(),
        margins: margins_rx,
        buffer: buffer_rx,
        open_match,
        keyframe_span: Duration::from_micros(rig::KEYFRAME_INTERVAL as u64 * rig::frame_micros() as u64),
    }
    .spawn(inputs_rx);
    let (audio_device, audio_device_rx) = watch::channel(DEFAULT_AUDIO_DEVICE.to_owned());
    let (live_audio, live_audio_rx) = tokio::sync::mpsc::channel(LIVE_AUDIO_BUFFER);
    audio::spawn(
        audio_device_rx,
        clock.clone(),
        audio::Outputs {
            recorder: inputs.clone(),
            live: live_audio,
            wanted: live_rx.clone(),
            capturing: capturing_audio.clone(),
        },
    );
    let (previews, previews_rx) = tokio::sync::mpsc::channel(LIVE_VIDEO_BUFFER);
    let record_quality = Arc::new(AtomicU8::new(DEFAULT_RECORD_QUALITY));
    let (preview_size, preview_size_rx) = watch::channel(rig::DEFAULT_PREVIEW_SIZE);
    let preview_quality = Arc::new(AtomicU8::new(DEFAULT_PREVIEW_QUALITY));
    let (focus, focus_rx) = watch::channel(None);
    let (autofocus, autofocus_rx) = watch::channel(None);
    let counters = Arc::new(FrameCounters::default());
    camera::spawn(
        clock.clone(),
        camera::Outputs {
            recording: recording.clone(),
            record_quality: record_quality.clone(),
            preview_size: preview_size_rx,
            preview_quality: preview_quality.clone(),
            live: live_rx,
            focus: focus_rx,
            autofocus,
            frames: inputs.clone(),
            previews,
            web_previews: web_previews_rx,
            web_frames: web_frames.clone(),
            counters: counters.clone(),
        },
    );
    tokio::spawn(preview::run(
        base.clone(),
        preview::Inputs {
            frames: previews_rx,
            audio: live_audio_rx,
        },
    ));
    tokio::spawn(stats::log_load());
    tokio::spawn(upload::run(
        base.clone(),
        recordings.clone(),
        uploads,
        upload_megabits_rx,
    ));
    let standalone = Arc::new(Standalone {
        root: recordings,
        data_dir: args.data_dir.clone(),
        camera: base.camera().to_owned(),
        software_id: software_id.clone(),
        calibration: calibration.clone(),
        clock: clock.clone(),
        recorder: inputs.clone(),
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

    let controlled = Controlled {
        recorder: inputs,
        audio_device,
        record_quality,
        preview_size,
        preview_quality,
        focus,
        margins,
        buffer,
        upload_megabits,
        live,
        recording,
    };
    let reporter = Reporter::new(counters, autofocus_rx, open_match_rx, capturing_audio, recordings_dir);
    let connection = Connection {
        base: &base,
        discover,
        clock: &clock,
        calibration: &calibration,
        software_id: software_id.as_deref(),
        busy,
        connected: base_connected,
    };
    connection.connect(setup.current(), true).await;
    follow_instructions(connection, setup, controlled, reporter).await
}

/// What the base station's instructions control.
struct Controlled {
    recorder: Sender<Input>,
    audio_device: watch::Sender<String>,
    record_quality: Arc<AtomicU8>,
    preview_size: watch::Sender<(u32, u32)>,
    preview_quality: Arc<AtomicU8>,
    focus: watch::Sender<Option<Focus>>,
    margins: watch::Sender<Margins>,
    buffer: watch::Sender<Duration>,
    upload_megabits: watch::Sender<Option<u32>>,
    live: watch::Sender<LiveMedia>,
    /// Set while a match is being recorded. The clock is not stepped then.
    recording: Arc<AtomicBool>,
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
/// The clock is not stepped while a match is recording, so a correction
/// cannot reorder that match's frames.
async fn follow_instructions(
    connection: Connection<'_>,
    mut setup: KeptSetup,
    controlled: Controlled,
    mut reporter: Reporter,
) -> Result<()> {
    let (base, clock) = (connection.base, connection.clock);
    let mut current = Directive::Idle;
    let mut confirmed_at = Timestamp(0);
    let mut synced = Instant::now();
    let mut lost_at: Option<Instant> = None;
    loop {
        let polled = tokio::time::Instant::now();
        let mut news = false;
        match base.instructions(&reporter.stats(&base.url())).await {
            Ok(instructions) => {
                lost_at = None;
                news = instructions.directive != current;
                if instructions.directive != current || instructions.confirmed_at != confirmed_at {
                    controlled.recorder.send(Input::Guide {
                        directive: instructions.directive.clone(),
                        confirmed_at: instructions.confirmed_at,
                    })?;
                    current = instructions.directive;
                    confirmed_at = instructions.confirmed_at;
                }
                controlled.audio_device.send_if_modified(|device| {
                    let changed = *device != instructions.audio_device;
                    *device = instructions.audio_device;
                    changed
                });
                controlled
                    .record_quality
                    .store(instructions.record_quality.clamp(1, 100), Ordering::Relaxed);
                if rig::PREVIEW_SIZES.contains(&instructions.preview_size) {
                    controlled.preview_size.send_replace(instructions.preview_size);
                }
                controlled
                    .preview_quality
                    .store(instructions.preview_quality.clamp(1, 100), Ordering::Relaxed);
                controlled.focus.send_replace(Some(instructions.focus));
                controlled.margins.send_replace(instructions.margins);
                controlled.buffer.send_replace(instructions.buffer);
                controlled.upload_megabits.send_replace(instructions.upload_megabits);
                controlled.live.send_if_modified(|live| {
                    let changed = *live != instructions.live;
                    *live = instructions.live;
                    changed
                });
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
