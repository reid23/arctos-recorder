//! User settings, persisted as JSON in the data directory.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use protocol::{
    DEFAULT_BUFFER, DEFAULT_MARGINS, DEFAULT_PREVIEW_QUALITY, DEFAULT_RECORD_QUALITY, Margins, rig,
};
use serde::{Deserialize, Serialize};
use stitching::encode::VideoQuality;
use stitching::geometry::{AspectRatio, Blend, Calibration, Orientation, StitchConfig, View};
use stitching::overlay::LiveOverlay;
use stitching::restream::Destination;
pub use stitching::overlay::{Align, Overlay};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub arctos: ArctosSettings,
    pub stitching: Stitching,
    pub cloud: CloudSettings,
    pub workflow: Workflow,
    pub live: LiveSettings,
    pub recording: RecordingSettings,
    pub overlay: Overlay,
    pub panes: Panes,
    /// Directory match videos are written to. Empty keeps them in the data
    /// directory's `recordings` folder. Read when the app starts.
    pub recordings_dir: String,
    /// By camera id.
    pub cameras: BTreeMap<String, CameraSettings>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArctosSettings {
    /// The tournament's URL slug.
    pub tournament: String,
}

/// Where recordings and live previews are stitched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stitching {
    /// On this computer's GPU.
    #[default]
    Local,
    /// On an `ssw` server.
    Cloud,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudSettings {
    /// e.g. `http://stitcher.example.org:7800`
    pub url: String,
    pub token: String,
}

/// When recordings are processed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workflow {
    /// Keep recordings to be stitched when the user says so.
    pub stitch_later: bool,
    /// Keep stitched videos to be uploaded when the user says so.
    pub upload_later: bool,
}

/// How every camera's live preview is stitched and restreamed.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveSettings {
    /// Of the stitched previews, in pixels; their height follows from each
    /// camera's shape.
    pub width: u32,
    /// Of the restreams' video, in megabits a second.
    pub bitrate: f64,
    /// Of each camera's video forwarded to the cloud server, in megabits a
    /// second.
    #[serde(default = "default_forward_bitrate")]
    pub forward_bitrate: f64,
    /// Of the previews the cameras send, one of [`rig::PREVIEW_SIZES`].
    pub camera_size: (u32, u32),
    /// JPEG quality (1 to 100) of the previews the cameras send.
    pub camera_quality: u8,
}

impl LiveSettings {
    pub const WIDTHS: RangeInclusive<u32> = 320..=3840;
    pub const BITRATES: RangeInclusive<f64> = 0.5..=50.0;
    pub const CAMERA_QUALITIES: RangeInclusive<u8> = 20..=DEFAULT_PREVIEW_QUALITY;
}

fn default_forward_bitrate() -> f64 {
    6.0
}

impl Default for LiveSettings {
    fn default() -> Self {
        LiveSettings {
            width: 1280,
            bitrate: 4.0,
            forward_bitrate: default_forward_bitrate(),
            camera_size: rig::DEFAULT_PREVIEW_SIZE,
            camera_quality: DEFAULT_PREVIEW_QUALITY,
        }
    }
}

/// What the cameras record of each match, and how finely recordings are
/// kept: by the cameras, and once stitched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingSettings {
    /// JPEG quality (1 to 100) of the frames the cameras record.
    pub camera_quality: u8,
    pub video_quality: VideoQuality,
    pub margins: Margins,
    /// How long undecided frames stay in memory on the camera. Older ones
    /// spill to disk until a confirmation keeps or drops them.
    pub buffer: Duration,
}

impl RecordingSettings {
    pub const CAMERA_QUALITIES: RangeInclusive<u8> = 50..=100;
    /// Of each margin, in seconds.
    pub const MARGINS: RangeInclusive<f64> = 0.0..=20.0;
    /// In seconds. The buffer takes about 60 MB of a camera's memory a
    /// second at the default JPEG quality.
    pub const BUFFERS: RangeInclusive<f64> = 1.0..=6.0;
    /// In seconds: the finest step the margins and buffer are set in, and
    /// the least the buffer exceeds the margin before points by, as the
    /// start of a point reaches the cameras late.
    pub const STEP: f64 = 0.5;

    /// Keeps the margin before points shorter than the buffer.
    pub fn keep_before_within_buffer(&mut self) {
        let longest = self.buffer.saturating_sub(Duration::from_secs_f64(Self::STEP));
        self.margins.before = self.margins.before.min(longest);
    }
}

