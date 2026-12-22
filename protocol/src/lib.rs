//! Wire types shared by `csw` (the camera software on each field's Pi) and
//! `bsw` (the base station desktop app).
//!
//! All timestamps are on the base station's clock: each camera estimates its
//! offset to the base station when it registers and stamps everything it
//! sends accordingly.
//!
//! A connected camera codes every frame of both its cameras and streams
//! them, with its microphone's audio, to the base station (see
//! [`StreamMessage`]), which shows them live, streams them, and keeps the
//! footage of each point.

use std::ops::{Add, Sub};
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub mod api;
pub mod stream;

pub use stream::{Acknowledgement, StreamMessage, Welcome};

/// The fixed video format of every camera rig.
pub mod rig {
    /// Recording resolution of each camera (full-sensor 2x2 binned IMX708).
    pub const RECORD_SIZE: (u32, u32) = (2304, 1296);
    /// Of the ISP's second stream, scaled from the same 16:9 sensor mode,
    /// which the camera's own web page previews.
    pub const PREVIEW_SIZE: (u32, u32) = (1536, 864);
    /// Sensor frame rate.
    pub const FPS: u32 = 56;
    /// Coded frames from one keyframe to the next: footage can only start
    /// at a keyframe, so each recording of a point may start up to this many
    /// frames early, and a live view joins at most this many frames late.
    pub const KEYFRAME_INTERVAL: u32 = FPS;
    /// Audio is recorded as mono signed 16-bit little-endian PCM at this rate.
    pub const AUDIO_SAMPLE_RATE: u32 = 48_000;

    /// Nominal duration of one sensor frame.
    pub const fn frame_micros() -> i64 {
        1_000_000 / FPS as i64
    }
}

/// Microseconds since the Unix epoch on the base station's clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(pub i64);

impl Timestamp {
    pub fn micros_since(self, earlier: Timestamp) -> i64 {
        self.0 - earlier.0
    }
}

impl Add<Duration> for Timestamp {
    type Output = Timestamp;
    fn add(self, rhs: Duration) -> Timestamp {
        Timestamp(self.0 + rhs.as_micros() as i64)
    }
}

impl Sub<Duration> for Timestamp {
    type Output = Timestamp;
    fn sub(self, rhs: Duration) -> Timestamp {
        Timestamp(self.0 - rhs.as_micros() as i64)
    }
}

/// Which of the rig's two cameras a frame came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Side {
    Left = 0,
    Right = 1,
}

impl Side {
    pub const BOTH: [Side; 2] = [Side::Left, Side::Right];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn opposite(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }

    pub fn file_name(self) -> &'static str {
        match self {
            Side::Left => LEFT_FILE,
            Side::Right => RIGHT_FILE,
        }
    }

    /// The JPEG file cameras recorded before [`Self::file_name`].
    pub fn jpeg_file_name(self) -> &'static str {
        match self {
            Side::Left => LEFT_JPEG_FILE,
            Side::Right => RIGHT_JPEG_FILE,
        }
    }

    /// The encoded video that replaces [`Self::file_name`].
    pub fn video_file_name(self) -> &'static str {
        match self {
            Side::Left => LEFT_VIDEO,
            Side::Right => RIGHT_VIDEO,
        }
    }
}

/// Sent by a camera when it (re)connects to the base station.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Registration {
    /// Identifies the exact camera software build. Older cameras omit it.
    #[serde(default)]
    pub software_id: Option<String>,
    /// The rig's calibration (a `stitching::geometry::Calibration`). Opaque
    /// to the camera.
    pub calibration: serde_json::Value,
    /// The setup the camera keeps (see [`Instructions::setup`]); `None` if
    /// it has never been given one.
    pub setup: Option<serde_json::Value>,
    /// The ALSA capture devices the camera can record audio from.
    pub audio_devices: Vec<AudioDevice>,
}

/// An ALSA capture device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDevice {
    /// ALSA PCM name, e.g. `plughw:CARD=USB,DEV=0`.
    pub name: String,
    /// e.g. `Jabra SPEAK 410 USB, USB Audio`.
    pub description: String,
}

