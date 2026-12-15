//! State shared between the backend services and the UI.
//!
//! Everything the UI displays lives in a `watch` channel so components can
//! subscribe to changes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use arctos::{Arctos, ClockOffset, timestamp};
use bytes::Bytes;
use chrono::Utc;
use protocol::{
    AudioDevice, AutofocusOutcome, CameraStats, DEFAULT_PREVIEW_QUALITY, Directive, Focus,
    Instructions, LiveMedia, MatchManifest, Side, Timestamp, rig,
};
use stitching::JobStatus;
use stitching::browser::Chromium;
use stitching::geometry::{Calibration, StitchConfig};
use stitching::recording::{RECORDING_FILE, Recording, RecordingKey};
use tokio::sync::{broadcast, mpsc, watch};

use crate::account::{ACCOUNT_FILE, Account};
use crate::camera_port::CameraPort;
use crate::jobs::{Job, Order};
use crate::performance::{CameraUsage, FrameHistory, FrameLoss, Performance, PointDelays};
use crate::settings::{RigSetup, Settings};
use crate::upload_budget::{self, LiveTraffic};
use crate::{live, network, restream};

/// A camera is shown as offline when it hasn't polled in this long. Encoding
/// a match can make a poll take a couple of seconds, so this waits out a few
/// of those before the preview is taken down.
const ONLINE_TIMEOUT: Duration = Duration::from_secs(10);
/// Share of a camera's frames dropped over the loss window above which it
/// is logged.
const DROPPING: f64 = 0.01;
/// In degrees Celsius; Raspberry Pis slow down from 80.
const HOT: f64 = 75.0;
/// Share of a camera's disk free below which it is logged.
const LOW_DISK: f64 = 0.1;
/// Chunks of audio (about 21 ms each) kept for listeners that fall behind.
const AUDIO_BACKLOG: usize = 64;

pub struct Hub {
    pub paths: Paths,
    pub arctos: Arctos,
    pub chromium: Chromium,
    pub account: Arc<Account>,
    pub settings: watch::Sender<Settings>,
    /// The fields of the configured tournament, or why they couldn't be fetched.
    pub arctos_fields: watch::Sender<Result<Vec<String>, String>>,
    /// By camera id.
    pub cameras: watch::Sender<BTreeMap<String, CameraStatus>>,
    /// By field name; only fields that a camera is assigned to.
    pub fields: watch::Sender<BTreeMap<String, FieldStatus>>,
    pub jobs: watch::Sender<Vec<Job>>,
    /// Cameras being calibrated, whose previews are stitched here even when
    /// stitching in the cloud.
    pub calibrating: watch::Sender<BTreeSet<String>>,
    /// Cameras whose microphones are being tested, which stream their audio
    /// meanwhile.
    pub mic_tests: watch::Sender<BTreeSet<String>>,
    /// How many times each camera has been asked for a preview (see
    /// [`LiveMedia::preview_requests`]).
    preview_requests: watch::Sender<HashMap<String, u32>>,
    pub performance: watch::Sender<Performance>,
    pub network: Arc<crate::network::Network>,
    pub network_usage: watch::Sender<crate::network::Usage>,
    /// Arctos's clock relative to this one, which points are stamped with;
    /// taken as the same until measured.
    pub arctos_clock: watch::Sender<ClockOffset>,
    /// Matches cameras are recording though nothing tells them to, such as
    /// one whose end the base station missed, by camera. They record until
    /// stopped.
    pub stray_recordings: watch::Sender<BTreeMap<String, String>>,
    pub expected_camera_software_id: Option<String>,
    /// Only kept on Linux.
    pub camera_port: watch::Sender<CameraPort>,
    links: Mutex<HashMap<String, Arc<CameraLink>>>,
    last_seen: Mutex<HashMap<String, Instant>>,
    /// The frame counts each camera reported lately.
    frame_histories: Mutex<HashMap<String, FrameHistory>>,
    /// What has been logged about each camera, so only changes are.
    camera_alerts: Mutex<HashMap<String, CameraAlerts>>,
    point_delays: Mutex<HashMap<String, PointDelays>>,
    /// Display names of matches seen on the scoreboard, by match id.
    match_titles: Mutex<HashMap<String, String>>,
    /// Recordings arriving from the cameras.
    receiving: Mutex<HashMap<RecordingKey, Transfer>>,
    /// Matches the operator has asked to stop recording.
    finish_requests: Mutex<BTreeSet<String>>,
    /// The match the operator stopped on each camera, which it isn't told
    /// to record again until it records another.
    stopped: watch::Sender<HashMap<String, String>>,
    /// The directive and live media each camera was last given.
    told: Mutex<HashMap<String, (Directive, LiveMedia)>>,
    job_queue: mpsc::UnboundedSender<Order>,
}

/// See [`Hub::instruction_changes`].
pub struct InstructionChanges {
    settings: watch::Receiver<Settings>,
    fields: watch::Receiver<BTreeMap<String, FieldStatus>>,
    stopped: watch::Receiver<HashMap<String, String>>,
    calibrating: watch::Receiver<BTreeSet<String>>,
    mic_tests: watch::Receiver<BTreeSet<String>>,
    preview_requests: watch::Receiver<HashMap<String, u32>>,
}

impl InstructionChanges {
    pub async fn changed(&mut self) {
        tokio::select! {
            _ = self.settings.changed() => {}
            _ = self.fields.changed() => {}
            _ = self.stopped.changed() => {}
            _ = self.calibrating.changed() => {}
            _ = self.mic_tests.changed() => {}
            _ = self.preview_requests.changed() => {}
        }
    }
}