impl Default for RecordingSettings {
    fn default() -> Self {
        RecordingSettings {
            camera_quality: DEFAULT_RECORD_QUALITY,
            video_quality: VideoQuality::default(),
            margins: DEFAULT_MARGINS,
            buffer: DEFAULT_BUFFER,
        }
    }
}

/// Which panes of the main window are open, and their sizes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Panes {
    pub cameras: bool,
    pub jobs: bool,
    pub settings: bool,
    pub performance: bool,
    pub logs: bool,
    pub network: bool,
    /// Cameras' share of the column's height when Network Usage is open too.
    #[serde(default = "default_cameras_share")]
    pub cameras_share: f64,
    /// Width in pixels of the column holding Settings and Jobs, next to
    /// Cameras.
    pub side_width: f64,
    /// Settings' share of that column's height, when Jobs is open too.
    pub settings_share: f64,
    /// Width in pixels of each camera's box in Cameras.
    pub camera_width: f64,
    /// Width in pixels of the column on the left holding Performance and
    /// Logs.
    pub performance_width: f64,
    /// Performance's share of that column's height, when Logs is open too.
    pub performance_share: f64,
}

fn default_cameras_share() -> f64 {
    0.62
}

impl Default for Panes {
    fn default() -> Self {
        Panes {
            cameras: true,
            jobs: false,
            settings: false,
            performance: false,
            logs: false,
            network: false,
            cameras_share: default_cameras_share(),
            side_width: 380.0,
            settings_share: 0.5,
            camera_width: 480.0,
            performance_width: 260.0,
            performance_share: 0.5,
        }
    }
}

/// Where a camera's stitched live preview goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveStream {
    #[default]
    Off,
    /// Restreamed to an RTMP server, such as YouTube Live's.
    Rtmp,
    /// Shown on this computer as a camera, for programs such as OBS. It is
    /// stitched here even when stitching in the cloud.
    VirtualCamera,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraSettings {
    /// Name of the Arctos field this camera records, and whose scoreboard
    /// its live preview shows.
    pub field: Option<String>,
    /// Stream every frame at full resolution, all the time, instead of
    /// recording the field's matches.
    pub stream_only: bool,
    /// Where the camera's stitched live preview goes. Only while it goes
    /// somewhere (or the camera streams only, or is being calibrated) does
    /// the camera stream its previews.
    pub live_stream: LiveStream,
    /// URL of the RTMP server to restream the stitched live preview to.
    pub stream_url: Option<String>,
    /// The key the RTMP server gave for the stream, which ends its URL.
    pub stream_key: Option<String>,
    /// The v4l2loopback device (e.g. `/dev/video20`) to stream to as a
    /// virtual camera.
    pub virtual_camera: Option<String>,
    /// A copy of the setup the camera keeps: replaced by the camera's when
    /// it connects with one, and given to a camera that keeps none.
    #[serde(flatten)]
    pub setup: RigSetup,
}

/// How a camera's rig is set up. The camera keeps it (see
/// [`protocol::Instructions::setup`]), so any base station it connects to
/// stitches its footage the same way.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RigSetup {
    /// Whether the camera's left and right feeds are the other way round.
    pub swap_sides: bool,
    /// ALSA PCM name of the microphone; `None` for the ALSA default.
    pub audio_device: Option<String>,
    /// How the cameras are meant to be mounted (indexed by
    /// [`protocol::Side::index`]), which aligning them starts from; `None`
    /// for the orientations of the calibration the camera sends.
    pub mount: Option<[Orientation; 2]>,
    /// Found by calibrating, used instead of the one the camera sends.
    pub calibration: Option<Calibration>,
    /// `None` to fit the view to the calibration.
    pub view: Option<View>,
    pub blend: Blend,
    pub aspect_ratio: AspectRatio,
    /// Where autofocusing put the camera's lenses, which they are held at
    /// (see [`protocol::Focus::Fixed`]). Indexed by the camera's own
    /// [`protocol::Side::index`], however the sides are shown.
    pub lens_positions: Option<[f32; 2]>,
}

impl RigSetup {
    /// `values` indexed by the camera's own sides, indexed instead as the
    /// sides are shown.
    pub fn as_shown<T>(&self, mut values: [T; 2]) -> [T; 2] {
        if self.swap_sides {
            values.reverse();
        }
        values
    }

    /// How to stitch the camera's footage, given the calibration it sends.
    pub fn stitch_config(&self, reported: &Calibration) -> StitchConfig {
        let mut calibration = self.calibration.clone().unwrap_or_else(|| reported.clone());
        if let Some(lens_positions) = self.lens_positions {
            for (camera, position) in calibration.cameras.iter_mut().zip(self.as_shown(lens_positions)) {
                camera.lens = camera.lens.refocused(f64::from(position));
            }
        }
        StitchConfig {
            view: self.view.unwrap_or_else(|| View::fitting(&calibration)),
            blend: self.blend,
            aspect_ratio: self.aspect_ratio,
            calibration,
        }
    }
}