/// The Arctos server, unless the base station is told otherwise. Cameras
/// on their own read its clock through whoever controls them.
pub const ARCTOS_URL: &str = "https://events.californiajugger.org";
/// The ALSA PCM cameras capture audio from unless told otherwise.
pub const DEFAULT_AUDIO_DEVICE: &str = "default";
/// The JPEG quality whose detail cameras code their frames with unless told
/// otherwise.
pub const DEFAULT_RECORD_QUALITY: u8 = 80;
/// The footage kept around each point unless set otherwise.
pub const DEFAULT_MARGINS: Margins = Margins {
    before: Duration::from_secs(3),
    after: Duration::from_secs(3),
};
/// How long frames wait in memory before they are kept or discarded unless
/// set otherwise, so a point that starts late still gets the margin before
/// it.
pub const DEFAULT_BUFFER: Duration = Duration::from_secs(6);

/// What the base station currently wants a camera to do, polled at 1 Hz.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Instructions {
    /// ALSA PCM name of the microphone to capture.
    pub audio_device: String,
    /// The JPEG quality (1 to 100) whose detail the coded frames keep.
    pub record_quality: u8,
    pub focus: Focus,
    /// How the rig is set up (a `bsw` `RigSetup`: its calibration, view,
    /// blend, and so on), for the camera to keep and send back in
    /// [`Registration::setup`] so that any base station stitches it the same
    /// way. Opaque to the camera.
    pub setup: serde_json::Value,
}

/// How much footage is kept around each point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Margins {
    /// From before the point starts.
    pub before: Duration,
    /// From after the point ends.
    pub after: Duration,
}

/// Where a camera's lenses are focused.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Focus {
    /// Held at these positions, indexed by [`Side::index`]: libcamera's
    /// `LensPosition`, which is higher the closer the lens focuses.
    Fixed { lens_positions: [f32; 2] },
    /// Found by autofocusing once the camera isn't recording, and reported
    /// in [`CameraStats::autofocus`]. A request made at another time asks
    /// again.
    Auto { requested: Timestamp },
}

/// How a camera is doing, sent with each poll for its instructions. Each
/// value is `None` if the camera couldn't tell.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CameraStats {
    /// Share of the CPU's time in use since the last poll, from 0 to 1.
    pub cpu: Option<f64>,
    pub memory: Option<Memory>,
    /// Of the disk recordings are kept on.
    #[serde(default)]
    pub disk: Option<Memory>,
    /// Of the CPU, in degrees Celsius.
    pub temperature: Option<f64>,
    /// Since the camera software started, indexed by [`Side::index`].
    pub frames: [FrameCounts; 2],
    /// The last autofocus asked for since the camera software started.
    pub autofocus: Option<AutofocusOutcome>,
    /// What the camera has coded that the base station hasn't yet
    /// acknowledged.
    #[serde(default)]
    pub backlog: Backlog,
    /// The link the camera reaches the base station on, if it could be read.
    #[serde(default)]
    pub link: Option<Link>,
    /// Whether the microphone is being captured.
    #[serde(default)]
    pub capturing_audio: bool,
}

/// What of a camera's stream the base station has yet to acknowledge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backlog {
    pub bytes: u64,
    /// When the oldest frame waiting was captured; `None` if none is.
    pub oldest: Option<Timestamp>,
}

/// Bytes on a network link since the machine booted, and how fast it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// Megabits a second the link can carry. Absent when the operating
    /// system won't say, as with Wi-Fi.
    pub megabits: Option<u32>,
    /// Sent from this machine.
    pub sent: u64,
    /// Received by this machine.
    pub received: u64,
}

/// Where autofocusing put a camera's lenses.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutofocusOutcome {
    /// When it was asked for (see [`Focus::Auto`]).
    pub requested: Timestamp,
    /// Each lens's position, as in [`Focus::Fixed`]; `None` for one that
    /// found nothing to focus on.
    pub lens_positions: [Option<f32>; 2],
}

/// Bytes in use, of memory or of a disk, out of the total.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    pub used: u64,
    pub total: u64,
}

/// Running totals of one camera's frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameCounts {
    /// Delivered by the sensor.
    pub captured: u64,
    pub dropped: u64,
}

