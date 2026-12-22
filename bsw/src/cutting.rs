//! Keeps the play of each match from each camera's stream (see
//! [`recorder`]), and hands each finished match's recording to the jobs.
//!
//! A camera's stream runs late after a lost link, while what Arctos says
//! arrives as it happens. So that a match isn't finished, or another one
//! started, before the footage it covers has arrived, each change to what a
//! camera records waits until its stream reaches the time the change was
//! confirmed at, or until the camera has sent no frames for
//! [`STREAM_WAIT`].

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use protocol::{AUDIO_FILE, Directive, Margins, Side, Timestamp, rig};
use recorder::{AudioChunk, Input, MANIFEST_FILE, OpenMatch, Recorder, StereoFrame, StoredMatch};
use stitching::recording::{RECORDING_FILE, RecordingKey};
use tokio::sync::{Notify, mpsc, watch};

use crate::hub::Hub;

/// How long changes to what a camera records wait for its stream: as long
/// as the camera keeps what it couldn't send.
const STREAM_WAIT: Duration = Duration::from_secs(600);
/// What the frames a camera's recorder holds in memory, and its backlog of
/// writes, may take.
const MEMORY_BUDGET: u64 = 1 << 30;
/// Bounds what of a camera's stream waits to be cut to some seconds.
const FEED_BACKLOG: usize = 512;

/// What a camera's recorder takes in.
pub enum Feed {
    Frames(StereoFrame),
    Audio(AudioChunk),
    /// What to record, and when it was confirmed.
    Guide { directive: Directive, confirmed_at: Timestamp },
}

/// A camera's recording.
pub struct Cutting {
    pub feed: mpsc::Sender<Feed>,
    /// The match being recorded, if any.
    pub open_match: watch::Receiver<Option<OpenMatch>>,
    /// Whether the camera is capturing its microphone, so matches it starts
    /// recording get its audio.
    pub audio: Arc<AtomicBool>,
    /// Changes to what to record that wait for the stream.
    waiting: Arc<AtomicUsize>,
}

impl Cutting {
    /// Whether nothing is recorded, or waits to be, so that what the camera
    /// coded while it was away has no use.
    pub fn idle(&self) -> bool {
        self.open_match.borrow().is_none() && self.waiting.load(Ordering::Relaxed) == 0
    }
}

/// Starts recording `camera`'s stream.
pub fn spawn(hub: Arc<Hub>, camera: String) -> Cutting {
    let root = hub.paths.cutting(&camera);
    let (feed, feed_rx) = mpsc::channel(FEED_BACKLOG);
    let (inputs, inputs_rx) = crossbeam_channel::unbounded();
    let (open_match, open_match_rx) = watch::channel(None);
    let (margins, margins_rx) = watch::channel(hub.settings.borrow().recording.margins);
    let (buffer, buffer_rx) = watch::channel(hub.settings.borrow().recording.buffer);
    let audio = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(Notify::new());
    let waiting = Arc::new(AtomicUsize::new(0));
    Recorder {
        root: root.clone(),
        audio: audio.clone(),
        recording: Arc::new(AtomicBool::new(false)),
        finished: finished.clone(),
        margins: margins_rx,
        buffer: buffer_rx,
        open_match,
        keyframe_span: Duration::from_micros(rig::KEYFRAME_INTERVAL as u64 * rig::frame_micros() as u64),
        memory_budget: Box::new(|_| MEMORY_BUDGET),
    }
    .spawn(inputs_rx);
    tokio::spawn(hold_back_guides(feed_rx, inputs, waiting.clone()));
    tokio::spawn(follow_directive(hub.clone(), camera.clone(), feed.clone(), open_match_rx.clone(), margins, buffer));
    tokio::spawn(hand_over_finished(hub, camera, root, finished));
    Cutting { feed, open_match: open_match_rx, audio, waiting }
}