impl Settings {
    /// What differs in `after`, as `path: before -> after` lines for the
    /// log. Secrets are left out, and so is the window's layout.
    pub fn changes_to(&self, after: &Settings) -> Vec<String> {
        fn walk(path: &str, before: &serde_json::Value, after: &serde_json::Value, changes: &mut Vec<String>) {
            if before == after {
                return;
            }
            let seconds = |value: &serde_json::Value| {
                serde_json::from_value::<Duration>(value.clone()).ok().map(|duration| duration.as_secs_f64())
            };
            if let (Some(before), Some(after)) = (seconds(before), seconds(after)) {
                changes.push(format!("{path}: {before} s -> {after} s"));
                return;
            }
            if let (serde_json::Value::Object(before), serde_json::Value::Object(after)) = (before, after) {
                let keys: std::collections::BTreeSet<&String> = before.keys().chain(after.keys()).collect();
                for key in keys {
                    let path = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
                    let null = serde_json::Value::Null;
                    walk(&path, before.get(key).unwrap_or(&null), after.get(key).unwrap_or(&null), changes);
                }
                return;
            }
            let secret = ["token", "stream_key"].iter().any(|name| path.ends_with(name));
            if secret {
                changes.push(format!("{path} changed"));
            } else {
                changes.push(format!("{path}: {before} -> {after}"));
            }
        }
        let (Ok(before), Ok(after)) = (serde_json::to_value(self), serde_json::to_value(after)) else {
            return Vec::new();
        };
        let mut changes = Vec::new();
        walk("", &before, &after, &mut changes);
        changes.retain(|change| !change.starts_with("panes."));
        changes
    }