/// A stretch of play, e.g. one point. `end` is `None` while it is ongoing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start: Timestamp,
    pub end: Option<Timestamp>,
}

impl Span {
    /// Whether `t` lies within this span, widened by `margins`.
    pub fn covers(&self, t: Timestamp, margins: Margins) -> bool {
        t >= self.start - margins.before && self.end.is_none_or(|end| t <= end + margins.after)
    }
}

/// What to record, as Arctos says and the operator adds to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Directive {
    /// No match is in progress. Ignored while one is open: a match ends only
    /// through [`Directive::Finalize`], [`Directive::Stop`] or because another
    /// match starts.
    Idle,
    /// Keep footage near any of `play`. A different open match is finished
    /// first; footage that `play` does not cover is left for the new one.
    Record { match_id: String, play: Vec<Span> },
    /// The match is over. Finish it, keeping `play`. A repeat for a match
    /// that is no longer open is ignored, so losing one poll still ends it.
    Finalize { match_id: String, play: Vec<Span> },
    /// The operator stopped the match. Finish it now, keeping the points the
    /// camera already knows. Ignored unless it is the open match.
    Stop { match_id: String },
}

impl Directive {
    /// The match it is about; `None` for [`Directive::Idle`].
    pub fn match_id(&self) -> Option<&str> {
        match self {
            Directive::Idle => None,
            Directive::Record { match_id, .. }
            | Directive::Finalize { match_id, .. }
            | Directive::Stop { match_id } => Some(match_id),
        }
    }
}

/// One contiguous run of frames, stored as a directory named after its start
/// time containing [`LEFT_FILE`], [`RIGHT_FILE`] and (if the match has audio)
/// [`AUDIO_FILE`]. The base station replaces the coded files with
/// [`LEFT_VIDEO`] and [`RIGHT_VIDEO`] before stitching or uploading.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    /// Timestamp of the first frame.
    pub start: Timestamp,
    /// Number of frames in each camera's file.
    pub frames: u32,
}

impl Segment {
    pub fn dir_name(&self) -> String {
        self.start.0.to_string()
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.frames as f64 / rig::FPS as f64)
    }
}

/// The left camera's frames, as a `scene-codec` stream starting at a keyframe.
pub const LEFT_FILE: &str = "left.scene";
/// The right camera's frames, as a `scene-codec` stream starting at a keyframe.
pub const RIGHT_FILE: &str = "right.scene";
/// Concatenated baseline JPEG frames from the left camera, as cameras
/// recorded before they coded their footage.
pub const LEFT_JPEG_FILE: &str = "left.mjpeg";
/// Concatenated baseline JPEG frames from the right camera, likewise.
pub const RIGHT_JPEG_FILE: &str = "right.mjpeg";
/// The left camera's frames encoded as H.264, which replaces [`LEFT_FILE`].
pub const LEFT_VIDEO: &str = "left.mp4";
/// The right camera's frames encoded as H.264, which replaces [`RIGHT_FILE`].
pub const RIGHT_VIDEO: &str = "right.mp4";
/// Raw PCM audio (see [`rig::AUDIO_SAMPLE_RATE`]) starting at the segment start.
pub const AUDIO_FILE: &str = "audio.pcm";

/// Describes a finished match recording of one camera.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MatchManifest {
    pub match_id: String,
    pub audio: bool,
    pub segments: Vec<Segment>,
}