/// How much of a recording has arrived.
struct Transfer {
    received: u64,
    total: u64,
}

impl Transfer {
    fn percent(&self) -> u64 {
        (self.received * 100).checked_div(self.total).unwrap_or(100)
    }
}

pub struct Paths {
    root: PathBuf,
    recordings: PathBuf,
}

impl Paths {
    pub fn new(root: PathBuf, recordings: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&root).context("creating the data directory")?;
        std::fs::create_dir_all(&recordings).context("creating the recordings folder")?;
        Ok(Paths { root, recordings })
    }

    pub fn settings(&self) -> PathBuf {
        self.root.join("settings.json")
    }

    pub fn account(&self) -> PathBuf {
        self.root.join(ACCOUNT_FILE)
    }

    pub fn recordings(&self) -> PathBuf {
        self.recordings.clone()
    }

    /// Where Chromium is downloaded to when no browser is installed.
    pub fn chromium(&self) -> PathBuf {
        self.root.join("chromium")
    }

    /// Where the calibration window keeps a camera's lens pictures and last
    /// alignment between sessions.
    pub fn calibration(&self, camera: &str) -> PathBuf {
        self.root.join("calibration").join(camera)
    }

    pub fn recording(&self, key: &RecordingKey) -> PathBuf {
        self.recordings().join(&key.match_id).join(&key.camera)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CameraStatus {
    pub address: IpAddr,
    pub software_id: Option<String>,
    /// Whether it has polled for its instructions recently.
    pub online: bool,
    /// Whether it is capturing its microphone, as it last said.
    pub capturing_audio: bool,
    pub audio_devices: Vec<AudioDevice>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FieldStatus {
    pub directive: Directive,
    /// When the directive was confirmed. See [`protocol::Instructions::confirmed_at`].
    pub confirmed_at: Timestamp,
    pub match_title: Option<String>,
    /// Set while Arctos can't be reached; the last directive stays in effect.
    pub error: Option<String>,
}

/// Live media of a registered camera.
pub struct CameraLink {
    /// How the camera's footage is stitched now: the camera's calibration
    /// with the user's settings (see
    /// [`RigSetup::stitch_config`](crate::settings::RigSetup::stitch_config)).
    pub stitch: watch::Sender<Arc<StitchConfig>>,
    /// The calibration the camera sent when it registered.
    pub reported_calibration: watch::Sender<Calibration>,
    /// Latest preview of each camera, indexed by [`protocol::Side::index`].
    pub previews: [watch::Sender<Option<Bytes>>; 2],
    /// Timestamped stereo previews for live stitching.
    pub live: broadcast::Sender<StereoPreview>,
    /// Latest stitched preview JPEG.
    pub panorama: watch::Sender<Option<Bytes>>,
    /// The microphone's audio as it arrives, as in [`protocol::AUDIO_FILE`].
    pub audio: broadcast::Sender<Bytes>,
    pub autofocus: watch::Sender<AutofocusState>,
    /// What the live previews and audio take of the network, which the
    /// camera's uploads leave them (see [`upload_budget`]).
    pub live_traffic: LiveTraffic,
}

#[derive(Clone, Debug)]
pub struct StereoPreview {
    pub jpegs: [Bytes; 2],
}

/// Where autofocusing a camera's lenses is up to.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum AutofocusState {
    #[default]
    Idle,
    /// Asked for at this time; waiting for the camera.
    Requested(Timestamp),
    /// Some lens found nothing to focus on.
    Failed(AutofocusOutcome),
}

impl AutofocusState {
    /// Takes in what the camera reports, returning where its lenses were
    /// focused if that answers the request.
    fn answer(&mut self, outcome: AutofocusOutcome) -> Option<[f32; 2]> {
        if *self != AutofocusState::Requested(outcome.requested) {
            return None;
        }
        match outcome.lens_positions {
            [Some(left), Some(right)] => {
                *self = AutofocusState::Idle;
                Some([left, right])
            }
            _ => {
                *self = AutofocusState::Failed(outcome);
                None
            }
        }
    }

    /// Where to have the camera focus, given where its lenses are held;
    /// `None` if they never were and no autofocus was asked for.
    fn focus(&self, lens_positions: Option<[f32; 2]>) -> Option<Focus> {
        match (*self, lens_positions) {
            (AutofocusState::Requested(requested), _) => Some(Focus::Auto { requested }),
            (_, Some(lens_positions)) => Some(Focus::Fixed { lens_positions }),
            (AutofocusState::Failed(outcome), None) => Some(Focus::Auto {
                requested: outcome.requested,
            }),
            (AutofocusState::Idle, None) => None,
        }
    }
}

impl Hub {
    pub fn new(
        paths: Paths,
        arctos: Arctos,
        account: Account,
        settings: Settings,
        job_queue: mpsc::UnboundedSender<Order>,
    ) -> Self {
        let expected_camera_software_id = std::env::current_exe()
            .ok()
            .and_then(|executable| {
                std::fs::read_to_string(executable.parent()?.join("camera-software-id")).ok()
            })
            .map(|software_id| software_id.trim().to_owned());
        Hub {
            chromium: Chromium::installed_or_downloaded_into(paths.chromium()),
            paths,
            arctos,
            account: Arc::new(account),
            settings: watch::Sender::new(settings),
            arctos_fields: watch::Sender::new(Ok(Vec::new())),
            cameras: watch::Sender::default(),
            fields: watch::Sender::default(),
            jobs: watch::Sender::default(),
            calibrating: watch::Sender::default(),
            mic_tests: watch::Sender::default(),
            preview_requests: watch::Sender::default(),
            performance: watch::Sender::default(),
            network: Arc::default(),
            network_usage: watch::Sender::new(crate::network::Usage::measuring()),
            stray_recordings: watch::Sender::default(),
            arctos_clock: watch::Sender::new(ClockOffset {
                micros: 0,
                round_trip: Duration::ZERO,
            }),
            expected_camera_software_id,
            camera_port: watch::Sender::default(),
            links: Mutex::default(),
            last_seen: Mutex::default(),
            frame_histories: Mutex::default(),
            camera_alerts: Mutex::default(),
            point_delays: Mutex::default(),
            match_titles: Mutex::default(),
            receiving: Mutex::default(),
            finish_requests: Mutex::default(),
            stopped: watch::Sender::default(),
            told: Mutex::default(),
            job_queue,
        }
    }

    pub fn update_settings(&self, update: impl FnOnce(&mut Settings)) {
        let mut changes = Vec::new();
        let changed = self.settings.send_if_modified(|settings| {
            let before = settings.clone();
            update(settings);
            changes = before.changes_to(settings);
            *settings != before
        });
        if !changes.is_empty() {
            tracing::info!("settings changed: {}", changes.join("; "));
        }
        if changed && let Err(e) = self.settings.borrow().save(&self.paths.settings()) {
            tracing::error!("saving settings: {e:#}");
        }
    }

    /// Records a (re)connecting camera, starting its live pipeline the first
    /// time it is seen. The setup the camera keeps, if any, replaces this
    /// computer's copy.
    pub fn register(
        self: &Arc<Self>,
        camera: &str,
        address: IpAddr,
        software_id: Option<String>,
        calibration: Calibration,
        setup: Option<RigSetup>,
        audio_devices: Vec<AudioDevice>,
    ) {
        if let Some(setup) = setup {
            self.update_settings(|settings| settings.cameras.entry(camera.to_owned()).or_default().setup = setup);
        }
        let mut links = self.links.lock().unwrap();
        match links.get(camera) {
            Some(link) => {
                link.reported_calibration.send_if_modified(|reported| {
                    let changed = *reported != calibration;
                    *reported = calibration;
                    changed
                });
            }
            None => {
                let stitch = self.stitch_config(camera, &calibration);
                let link = Arc::new(CameraLink {
                    stitch: watch::Sender::new(Arc::new(stitch)),
                    reported_calibration: watch::Sender::new(calibration),
                    previews: Default::default(),
                    live: broadcast::channel(
                        (protocol::rig::FPS / protocol::rig::RECORD_PREVIEW_DECIMATION / 2) as usize,
                    )
                    .0,
                    panorama: watch::Sender::new(None),
                    audio: broadcast::channel(AUDIO_BACKLOG).0,
                    autofocus: watch::Sender::default(),
                    live_traffic: LiveTraffic::default(),
                });
                live::spawn(self.clone(), camera.to_owned(), link.clone());
                tokio::spawn(restream::run(self.clone(), camera.to_owned(), link.clone()));
                tokio::spawn(follow_stitch_config(
                    self.clone(),
                    camera.to_owned(),
                    link.clone(),
                ));
                links.insert(camera.to_owned(), link);
            }
        }
        drop(links);
        self.last_seen
            .lock()
            .unwrap()
            .insert(camera.to_owned(), Instant::now());
        self.cameras.send_modify(|cameras| {
            let capturing_audio = cameras.get(camera).is_some_and(|c| c.capturing_audio);
            cameras.insert(
                camera.to_owned(),
                CameraStatus {
                    address,
                    software_id,
                    online: true,
                    capturing_audio,
                    audio_devices,
                },
            );
        });
        // For a fresh preview of a camera that may have moved.
        self.request_preview(camera);
        tracing::info!("camera {camera} registered from {address}");
    }

    /// How to stitch `camera`'s footage given the calibration it sends.
    fn stitch_config(&self, camera: &str, reported: &Calibration) -> StitchConfig {
        self.settings
            .borrow()
            .cameras
            .get(camera)
            .map(|camera| camera.setup.clone())
            .unwrap_or_default()
            .stitch_config(reported)
    }

    /// Keeps [`CameraStatus::online`] up to date.
    pub async fn track_presence(self: Arc<Self>) {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        loop {
            ticker.tick().await;
            let last_seen = self.last_seen.lock().unwrap().clone();
            self.cameras.send_if_modified(|cameras| {
                let mut changed = false;
                for (camera, status) in cameras.iter_mut() {
                    let online = last_seen[camera].elapsed() < ONLINE_TIMEOUT;
                    if status.online != online {
                        if online {
                            tracing::info!("camera {camera} is online");
                        } else {
                            tracing::warn!("camera {camera} has gone quiet; it last polled {:.0} s ago", last_seen[camera].elapsed().as_secs_f64());
                        }
                    }
                    changed |= status.online != online;
                    status.online = online;
                }
                changed
            });
        }
    }

    pub fn link(&self, camera: &str) -> Option<Arc<CameraLink>> {
        self.links.lock().unwrap().get(camera).cloned()
    }

    /// Has `camera` autofocus its lenses, once it isn't recording.
    pub fn autofocus(&self, camera: &str) {
        if let Some(link) = self.link(camera) {
            link.autofocus.send_replace(AutofocusState::Requested(timestamp(Utc::now())));
        }
    }

    /// Takes in how `camera` is doing and says what it should be doing;
    /// `None` if it hasn't registered.
    pub fn instructions(&self, camera: &str, stats: &CameraStats) -> Result<Option<Instructions>> {
        let now = Instant::now();
        let Some(link) = self.link(camera) else {
            return Ok(None);
        };
        self.last_seen.lock().unwrap().insert(camera.to_owned(), now);
        self.cameras.send_if_modified(|cameras| {
            let Some(status) = cameras.get_mut(camera) else {
                return false;
            };
            if status.capturing_audio == stats.capturing_audio {
                return false;
            }
            if stats.capturing_audio {
                tracing::info!("{camera} is capturing its microphone");
            } else {
                tracing::warn!("{camera} isn't capturing its microphone");
            }
            status.capturing_audio = stats.capturing_audio;
            true
        });
        if let Some(link) = stats.link {
            self.network.note_link(camera, link);
        }
        if let Some(outcome) = stats.autofocus {
            let mut focused = None;
            link.autofocus.send_if_modified(|state| {
                let before = *state;
                focused = state.answer(outcome);
                *state != before
            });
            if let Some(lens_positions) = focused {
                self.update_settings(|settings| {
                    settings.cameras.entry(camera.to_owned()).or_default().setup.lens_positions = Some(lens_positions);
                });
            }
        }
        let settings = self.settings.borrow();
        let lens_positions = settings.cameras.get(camera).and_then(|c| c.setup.lens_positions);
        let focus = link.autofocus.borrow().focus(lens_positions);
        let focus = focus.unwrap_or_else(|| {
            let requested = timestamp(Utc::now());
            link.autofocus.send_replace(AutofocusState::Requested(requested));
            Focus::Auto { requested }
        });
        let mut losses = self
            .frame_histories
            .lock()
            .unwrap()
            .entry(camera.to_owned())
            .or_default()
            .add(now, stats.frames);
        if settings.swaps_sides(camera) {
            losses.reverse();
        }
        // A camera streaming only records nothing.
        let field = settings.cameras.get(camera).filter(|c| !c.stream_only).and_then(|c| c.field.as_ref());
        let setup = settings.cameras.get(camera).map(|c| c.setup.clone()).unwrap_or_default();
        let fields = self.fields.borrow();
        let field_status = field.and_then(|field| fields.get(field));
        let directive = self.camera_directive(
            camera,
            field_status.map_or(Directive::Idle, |status| status.directive.clone()),
            stats.recording.as_deref(),
        );
        let live = self.live_media(camera, &settings);
        self.told.lock().unwrap().insert(camera.to_owned(), (directive.clone(), live));
        self.log_camera_changes(camera, &directive, stats, &losses);
        let point_delay = {
            let mut point_delays = self.point_delays.lock().unwrap();
            let delays = point_delays.entry(camera.to_owned()).or_default();
            for (point, delay) in delays.tell(&directive, timestamp(Utc::now())) {
                tracing::info!(
                    "{camera} heard of point {point} {:.2} s after it started",
                    delay.as_secs_f64()
                );
            }
            delays.typical()
        };
        self.performance.send_modify(|performance| {
            performance
                .cameras
                .insert(camera.to_owned(), CameraUsage::new(stats, losses, point_delay));
        });
        let confirmed_at = if matches!(directive, Directive::Stop { .. }) {
            timestamp(Utc::now())
        } else {
            field_status.map_or(Timestamp(0), |status| status.confirmed_at)
        };
        let others_live: Vec<f64> = self
            .links
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name.as_str() != camera)
            .filter_map(|(_, other)| other.live_traffic.megabits())
            .collect();
        let upload_megabits = upload_budget::megabits(
            stats.link.and_then(|link| link.megabits),
            link.live_traffic.megabits().unwrap_or(0.0),
            self.camera_port.borrow().chosen.as_deref().and_then(network::link_megabits),
            &others_live,
        );
        Ok(Some(Instructions {
            directive,
            confirmed_at,
            audio_device: settings.audio_device(camera).to_owned(),
            record_quality: settings.recording.camera_quality,
            preview_size: rig::DEFAULT_PREVIEW_SIZE,
            preview_quality: settings.live.camera_quality.min(DEFAULT_PREVIEW_QUALITY),
            focus,
            margins: settings.recording.margins,
            buffer: settings.recording.buffer,
            upload_megabits,
            live,
            setup: serde_json::to_value(setup)?,
        }))
    }

    fn log_camera_changes(&self, camera: &str, directive: &Directive, stats: &CameraStats, losses: &[FrameLoss; 2]) {
        let mut alerts = self.camera_alerts.lock().unwrap();
        let alerts = alerts.entry(camera.to_owned()).or_default();
        let told = match directive {
            Directive::Idle => "idle".to_owned(),
            Directive::Record { match_id, .. } => format!("record {match_id}"),
            Directive::Finalize { match_id, .. } => format!("finish {match_id}"),
            Directive::Stop { match_id } => format!("stop {match_id}"),
        };
        if alerts.told.as_ref() != Some(&told) {
            tracing::info!("telling {camera} to {told}");
            alerts.told = Some(told);
        }
        for (side, loss) in Side::BOTH.into_iter().zip(losses) {
            let dropping = loss.dropped.is_some_and(|share| share > DROPPING);
            if dropping != alerts.dropping[side.index()] {
                match loss.dropped.filter(|_| dropping) {
                    Some(share) => tracing::warn!("{camera}'s {side:?} camera is dropping {:.1}% of its frames", share * 100.0),
                    None => tracing::info!("{camera}'s {side:?} camera has stopped dropping frames"),
                }
                alerts.dropping[side.index()] = dropping;
            }
        }
        let hot = stats.temperature.is_some_and(|temperature| temperature >= HOT);
        if hot != alerts.hot {
            match stats.temperature.filter(|_| hot) {
                Some(temperature) => tracing::warn!("{camera} is at {temperature:.0} °C"),
                None => tracing::info!("{camera} has cooled down"),
            }
            alerts.hot = hot;
        }
        let low_disk = stats
            .disk
            .is_some_and(|disk| disk.total > 0 && ((disk.total - disk.used) as f64) < LOW_DISK * disk.total as f64);
        if low_disk != alerts.low_disk {
            match stats.disk.filter(|_| low_disk) {
                Some(disk) => tracing::warn!(
                    "{camera}'s disk is nearly full: {:.1} GB free",
                    (disk.total - disk.used) as f64 / 1e9
                ),
                None => tracing::info!("{camera}'s disk has room again"),
            }
            alerts.low_disk = low_disk;
        }
    }

    /// What `camera` is told to do: its field's `directive`, except about a
    /// match the operator stopped on it. Notes whether it is `recording` a
    /// match it isn't told about.
    fn camera_directive(&self, camera: &str, directive: Directive, recording: Option<&str>) -> Directive {
        self.stopped.send_if_modified(|stopped| {
            let moved_on = stopped
                .get(camera)
                .is_some_and(|stopped_match| recording.is_some_and(|recording| recording != stopped_match));
            if moved_on {
                stopped.remove(camera);
            }
            moved_on
        });
        let directive = self.stopped_directive(camera, directive, recording);
        let stray = recording.filter(|recording| directive.match_id() != Some(*recording));
        self.stray_recordings.send_if_modified(|strays| {
            let before = strays.get(camera).cloned();
            match stray {
                Some(stray) => strays.insert(camera.to_owned(), stray.to_owned()),
                None => strays.remove(camera),
            };
            let changed = strays.get(camera) != before.as_ref();
            if changed && let Some(stray) = stray {
                tracing::warn!("{camera} is recording {stray}, which its field isn't; it records until stopped");
            }
            changed
        });
        directive
    }

    /// `directive`, unless it is about the match the operator stopped on
    /// `camera`: then the camera is told to stop it while `recording` it,
    /// and otherwise not to record it.
    fn stopped_directive(&self, camera: &str, directive: Directive, recording: Option<&str>) -> Directive {
        match self.stopped.borrow().get(camera) {
            Some(stopped_match) if recording == Some(stopped_match.as_str()) => Directive::Stop {
                match_id: stopped_match.clone(),
            },
            Some(stopped_match) if directive.match_id() == Some(stopped_match.as_str()) => Directive::Idle,
            _ => directive,
        }
    }

    /// Whether `camera`, `recording` what it says, has a different directive
    /// coming than it was last given.
    pub fn has_news_for(&self, camera: &str, recording: Option<&str>) -> bool {
        let field_directive = {
            let settings = self.settings.borrow();
            let fields = self.fields.borrow();
            settings
                .cameras
                .get(camera)
                .filter(|camera| !camera.stream_only)
                .and_then(|camera| camera.field.as_ref())
                .and_then(|field| fields.get(field))
                .map_or(Directive::Idle, |status| status.directive.clone())
        };
        let directive = self.stopped_directive(camera, field_directive, recording);
        let live = self.live_media(camera, &self.settings.borrow());
        self.told.lock().unwrap().get(camera) != Some(&(directive, live))
    }

    /// What `camera` should stream: everything while it live streams (every
    /// frame while it streams only), previews while it is calibrated, audio
    /// while its microphone is tested, and otherwise only the previews asked
    /// for.
    fn live_media(&self, camera: &str, settings: &Settings) -> LiveMedia {
        let streaming = settings.streams_live(camera);
        LiveMedia {
            previews: streaming || self.calibrating.borrow().contains(camera),
            full_rate: settings.stream_only(camera),
            preview_requests: self.preview_requests.borrow().get(camera).copied().unwrap_or_default(),
            audio: streaming || self.mic_tests.borrow().contains(camera),
        }
    }

    /// Has `camera` send a preview, if it isn't streaming them.
    pub fn request_preview(&self, camera: &str) {
        self.preview_requests.send_modify(|requests| {
            let count = requests.entry(camera.to_owned()).or_default();
            *count = count.wrapping_add(1);
        });
    }

    /// Changes that can give a camera new instructions to wait for.
    pub fn instruction_changes(&self) -> InstructionChanges {
        InstructionChanges {
            settings: self.settings.subscribe(),
            fields: self.fields.subscribe(),
            stopped: self.stopped.subscribe(),
            calibrating: self.calibrating.subscribe(),
            mic_tests: self.mic_tests.subscribe(),
            preview_requests: self.preview_requests.subscribe(),
        }
    }

    /// Stops `camera` recording `match_id` on its next poll, keeping the
    /// points it knows of, and keeps it from recording that match again.
    pub fn stop_recording(&self, camera: &str, match_id: &str) {
        tracing::info!("the operator stopped {camera} recording {match_id}");
        self.stopped.send_modify(|stopped| {
            stopped.insert(camera.to_owned(), match_id.to_owned());
        });
    }

    /// Ends the recording of `match_id` on the next poll of its field. Arctos
    /// is left as it is; this is the operator's own confirmation that the
    /// match is over.
    pub fn finish_recording(&self, match_id: &str) {
        tracing::info!("the operator finished the recording of {match_id}");
        self.finish_requests.lock().unwrap().insert(match_id.to_owned());
    }

    pub(crate) fn take_finish_requests(&self) -> BTreeSet<String> {
        std::mem::take(&mut *self.finish_requests.lock().unwrap())
    }

    pub fn remember_match_title(&self, match_id: &str, title: String) {
        self.match_titles
            .lock()
            .unwrap()
            .insert(match_id.to_owned(), title);
    }

    /// A match's display name; its id if it wasn't seen on the scoreboard.
    pub fn match_title(&self, match_id: &str) -> String {
        self.match_titles
            .lock()
            .unwrap()
            .get(match_id)
            .cloned()
            .unwrap_or_else(|| match_id.to_owned())
    }

    /// Shows a recording a camera is sending, `bytes` long in all, as a job.
    /// A later call for the same recording raises the total as more of the
    /// match is finished.
    pub fn start_receiving(&self, key: RecordingKey, bytes: u64) {
        if self.paths.recording(&key).join(RECORDING_FILE).exists() {
            // The camera didn't hear our acknowledgement and sends it again.
            return;
        }
        let updated = {
            let mut receiving = self.receiving.lock().unwrap();
            if let Some(transfer) = receiving.get_mut(&key) {
                transfer.total = transfer.total.max(bytes);
                Some(transfer.percent())
            } else {
                receiving.insert(
                    key.clone(),
                    Transfer {
                        received: 0,
                        total: bytes,
                    },
                );
                None
            }
        };
        match updated {
            Some(percent) => self.set_job_status(&key, JobStatus::Receiving(percent as f32 / 100.0)),
            None => {
                let title = self.match_title(&key.match_id);
                self.show_job(key, title, JobStatus::Receiving(0.0));
            }
        }
    }

    /// Counts `bytes` more of a recording as arrived.
    pub fn received(&self, key: &RecordingKey, bytes: u64) {
        let percent = {
            let mut receiving = self.receiving.lock().unwrap();
            let Some(transfer) = receiving.get_mut(key) else {
                return;
            };
            let before = transfer.percent();
            transfer.received += bytes;
            let percent = transfer.percent();
            // Every chunk would be too many updates for the UI.
            (percent != before).then_some(percent)
        };
        if let Some(percent) = percent {
            self.set_job_status(key, JobStatus::Receiving(percent as f32 / 100.0));
        }
    }

    /// Stores the description of a fully uploaded recording and queues it for
    /// processing.
    pub fn submit_recording(&self, camera: &str, manifest: MatchManifest) -> Result<()> {
        let key = RecordingKey {
            match_id: manifest.match_id.clone(),
            camera: camera.to_owned(),
        };
        let dir = self.paths.recording(&key);
        if dir.join(RECORDING_FILE).exists() {
            // The camera didn't hear our acknowledgement and sent it again.
            return Ok(());
        }
        let link = self.link(camera).context("camera is not registered")?;
        let recording = Recording {
            tournament: self.settings.borrow().arctos.tournament.clone(),
            title: self.match_title(&key.match_id),
            stitch: (**link.stitch.borrow()).clone(),
            manifest,
            arctos_clock_micros: self.arctos_clock.borrow().micros,
        };
        recording.save(&dir)?;
        self.receiving.lock().unwrap().remove(&key);
        self.enqueue(key, recording.title, false);
        Ok(())
    }

    /// Adds a job (or resets an existing one) and queues it. `release` lets
    /// its next step go ahead even if the settings say it should wait.
    pub fn enqueue(&self, key: RecordingKey, title: String, release: bool) {
        self.show_job(key.clone(), title, JobStatus::Queued);
        self.job_queue
            .send(Order { key, release })
            .expect("job worker outlives the hub");
    }

    /// Adds a job, or sets an existing one's status.
    fn show_job(&self, key: RecordingKey, title: String, status: JobStatus) {
        self.jobs
            .send_modify(|jobs| match jobs.iter_mut().find(|job| job.key == key) {
                Some(job) => job.status = status,
                None => jobs.push(Job { key, title, status }),
            });
    }

    pub fn set_job_status(&self, key: &RecordingKey, status: JobStatus) {
        self.jobs.send_modify(|jobs| {
            if let Some(job) = jobs.iter_mut().find(|job| &job.key == key) {
                if std::mem::discriminant(&job.status) != std::mem::discriminant(&status) {
                    tracing::info!(
                        "{} from {}: {} -> {}",
                        key.match_id,
                        key.camera,
                        StepName(&job.status),
                        StepName(&status)
                    );
                }
                job.status = status;
            }
        });
    }
}