    /// Where match videos go. A blank [`Settings::recordings_dir`] keeps them
    /// in `data_dir/recordings`.
    pub fn recordings_directory(&self, data_dir: &Path) -> PathBuf {
        let configured = self.recordings_dir.trim();
        if configured.is_empty() {
            data_dir.join("recordings")
        } else {
            PathBuf::from(configured)
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut settings = match std::fs::read(path) {
            Ok(json) => serde_json::from_slice(&json),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => return Err(e.into()),
        }?;
        settings.live.camera_size = rig::DEFAULT_PREVIEW_SIZE;
        settings.live.camera_quality = settings.live.camera_quality.min(DEFAULT_PREVIEW_QUALITY);
        settings.recording.buffer =
            settings.recording.buffer.min(Duration::from_secs_f64(*RecordingSettings::BUFFERS.end()));
        settings.recording.keep_before_within_buffer();
        Ok(settings)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        std::fs::write(path, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    pub fn fields(&self) -> impl Iterator<Item = &str> {
        self.cameras.values().filter_map(|c| c.field.as_deref())
    }

    /// The RTMP server to restream a camera's live preview to, if any.
    pub fn stream_destination(&self, camera: &str) -> Option<Destination> {
        let camera = self.cameras.get(camera).filter(|camera| camera.live_stream == LiveStream::Rtmp)?;
        Some(Destination {
            server: camera.stream_url.clone().filter(|url| !url.is_empty())?,
            key: camera.stream_key.clone().unwrap_or_default(),
        })
    }

    /// The virtual camera device to stream a camera's live preview to, if
    /// any.
    pub fn virtual_camera(&self, camera: &str) -> Option<&str> {
        let camera = self.cameras.get(camera).filter(|camera| camera.live_stream == LiveStream::VirtualCamera)?;
        camera.virtual_camera.as_deref()
    }

    pub fn stream_only(&self, camera: &str) -> bool {
        self.cameras.get(camera).is_some_and(|camera| camera.stream_only)
    }

    /// Whether a camera streams its previews and audio for their own sake.
    pub fn streams_live(&self, camera: &str) -> bool {
        self.stream_only(camera)
            || self.stream_destination(camera).is_some()
            || self.virtual_camera(camera).is_some()
    }

    /// Whether a camera's live preview is stitched on this computer.
    pub fn stitches_live_locally(&self, camera: &str) -> bool {
        self.stitching == Stitching::Local || self.virtual_camera(camera).is_some()
    }

    /// Size of a camera's stitched live preview.
    pub fn live_size(&self, camera: &str) -> (u32, u32) {
        let aspect_ratio = self.cameras.get(camera).map(|c| c.setup.aspect_ratio).unwrap_or_default();
        aspect_ratio.size_with_width(self.live.width as f64)
    }

    pub fn swaps_sides(&self, camera: &str) -> bool {
        self.cameras.get(camera).is_some_and(|c| c.setup.swap_sides)
    }

    /// ALSA PCM name of the microphone `camera` should capture.
    pub fn audio_device(&self, camera: &str) -> &str {
        self.cameras
            .get(camera)
            .and_then(|c| c.setup.audio_device.as_deref())
            .unwrap_or(protocol::DEFAULT_AUDIO_DEVICE)
    }

    /// The scoreboard to show over a camera's live preview, if any.
    pub fn live_overlay(&self, camera: &str) -> Option<LiveOverlay> {
        Some(LiveOverlay {
            tournament: self.arctos.tournament.clone(),
            field: self.cameras.get(camera)?.field.clone()?,
            placement: self.overlay.clone(),
        })
        .filter(|_| self.overlay.enabled)
    }

    /// Whether recordings wait to be stitched. Sending a recording to the
    /// cloud server gets it uploaded too, so that waits along with
    /// uploading.
    pub fn stitches_later(&self) -> bool {
        self.workflow.stitch_later
            || (self.stitching == Stitching::Cloud && self.workflow.upload_later)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use stitching::geometry::{DEFAULT_FOCUS, Lens, magnification};

    use super::*;

    #[test]
    fn changes_name_each_setting_changed_but_not_secrets_or_panes() {
        let before = Settings::default();
        let mut after = before.clone();
        after.stitching = Stitching::Cloud;
        after.cloud.token = "secret".to_owned();
        after.panes.side_width += 10.0;
        after.recording.buffer = Duration::from_millis(5500);
        let changes = before.changes_to(&after);
        assert_eq!(
            changes,
            [
                "cloud.token changed",
                "recording.buffer: 6 s -> 5.5 s",
                "stitching: \"local\" -> \"cloud\""
            ]
        );
    }

    #[test]
    fn stitching_follows_where_the_lenses_are_held() {
        let reported = Calibration::nominal([Orientation::default(); 2]);
        let mut setup = RigSetup::default();
        assert_eq!(setup.stitch_config(&reported).calibration, reported);

        setup.lens_positions = Some([9.5, 4.0]);
        setup.swap_sides = true;
        let [left, right] = setup.stitch_config(&reported).calibration.cameras.map(|camera| camera.lens);
        let nominal = Lens::nominal();
        assert_eq!((left.focus, right.focus), (4.0, 9.5));
        assert!((left.fx - nominal.fx * magnification(DEFAULT_FOCUS, 4.0)).abs() < 1e-9);
        assert!((right.fy - nominal.fy * magnification(DEFAULT_FOCUS, 9.5)).abs() < 1e-9);
    }

    #[test]
    fn a_cameras_setup_is_saved_among_its_other_settings() {
        let saved = r#"{"cameras": {"ar-1": {"field": "Field 1", "swap_sides": true, "lens_positions": [9.5, 4.0]}}}"#;
        let settings: Settings = serde_json::from_str(saved).unwrap();
        let camera = &settings.cameras["ar-1"];
        assert_eq!(camera.field.as_deref(), Some("Field 1"));
        assert_eq!(
            camera.setup,
            RigSetup {
                swap_sides: true,
                lens_positions: Some([9.5, 4.0]),
                ..RigSetup::default()
            }
        );
        let resaved = serde_json::to_value(&settings).unwrap();
        assert_eq!(resaved["cameras"]["ar-1"]["lens_positions"], serde_json::json!([9.5, 4.0]));
    }

    #[test]
    fn a_blank_recordings_folder_stays_in_the_data_directory() {
        let data = Path::new("/data");
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.recordings_dir, "");
        assert_eq!(settings.recordings_directory(data), data.join("recordings"));

        let settings = Settings {
            recordings_dir: "  /videos/matches  ".into(),
            ..Settings::default()
        };
        assert_eq!(
            settings.recordings_directory(data),
            PathBuf::from("/videos/matches")
        );
    }

    #[test]
    fn a_saved_settings_file_keeps_the_forward_bitrate() {
        let settings: Settings = serde_json::from_str(r#"{"live": {"width": 1280, "bitrate": 4.0}}"#).unwrap();
        assert_eq!(settings.live.bitrate, 4.0);
        assert_eq!(settings.live.width, 1280);
        assert_eq!(settings.live.forward_bitrate, 6.0);
    }
}