impl MatchManifest {
    /// The files recorded: a stream for each camera, and the audio, if
    /// recorded.
    pub fn files(&self) -> impl Iterator<Item = (Segment, &'static str)> + '_ {
        let audio: &[&str] = if self.audio { &[AUDIO_FILE] } else { &[] };
        self.segments.iter().flat_map(move |&segment| {
            [LEFT_FILE, RIGHT_FILE]
                .iter()
                .chain(audio)
                .map(move |&file| (segment, file))
        })
    }

    /// The files kept once the JPEGs have been encoded: an H.264 MP4 for each
    /// camera, and the audio, if recorded.
    pub fn video_files(&self) -> impl Iterator<Item = (Segment, &'static str)> + '_ {
        let audio: &[&str] = if self.audio { &[AUDIO_FILE] } else { &[] };
        self.segments.iter().flat_map(move |&segment| {
            [LEFT_VIDEO, RIGHT_VIDEO]
                .iter()
                .chain(audio)
                .map(move |&file| (segment, file))
        })
    }
}

/// The interface in a Linux `/proc/net/route` table that carries packets to
/// `address`, or the default route when `address` is absent. Absent when
/// the table has no usable route.
pub fn route_interface(table: &str, address: Option<std::net::Ipv4Addr>) -> Option<&str> {
    let wanted = address.map(u32::from);
    let mut best: Option<(&str, u32)> = None;
    for line in table.lines().skip(1) {
        let Some((interface, destination, mask)) = route_row(line) else {
            continue;
        };
        let matches = match wanted {
            Some(address) => address & mask == destination,
            None => destination == 0,
        };
        if matches && best.is_none_or(|(_, best_mask)| mask >= best_mask) {
            best = Some((interface, mask));
        }
    }
    best.map(|(interface, _)| interface)
}

/// One data row of `/proc/net/route`: interface, destination and mask, in
/// host byte order.
fn route_row(line: &str) -> Option<(&str, u32, u32)> {
    let mut fields = line.split_whitespace();
    let interface = fields.next()?;
    if interface.is_empty() || interface.contains('/') {
        return None;
    }
    let destination = u32::from_str_radix(fields.next()?, 16).ok()?.swap_bytes();
    let mask = u32::from_str_radix(fields.nth(5)?, 16).ok()?.swap_bytes();
    Some((interface, destination, mask))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_route_picks_the_most_specific_interface() {
        let table = "\
Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT
wlan0 00000000 0100A8C0 0003 0 0 200 00000000 0 0 0
eth0 00002A0A 00000000 0001 0 0 100 00FFFFFF 0 0 0
";
        let camera_network = std::net::Ipv4Addr::new(10, 42, 0, 5);
        assert_eq!(route_interface(table, Some(camera_network)), Some("eth0"));
        assert_eq!(
            route_interface(table, Some(std::net::Ipv4Addr::new(1, 2, 3, 4))),
            Some("wlan0")
        );
        assert_eq!(route_interface(table, None), Some("wlan0"));
    }

    #[test]
    fn an_old_camera_report_has_no_link() {
        let stats: CameraStats = serde_json::from_str(
            r#"{"cpu":null,"memory":null,"temperature":null,"frames":[
                {"captured":0,"dropped":0,"previews":0,"previews_dropped":0},
                {"captured":0,"dropped":0,"previews":0,"previews_dropped":0}
            ],"autofocus":null}"#,
        )
        .unwrap();
        assert_eq!(stats.link, None);
        assert!(!stats.capturing_audio);
    }

    #[test]
    fn spans_cover_their_margins() {
        let second = |seconds: i64| Timestamp(seconds * 1_000_000);
        let margins = Margins {
            before: Duration::from_secs(2),
            after: Duration::from_secs(5),
        };
        let point = Span {
            start: second(100),
            end: Some(second(110)),
        };
        assert!(!point.covers(second(97), margins));
        assert!(point.covers(second(98), margins));
        assert!(point.covers(second(115), margins));
        assert!(!point.covers(second(116), margins));
        let ongoing = Span { end: None, ..point };
        assert!(ongoing.covers(second(1_000), margins));
    }

    #[test]
    fn finalize_is_an_end() {
        let directive = Directive::Finalize {
            match_id: "m".to_owned(),
            play: vec![Span {
                start: Timestamp(1),
                end: None,
            }],
        };
        let json = serde_json::to_value(&directive).unwrap();
        assert_eq!(json["state"], "finalize");
        assert_eq!(serde_json::from_value::<Directive>(json).unwrap(), directive);
    }

    #[test]
    fn registrations_from_cameras_that_keep_no_setup_parse() {
        let registration: Registration =
            serde_json::from_str(r#"{"calibration": {}, "audio_devices": []}"#).unwrap();
        assert_eq!(registration.setup, None);
    }
}