/// Passes the stream on to the recorder, with each change to what to
/// record once the stream reaches it (see the module's documentation).
async fn hold_back_guides(
    mut feed: mpsc::Receiver<Feed>,
    inputs: crossbeam_channel::Sender<Input>,
    waiting: Arc<AtomicUsize>,
) {
    let mut held = Held::default();
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    loop {
        let fed = tokio::select! {
            fed = feed.recv() => match fed {
                Some(fed) => Some(fed),
                None => return,
            },
            _ = ticker.tick() => None,
        };
        let inputs_now = held.take(fed, tokio::time::Instant::now());
        waiting.store(held.guides.len(), Ordering::Relaxed);
        for input in inputs_now {
            if inputs.send(input).is_err() {
                return;
            }
        }
    }
}

/// Changes to what to record that wait for the stream to reach them.
struct Held {
    guides: VecDeque<(Directive, Timestamp)>,
    /// Of the newest frames.
    newest: Option<Timestamp>,
    /// When frames last came.
    last_frames: Option<tokio::time::Instant>,
    started: tokio::time::Instant,
}

impl Default for Held {
    fn default() -> Self {
        Held { guides: VecDeque::new(), newest: None, last_frames: None, started: tokio::time::Instant::now() }
    }
}

impl Held {
    /// Takes what was `fed` at `now`, if anything, returning what the
    /// recorder can have: changes the stream has reached, before the frames
    /// that reach them.
    fn take(&mut self, fed: Option<Feed>, now: tokio::time::Instant) -> Vec<Input> {
        let mut inputs = Vec::new();
        let mut frames = None;
        match fed {
            Some(Feed::Frames(stereo)) => {
                self.newest = Some(stereo.timestamp);
                self.last_frames = Some(now);
                frames = Some(stereo);
            }
            Some(Feed::Audio(chunk)) => inputs.push(Input::Audio(chunk)),
            Some(Feed::Guide { directive, confirmed_at }) => self.guides.push_back((directive, confirmed_at)),
            None => {}
        }
        let stalled = now.duration_since(self.last_frames.unwrap_or(self.started)) >= STREAM_WAIT;
        while let Some((_, confirmed_at)) = self.guides.front() {
            if !stalled && self.newest.is_none_or(|newest| newest < *confirmed_at) {
                break;
            }
            let (directive, confirmed_at) = self.guides.pop_front().expect("checked");
            inputs.push(Input::Guide { directive, confirmed_at });
        }
        inputs.extend(frames.map(Input::Frame));
        inputs
    }
}

/// Gives the recorder each change to what `camera` should record: its
/// field's directive, as Arctos says, and the recording settings. Notes a
/// match it records that its field isn't.
async fn follow_directive(
    hub: Arc<Hub>,
    camera: String,
    feed: mpsc::Sender<Feed>,
    mut open_match: watch::Receiver<Option<OpenMatch>>,
    margins: watch::Sender<Margins>,
    buffer: watch::Sender<Duration>,
) {
    let mut settings = hub.settings.subscribe();
    let mut fields = hub.fields.subscribe();
    let mut given = None;
    loop {
        {
            let settings = settings.borrow_and_update();
            margins.send_if_modified(|margins| std::mem::replace(margins, settings.recording.margins) != *margins);
            buffer.send_if_modified(|buffer| std::mem::replace(buffer, settings.recording.buffer) != *buffer);
        }
        fields.borrow_and_update();
        let (directive, confirmed_at) = hub.field_directive(&camera);
        if given.as_ref() != Some(&(directive.clone(), confirmed_at)) {
            hub.note_directive(&camera, &directive);
            // The recorder ignores idle, and the stream need not wait for it.
            if directive != Directive::Idle
                && feed.send(Feed::Guide { directive: directive.clone(), confirmed_at }).await.is_err()
            {
                return;
            }
            given = Some((directive.clone(), confirmed_at));
        }
        let recording = open_match.borrow_and_update().as_ref().map(|open| open.match_id.clone());
        hub.note_recording(&camera, recording.as_deref(), directive.match_id());
        let changed = tokio::select! {
            changed = settings.changed() => changed,
            changed = fields.changed() => changed,
            changed = open_match.changed() => changed,
        };
        if changed.is_err() {
            return;
        }
    }
}