/// What has been logged about a camera.
#[derive(Default)]
struct CameraAlerts {
    told: Option<String>,
    /// Indexed by [`Side::index`].
    dropping: [bool; 2],
    hot: bool,
    low_disk: bool,
}

/// A job's step without its progress, for logs.
struct StepName<'a>(&'a JobStatus);

impl std::fmt::Display for StepName<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self.0 {
            JobStatus::Receiving(_) => "receiving",
            JobStatus::Queued => "queued",
            JobStatus::Encoding(_) => "encoding",
            JobStatus::StitchLater => "waiting to be stitched",
            JobStatus::UploadLater => "waiting to be uploaded",
            JobStatus::Sending(_) => "sending to the cloud",
            JobStatus::Stitching(_) => "stitching",
            JobStatus::Uploading(_) => "uploading",
            JobStatus::Done => "done",
            JobStatus::Failed(_) => "failed",
        };
        formatter.write_str(name)
    }
}

/// Keeps [`CameraLink::stitch`] up to date with the settings and the
/// calibration the camera sends.
async fn follow_stitch_config(hub: Arc<Hub>, camera: String, link: Arc<CameraLink>) {
    let mut settings = hub.settings.subscribe();
    let mut reported = link.reported_calibration.subscribe();
    loop {
        let config = hub.stitch_config(&camera, &reported.borrow_and_update());
        link.stitch.send_if_modified(|current| {
            let changed = **current != config;
            if changed {
                *current = Arc::new(config);
            }
            changed
        });
        let changed = tokio::select! {
            changed = settings.changed() => changed,
            changed = reported.changed() => changed,
        };
        if changed.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use stitching::geometry::Orientation;
    use crate::settings::LiveStream;

    use super::*;

    #[tokio::test]
    async fn the_setup_a_camera_keeps_replaces_this_computers_copy() {
        let root = std::env::temp_dir().join(format!("bsw-hub-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::new(root.clone(), root.join("recordings")).unwrap();
        let arctos = Arctos::from_env().unwrap();
        let account = Account::load(arctos.clone(), paths.account()).unwrap();
        let ours = RigSetup {
            swap_sides: true,
            ..RigSetup::default()
        };
        let mut settings = Settings::default();
        settings.cameras.entry("ar-1".to_owned()).or_default().setup = ours.clone();
        let (job_queue, _jobs) = mpsc::unbounded_channel();
        let hub = Arc::new(Hub::new(paths, arctos, account, settings, job_queue));
        let address = IpAddr::from([10, 42, 0, 2]);
        let calibration = Calibration::nominal([Orientation::default(); 2]);
        let stats = CameraStats {
            cpu: None,
            memory: None,
            disk: None,
            temperature: None,
            frames: Default::default(),
            autofocus: None,
            buffer: None,
            recording: None,
            link: None,
            capturing_audio: true,
        };
        let given = || {
            let instructions = hub.instructions("ar-1", &stats).unwrap().unwrap();
            serde_json::from_value::<RigSetup>(instructions.setup).unwrap()
        };

        hub.register("ar-1", address, None, calibration.clone(), None, Vec::new());
        assert_eq!(given(), ours, "a camera that keeps no setup is given this computer's");

        let theirs = RigSetup {
            audio_device: Some("plughw:CARD=USB,DEV=0".to_owned()),
            ..RigSetup::default()
        };
        hub.register("ar-1", address, None, calibration, Some(theirs.clone()), Vec::new());
        assert_eq!(hub.settings.borrow().cameras["ar-1"].setup, theirs);
        assert_eq!(given(), theirs);
    }

    #[tokio::test]
    async fn a_stopped_match_is_stopped_then_not_recorded_again_until_another_is() {
        let root = std::env::temp_dir().join(format!("bsw-hub-stop-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::new(root.clone(), root.join("recordings")).unwrap();
        let arctos = Arctos::from_env().unwrap();
        let account = Account::load(arctos.clone(), paths.account()).unwrap();
        let (job_queue, _jobs) = mpsc::unbounded_channel();
        let hub = Hub::new(paths, arctos, account, Settings::default(), job_queue);
        let record = |match_id: &str| Directive::Record {
            match_id: match_id.to_owned(),
            play: Vec::new(),
        };
        let strays = || hub.stray_recordings.borrow().clone();

        assert_eq!(hub.camera_directive("ar-1", Directive::Idle, Some("old")), Directive::Idle);
        assert_eq!(strays(), BTreeMap::from([("ar-1".to_owned(), "old".to_owned())]));

        hub.stop_recording("ar-1", "old");
        assert_eq!(
            hub.camera_directive("ar-1", Directive::Idle, Some("old")),
            Directive::Stop { match_id: "old".to_owned() }
        );
        assert!(strays().is_empty(), "it is being stopped");
        assert_eq!(hub.camera_directive("ar-1", record("old"), None), Directive::Idle);

        assert_eq!(hub.camera_directive("ar-1", record("new"), Some("new")), record("new"));
        assert_eq!(hub.camera_directive("ar-1", record("old"), None), record("old"), "forgotten once another match records");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_camera_has_news_once_its_directive_differs_from_the_last_it_was_given() {
        let root = std::env::temp_dir().join(format!("bsw-hub-news-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::new(root.clone(), root.join("recordings")).unwrap();
        let arctos = Arctos::from_env().unwrap();
        let account = Account::load(arctos.clone(), paths.account()).unwrap();
        let (job_queue, _jobs) = mpsc::unbounded_channel();
        let hub = Arc::new(Hub::new(paths, arctos, account, Settings::default(), job_queue));
        let calibration = Calibration::nominal([Orientation::default(); 2]);
        hub.register("ar-1", IpAddr::from([10, 42, 0, 2]), None, calibration, None, Vec::new());
        let stats = CameraStats {
            cpu: None,
            memory: None,
            disk: None,
            temperature: None,
            frames: Default::default(),
            autofocus: None,
            buffer: None,
            recording: Some("old".to_owned()),
            link: None,
            capturing_audio: true,
        };
        assert!(hub.has_news_for("ar-1", Some("old")), "it hasn't been told anything");
        hub.instructions("ar-1", &stats).unwrap().unwrap();
        assert!(!hub.has_news_for("ar-1", Some("old")));
        hub.stop_recording("ar-1", "old");
        assert!(hub.has_news_for("ar-1", Some("old")));
        let instructions = hub.instructions("ar-1", &stats).unwrap().unwrap();
        assert_eq!(instructions.directive, Directive::Stop { match_id: "old".to_owned() });
        assert!(!hub.has_news_for("ar-1", Some("old")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_camera_streams_only_what_is_in_use() {
        let root = std::env::temp_dir().join(format!("bsw-hub-live-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::new(root.clone(), root.join("recordings")).unwrap();
        let arctos = Arctos::from_env().unwrap();
        let account = Account::load(arctos.clone(), paths.account()).unwrap();
        let (job_queue, _jobs) = mpsc::unbounded_channel();
        let hub = Arc::new(Hub::new(paths, arctos, account, Settings::default(), job_queue));
        let calibration = Calibration::nominal([Orientation::default(); 2]);
        hub.register("ar-1", IpAddr::from([10, 42, 0, 2]), None, calibration, None, Vec::new());
        let stats = CameraStats {
            cpu: None,
            memory: None,
            disk: None,
            temperature: None,
            frames: Default::default(),
            autofocus: None,
            buffer: None,
            recording: None,
            link: None,
            capturing_audio: true,
        };
        let live = || hub.instructions("ar-1", &stats).unwrap().unwrap().live;
        let idle = live();
        assert!(!idle.previews && !idle.audio);

        hub.request_preview("ar-1");
        assert!(hub.has_news_for("ar-1", None));
        assert_ne!(live().preview_requests, idle.preview_requests);

        hub.calibrating.send_modify(|cameras| {
            cameras.insert("ar-1".to_owned());
        });
        assert!(hub.has_news_for("ar-1", None));
        assert!(live().previews);
        hub.calibrating.send_modify(BTreeSet::clear);

        hub.mic_tests.send_modify(|cameras| {
            cameras.insert("ar-1".to_owned());
        });
        let testing = live();
        assert!(testing.audio && !testing.previews);
        hub.mic_tests.send_modify(BTreeSet::clear);

        hub.update_settings(|settings| {
            settings.cameras.entry("ar-1".to_owned()).or_default().live_stream = LiveStream::Rtmp;
        });
        assert!(!live().previews, "there is nowhere to stream to");
        hub.update_settings(|settings| {
            settings.cameras.entry("ar-1".to_owned()).or_default().stream_url = Some("rtmp://example.org/live".to_owned());
        });
        let streaming = live();
        assert!(streaming.previews && streaming.audio && !streaming.full_rate);

        hub.update_settings(|settings| {
            let camera = settings.cameras.entry("ar-1".to_owned()).or_default();
            camera.live_stream = LiveStream::Off;
            camera.stream_only = true;
        });
        let streaming_only = live();
        assert!(streaming_only.previews && streaming_only.audio && streaming_only.full_rate);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn autofocus_takes_only_the_answer_to_its_request() {
        let asked = Timestamp(1_000);
        let mut state = AutofocusState::Requested(asked);
        assert_eq!(state.focus(Some([1.0, 1.0])), Some(Focus::Auto { requested: asked }));
        let stale = AutofocusOutcome {
            requested: Timestamp(500),
            lens_positions: [Some(3.0), Some(3.0)],
        };
        assert_eq!(state.answer(stale), None);
        assert_eq!(state, AutofocusState::Requested(asked));

        let found = AutofocusOutcome {
            requested: asked,
            lens_positions: [Some(9.5), Some(9.75)],
        };
        assert_eq!(state.answer(found), Some([9.5, 9.75]));
        assert_eq!(state, AutofocusState::Idle);
        assert_eq!(state.answer(found), None, "it was answered already");
        assert_eq!(
            state.focus(Some([9.5, 9.75])),
            Some(Focus::Fixed { lens_positions: [9.5, 9.75] })
        );
        assert_eq!(state.focus(None), None);
    }

    #[test]
    fn lenses_that_fail_to_autofocus_go_back_or_wait_to_be_asked_again() {
        let asked = Timestamp(1_000);
        let failed = AutofocusOutcome {
            requested: asked,
            lens_positions: [Some(9.5), None],
        };
        let mut state = AutofocusState::Requested(asked);
        assert_eq!(state.answer(failed), None);
        assert_eq!(state, AutofocusState::Failed(failed));
        assert_eq!(
            state.focus(Some([1.0, 2.0])),
            Some(Focus::Fixed { lens_positions: [1.0, 2.0] })
        );
        assert_eq!(state.focus(None), Some(Focus::Auto { requested: asked }));
    }

    #[test]
    fn transfers_count_whole_percents() {
        let percent = |received, total| Transfer { received, total }.percent();
        assert_eq!(percent(0, 0), 100, "nothing to receive");
        assert_eq!(percent(0, 3), 0);
        assert_eq!(percent(2, 3), 66);
        assert_eq!(percent(3, 3), 100);
    }
}