/// Hands each match the recorder finishes, and any finished before the app
/// last stopped, to the jobs.
async fn hand_over_finished(hub: Arc<Hub>, camera: String, root: PathBuf, finished: Arc<Notify>) {
    loop {
        let (hub_now, camera_now, root_now) = (hub.clone(), camera.clone(), root.clone());
        let handed = tokio::task::spawn_blocking(move || hand_over_all(&hub_now, &camera_now, &root_now)).await;
        match handed {
            Ok(Err(e)) => tracing::error!("handing over {camera}'s recordings: {e:#}"),
            Err(e) => tracing::error!("handing over {camera}'s recordings: {e}"),
            Ok(Ok(())) => {}
        }
        finished.notified().await;
    }
}

fn hand_over_all(hub: &Hub, camera: &str, root: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(());
    };
    for entry in entries {
        let dir = entry?.path();
        if dir.join(MANIFEST_FILE).is_file() {
            hand_over(hub, camera, &dir).with_context(|| format!("handing over {}", dir.display()))?;
        }
    }
    Ok(())
}

/// Moves a finished match's recording from the recorder's files, each
/// camera's footage in one file, into the recordings, a file for each
/// segment, and queues it.
fn hand_over(hub: &Hub, camera: &str, dir: &Path) -> Result<()> {
    let match_id = dir.file_name().and_then(|name| name.to_str()).context("a match's directory")?.to_owned();
    let stored: StoredMatch = serde_json::from_slice(&fs::read(dir.join(MANIFEST_FILE))?)?;
    let key = RecordingKey { match_id: match_id.clone(), camera: camera.to_owned() };
    let destination = hub.paths.recording(&key);
    if destination.join(RECORDING_FILE).exists() {
        tracing::warn!("{camera} recorded {match_id} again after it was finished; the later recording is dropped");
        fs::remove_dir_all(dir)?;
        return Ok(());
    }
    for stored_segment in &stored.segments {
        let name = stored_segment.segment.dir_name();
        let segment_dir = destination.join(&name);
        fs::create_dir_all(&segment_dir)?;
        for side in Side::BOTH {
            copy_range(&dir.join(side.file_name()), stored_segment.video[side.index()].clone(), &segment_dir.join(side.file_name()))?;
        }
        if stored.audio {
            fs::copy(dir.join(&name).join(AUDIO_FILE), segment_dir.join(AUDIO_FILE))?;
        }
    }
    hub.submit_recording(camera, stored.manifest(match_id))?;
    fs::remove_dir_all(dir)?;
    Ok(())
}

fn copy_range(from: &Path, range: Range<u64>, to: &Path) -> Result<()> {
    let mut source = File::open(from)?;
    source.seek(SeekFrom::Start(range.start))?;
    let copied = std::io::copy(&mut source.take(range.end - range.start), &mut File::create(to)?)?;
    anyhow::ensure!(copied == range.end - range.start, "{} is cut short", from.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use arctos::Arctos;
    use protocol::{Segment, Span};
    use stitching::geometry::{Calibration, Orientation};
    use stitching::recording::Recording;

    use super::*;
    use crate::account::Account;
    use crate::hub::Paths;
    use crate::settings::Settings;

    /// Frame `n`'s records: a byte for each side, telling frames apart.
    fn records(n: i64) -> [Arc<[u8]>; 2] {
        [Arc::from([(2 * n) as u8]), Arc::from([(2 * n + 1) as u8])]
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_matchs_play_is_handed_to_the_jobs() -> Result<()> {
        let root = std::env::temp_dir().join(format!("bsw-cutting-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = Paths::new(root.clone(), root.join("recordings"))?;
        let arctos = Arctos::from_env()?;
        let account = Account::load(arctos.clone(), paths.account())?;
        let mut settings = Settings::default();
        settings.recording.margins = Margins { before: Duration::ZERO, after: Duration::ZERO };
        let (job_queue, mut jobs) = mpsc::unbounded_channel();
        let hub = Arc::new(Hub::new(paths, arctos, account, settings, job_queue));
        let calibration = Calibration::nominal([Orientation::default(); 2]);
        hub.register("ar-1", IpAddr::from([10, 42, 0, 2]), None, calibration, None, Vec::new());
        let link = hub.link("ar-1").expect("registered");
        let frame = |n: i64| Timestamp(n * rig::frame_micros());
        // The point is frames 60 to 99; keyframes every 56 frames put the
        // footage's start at 56.
        let play = vec![Span { start: frame(60), end: Some(frame(99)) }];
        let guide = |directive, confirmed_at| Feed::Guide { directive, confirmed_at };
        let feed = &link.cutting.feed;
        feed.send(guide(Directive::Record { match_id: "m".to_owned(), play: play.clone() }, frame(0))).await?;
        feed.send(guide(Directive::Finalize { match_id: "m".to_owned(), play }, frame(150))).await?;
        for n in 0..160 {
            let stereo = StereoFrame { timestamp: frame(n), keyframe: n % 56 == 0, records: records(n), after_gap: false };
            feed.send(Feed::Frames(stereo)).await?;
        }
        let order = tokio::time::timeout(Duration::from_secs(10), jobs.recv()).await?.expect("a job");
        assert_eq!(order.key, RecordingKey { match_id: "m".to_owned(), camera: "ar-1".to_owned() });
        let recording = Recording::load(&hub.paths.recording(&order.key))?;
        assert_eq!(recording.manifest.segments, [Segment { start: frame(56), frames: 44 }]);
        let segment = hub.paths.recording(&order.key).join(recording.manifest.segments[0].dir_name());
        let left: Vec<u8> = (56..100).map(|n: i64| (2 * n) as u8).collect();
        assert_eq!(fs::read(segment.join(Side::Left.file_name()))?, left);
        assert!(!hub.paths.cutting("ar-1").join("m").exists(), "the recorder's copy is gone");
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    fn frames(seconds: i64) -> Feed {
        Feed::Frames(StereoFrame {
            timestamp: Timestamp(seconds * 1_000_000),
            keyframe: true,
            records: [Arc::from([0u8]), Arc::from([1u8])],
            after_gap: false,
        })
    }

    fn record(match_id: &str, confirmed_seconds: i64) -> Feed {
        Feed::Guide {
            directive: Directive::Record { match_id: match_id.to_owned(), play: Vec::new() },
            confirmed_at: Timestamp(confirmed_seconds * 1_000_000),
        }
    }

    /// What `inputs` are, briefly: a frame's second or a guide's match.
    fn kinds(inputs: Vec<Input>) -> Vec<String> {
        inputs
            .into_iter()
            .map(|input| match input {
                Input::Frame(frame) => (frame.timestamp.0 / 1_000_000).to_string(),
                Input::Guide { directive, .. } => directive.match_id().unwrap_or("idle").to_owned(),
                Input::Audio(_) => "audio".to_owned(),
            })
            .collect()
    }

    #[test]
    fn a_change_waits_for_the_stream_to_reach_it() {
        let now = tokio::time::Instant::now();
        let mut held = Held { started: now, ..Held::default() };
        assert_eq!(kinds(held.take(Some(frames(10)), now)), ["10"]);
        assert!(held.take(Some(record("a", 12)), now).is_empty(), "the stream is behind it");
        assert_eq!(kinds(held.take(Some(frames(11)), now)), ["11"]);
        assert!(held.take(Some(record("b", 13)), now).is_empty());
        assert_eq!(kinds(held.take(Some(frames(12)), now)), ["a", "12"], "before the frames that reach it");
        assert_eq!(kinds(held.take(Some(frames(14)), now)), ["b", "14"]);
    }

    #[test]
    fn changes_go_ahead_once_the_stream_has_stopped_for_long_enough() {
        let now = tokio::time::Instant::now();
        let mut held = Held { started: now, ..Held::default() };
        assert!(held.take(Some(record("a", 12)), now).is_empty(), "no frames have come yet");
        assert!(held.take(None, now + STREAM_WAIT / 2).is_empty());
        assert_eq!(kinds(held.take(None, now + STREAM_WAIT)), ["a"]);
        held.take(Some(frames(10)), now + STREAM_WAIT);
        assert!(held.take(Some(record("b", 20)), now + STREAM_WAIT).is_empty(), "frames came lately");
    }
}
