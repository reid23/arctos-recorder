//! Turns a rig's stream of coded frame pairs into per-match recordings of
//! just the play: on the base station, of every camera's stream, and on a
//! camera recording on its own.
//!
//! Frames wait in memory for the buffer interval, or less when memory is
//! short, and are then kept or discarded by the latest confirmation of what
//! is being played. A frame that no confirmation reaches yet is written
//! anyway and cut back out if a later one puts it outside every point, so a
//! long point or a lost link neither fills the memory nor drops footage.
//!
//! Each camera's frames of a match go into one file that is only appended
//! to; a segment is a stretch of it. A new match finalizes the one being
//! recorded: footage the old points cover stays with that match, and the
//! rest goes to the new one, which carries on in the same files.
//!
//! The files are written by a [`Writer`] thread, in order, so a disk that
//! stalls for a moment holds up neither the frames waiting in memory nor the
//! cameras: the frames it has yet to write take memory from the ones waiting.

use std::collections::{BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, Sender, unbounded};
use protocol::{AUDIO_FILE, Directive, Margins, MatchManifest, Segment, Side, Span, Timestamp, rig};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};

mod pairing;

pub use pairing::{Pairer, StereoFrame};

pub const MANIFEST_FILE: &str = "manifest.json";
/// Segments finished so far, written so they can upload before the match ends.
pub const CLOSED_FILE: &str = "closed.json";
/// How often the memory frames may take is measured, and the open match reported.
const MEMORY_INTERVAL: Duration = Duration::from_millis(250);
const REPORT_INTERVAL: Duration = Duration::from_secs(30);

pub enum Input {
    Frame(StereoFrame),
    Audio(AudioChunk),
    /// What to record, and the base-station time of the read it came from.
    Guide { directive: Directive, confirmed_at: Timestamp },
}

pub struct CameraFrame {
    pub side: Side,
    pub timestamp: Timestamp,
    /// Which of the pairs the cameras' frames were matched into as they were
    /// captured it belongs to.
    pub pair: u64,
    pub keyframe: bool,
    /// The coded frame, as a [`scene_codec`] stream record.
    pub record: Arc<[u8]>,
}

pub struct AudioChunk {
    /// Capture time of the first sample.
    pub start: Timestamp,
    pub samples: Vec<i16>,
}

pub struct Recorder {
    /// Each match is recorded into `root/<match id>/`.
    pub root: PathBuf,
    /// Whether the microphone is being captured; matches that start while
    /// it is get an audio track.
    pub audio: Arc<AtomicBool>,
    /// Set while a match is open, so its frames are wanted.
    pub recording: Arc<AtomicBool>,
    /// Woken once a finished segment, or the finished match, is on disk.
    pub finished: Arc<Notify>,
    /// The footage to keep around each point.
    pub margins: watch::Receiver<Margins>,
    /// How long frames wait in memory before they are kept or discarded, as
    /// far as the memory allows.
    pub buffer: watch::Receiver<Duration>,
    /// The match being recorded, if any.
    pub open_match: watch::Sender<Option<OpenMatch>>,
    /// How far apart keyframes may be. Footage can only start at one, so
    /// this much more is kept before each point, and what comes before its
    /// first keyframe left out.
    pub keyframe_span: Duration,
    /// The most bytes frames waiting in memory and the writer's backlog may
    /// take together, given how many they take now.
    pub memory_budget: Box<dyn Fn(u64) -> u64 + Send>,
}

#[derive(Clone)]
pub struct OpenMatch {
    pub match_id: String,
    /// How far back the frames waiting in memory reach.
    pub window: Duration,
}

impl Recorder {
    pub fn spawn(self, inputs: Receiver<Input>) {
        std::thread::Builder::new()
            .name("recorder".into())
            .spawn(move || {
                if let Err(error) = State::new(self, Writer::spawn()).run(inputs) {
                    tracing::error!("recorder failed: {error:#}");
                    std::process::exit(1);
                }
            })
            .expect("spawn recorder thread");
    }
}

/// A match's recording on the camera: in [`CLOSED_FILE`] while it goes on,
/// and in [`MANIFEST_FILE`] once it is finished.
#[derive(Serialize, Deserialize)]
pub struct StoredMatch {
    pub audio: bool,
    pub segments: Vec<StoredSegment>,
}

impl StoredMatch {
    pub fn manifest(&self, match_id: String) -> MatchManifest {
        MatchManifest {
            match_id,
            audio: self.audio,
            segments: self.segments.iter().map(|stored| stored.segment).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredSegment {
    pub segment: Segment,
    /// Its frames in the match directory's [`Side::file_name`] files,
    /// indexed by [`Side::index`]. Its audio, if any, is the [`AUDIO_FILE`]
    /// in its own directory.
    pub video: [Range<u64>; 2],
}

struct State {
    config: Recorder,
    /// Frames waiting in memory to be kept or discarded, oldest first.
    frames: VecDeque<StereoFrame>,
    /// Bytes of coded frames in `frames`.
    memory_bytes: u64,
    /// Most bytes of coded frames `frames` and the writer's backlog may hold
    /// together, from the memory the Pi can spare.
    memory_budget: u64,
    writer: Writer,
    audio: VecDeque<AudioChunk>,
    session: Option<Session>,
    /// Newest confirmation applied to the open match. Frames at or after it
    /// are still undecided.
    confirmed_at: Timestamp,
    /// Matches already finished. A later record of one of them is ignored.
    finished: BTreeSet<String>,
    /// Whether frames were lost since the last keyframe, so the ones coming
    /// can't be decoded until the next.
    broken: bool,
}

/// What to do with a frame whose time is `t`.
#[derive(Debug, PartialEq, Eq)]
enum Fate {
    /// A later confirmation could still cover it, or stop covering it.
    Wait,
    Keep,
    Drop,
}

fn fate(timestamp: Timestamp, play: &[Span], margins: Margins, confirmed_at: Timestamp) -> Fate {
    if timestamp >= confirmed_at {
        return Fate::Wait;
    }
    let mut covered = false;
    for span in play {
        if span.covers(timestamp, margins) {
            covered = true;
        }
    }
    if !covered {
        Fate::Drop
    } else {
        Fate::Keep
    }
}

fn record_bytes(frame: &StereoFrame) -> u64 {
    frame.records.iter().map(|record| record.len() as u64).sum()
}

impl State {
    fn new(config: Recorder, writer: Writer) -> Self {
        State {
            config,
            frames: VecDeque::new(),
            memory_bytes: 0,
            memory_budget: u64::MAX,
            writer,
            audio: VecDeque::new(),
            session: None,
            confirmed_at: Timestamp(0),
            finished: BTreeSet::new(),
            broken: false,
        }
    }

    /// Takes inputs until there are no more.
    fn run(mut self, inputs: Receiver<Input>) -> Result<()> {
        let mut last_report = Instant::now();
        let mut last_measure: Option<Instant> = None;
        while let Ok(input) = inputs.recv() {
            if last_measure.is_none_or(|at| at.elapsed() >= MEMORY_INTERVAL) {
                self.measure_memory();
                last_measure = Some(Instant::now());
            }
            match input {
                Input::Guide { directive, confirmed_at } => self.on_guide(directive, confirmed_at)?,
                Input::Frame(frame) if self.session.is_some() => self.take(frame)?,
                Input::Audio(chunk) if self.session.is_some() => self.audio.push_back(chunk),
                // Stragglers from before the match started or after it ended.
                Input::Frame(_) | Input::Audio(_) => {}
            }
            if last_report.elapsed() >= REPORT_INTERVAL {
                tracing::info!(
                    queued_inputs = inputs.len(),
                    input_capacity = inputs.capacity().unwrap_or(0),
                    held_memory_bytes = self.memory_bytes,
                    unwritten_bytes = self.writer.unwritten_bytes(),
                    memory_budget_bytes = self.memory_budget,
                    held_span_millis = self.held_span().as_millis(),
                    undecided_frames = self.session.as_ref().map_or(0, |session| session.undecided.len()),
                    max_write_micros = self.writer.take_longest_micros(),
                    "recorder pressure"
                );
                last_report = Instant::now();
            }
        }
        Ok(())
    }

    /// Sets what the frames in memory and the writer's backlog may take,
    /// and reports how far back the frames reach.
    fn measure_memory(&mut self) {
        self.memory_budget = (self.config.memory_budget)(self.memory_bytes + self.writer.unwritten_bytes());
        let open_match = self.session.as_ref().map(|session| OpenMatch {
            match_id: session.match_id.clone(),
            window: self.held_span(),
        });
        self.config.open_match.send_replace(open_match);
    }

    /// The footage to keep around each point, with the extra keyframe span
    /// before it.
    fn margins(&self) -> Margins {
        let margins = *self.config.margins.borrow();
        Margins { before: margins.before + self.config.keyframe_span, ..margins }
    }

    fn held_span(&self) -> Duration {
        self.frames.front().zip(self.frames.back()).map_or(Duration::ZERO, |(oldest, newest)| {
            Duration::from_micros(newest.timestamp.micros_since(oldest.timestamp).max(0) as u64)
        })
    }

    fn take(&mut self, frame: StereoFrame) -> Result<()> {
        // After a gap, frames only decode again from a keyframe.
        self.broken = (self.broken || frame.after_gap) && !frame.keyframe;
        if !self.broken {
            self.hold(frame);
        }
        self.release()
    }

    fn hold(&mut self, frame: StereoFrame) {
        self.memory_bytes += record_bytes(&frame);
        self.frames.push_back(frame);
    }

    fn on_guide(&mut self, directive: Directive, confirmed_at: Timestamp) -> Result<()> {
        match directive {
            Directive::Idle => Ok(()),
            Directive::Record { match_id, play } => {
                if self.finished.contains(&match_id) {
                    return Ok(());
                }
                self.record(match_id, play, confirmed_at)
            }
            Directive::Finalize { match_id, play } => {
                if self.session.as_ref().is_none_or(|session| session.match_id != match_id) {
                    return Ok(());
                }
                self.confirm(confirmed_at);
                self.finalize(play)
            }
            Directive::Stop { match_id } => {
                let Some(session) = self.session.as_ref().filter(|session| session.match_id == match_id) else {
                    return Ok(());
                };
                let play = session.play.clone();
                self.confirm(confirmed_at);
                self.finalize(play)
            }
        }
    }

    fn confirm(&mut self, confirmed_at: Timestamp) {
        if confirmed_at > self.confirmed_at {
            self.confirmed_at = confirmed_at;
        }
    }

    fn record(&mut self, match_id: String, play: Vec<Span>, confirmed_at: Timestamp) -> Result<()> {
        if self.session.as_ref().is_some_and(|session| session.match_id != match_id) {
            self.confirm(confirmed_at);
            return self.hand_off(match_id, play);
        }
        if self.session.is_none() {
            // The previous match's confirmation is on whatever clock the base
            // station had then. A step between matches must not decide this one.
            self.confirmed_at = confirmed_at;
            self.start(match_id, play)?;
        } else {
            self.confirm(confirmed_at);
            self.session.as_mut().expect("checked").play = play;
        }
        self.release()
    }

    /// Ends the open match at the current confirmation and starts `match_id`
    /// with the frames the old points do not reach. Those already written
    /// stay where they are: the new match carries on in the same files.
    fn hand_off(&mut self, match_id: String, play: Vec<Span>) -> Result<()> {
        self.close_open_spans();
        let margins = self.margins();
        let covered_until = self
            .session
            .as_ref()
            .expect("a match is open")
            .play
            .iter()
            .map(|span| span.end.expect("closed") + margins.after)
            .max()
            .map_or(Timestamp(i64::MIN), |end| Timestamp(end.0 + 1));
        self.decide_through(covered_until)?;
        let mut old = self.session.take().expect("a match is open");
        let undecided = std::mem::take(&mut old.undecided);
        let last = old.track.last.take();
        if !undecided.is_empty() {
            old.track.flush()?;
            let (from, to) = (old.dir.clone(), self.config.root.join(&match_id));
            self.writer.run(0, move || {
                fs::create_dir_all(&to)?;
                for side in Side::BOTH {
                    fs::hard_link(from.join(side.file_name()), to.join(side.file_name()))?;
                }
                Ok(())
            })?;
        }
        self.finish(old)?;
        self.start(match_id, play)?;
        let session = self.session.as_mut().expect("just started");
        session.undecided = undecided;
        session.track.last = last;
        self.release()
    }

    fn finalize(&mut self, play: Vec<Span>) -> Result<()> {
        self.session.as_mut().expect("an open match").play = play;
        self.close_open_spans();
        self.config.recording.store(false, Ordering::Relaxed);
        self.decide_through(Timestamp(i64::MAX))?;
        let session = self.session.take().expect("an open match");
        self.finish(session)?;
        self.audio.clear();
        Ok(())
    }

    /// Waits for the writer, since it reads back what was written.
    fn start(&mut self, match_id: String, play: Vec<Span>) -> Result<()> {
        tracing::info!("recording match {match_id}");
        self.writer.sync();
        let dir = self.config.root.join(&match_id);
        fs::create_dir_all(&dir)?;
        let stored = match fs::read(dir.join(CLOSED_FILE)) {
            Ok(bytes) => serde_json::from_slice::<StoredMatch>(&bytes)?,
            Err(error) if error.kind() == ErrorKind::NotFound => StoredMatch {
                audio: false,
                segments: Vec::new(),
            },
            Err(error) => return Err(error.into()),
        };
        self.session = Some(Session {
            match_id,
            play,
            audio: stored.audio || self.config.audio.load(Ordering::Relaxed),
            segments: stored.segments,
            track: Track::open(&dir, self.writer.clone())?,
            dir,
            open: None,
            undecided: VecDeque::new(),
        });
        self.config.recording.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Gives an open point an end, so frames after the confirmation can belong
    /// to the next match instead of being covered forever.
    fn close_open_spans(&mut self) {
        let confirmed_at = self.confirmed_at;
        let Some(session) = &mut self.session else {
            return;
        };
        for span in &mut session.play {
            if span.end.is_none() {
                span.end = Some(confirmed_at.max(span.start));
            }
        }
    }


    /// Keeps or discards every frame, written or in memory, that a
    /// confirmation at `confirmed_at` decides.
    fn decide_through(&mut self, confirmed_at: Timestamp) -> Result<()> {
        let margins = self.margins();
        let session = self.session.as_mut().expect("a match is open");
        let before = session.segments.len();
        session.decide(margins, confirmed_at, &mut self.audio)?;
        while let Some(frame) = self.frames.front() {
            let fate = fate(frame.timestamp, &session.play, margins, confirmed_at);
            if fate == Fate::Wait {
                break;
            }
            let frame = self.frames.pop_front().expect("not empty");
            self.memory_bytes -= record_bytes(&frame);
            match fate {
                Fate::Keep => session.keep(frame, &mut self.audio)?,
                Fate::Drop => session.close()?,
                Fate::Wait => unreachable!("checked"),
            }
        }
        if session.segments.len() != before {
            self.notify_finished()?;
        }
        Ok(())
    }

    /// Decides what the latest confirmation reaches, then takes frames out of
    /// memory once they are older than the buffer or don't fit in it beside
    /// the writer's backlog. Waits while the backlog alone doesn't fit.
    fn release(&mut self) -> Result<()> {
        let margins = self.margins();
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        let buffer = *self.config.buffer.borrow();
        let confirmed_at = self.confirmed_at;
        let before = session.segments.len();
        session.decide(margins, confirmed_at, &mut self.audio)?;
        while let Some(oldest) = self.frames.front() {
            let newest = self.frames.back().expect("not empty").timestamp;
            let in_window = (newest.micros_since(oldest.timestamp) as i128) < buffer.as_micros() as i128;
            if in_window && self.memory_bytes + self.writer.unwritten_bytes() <= self.memory_budget {
                break;
            }
            let frame = self.frames.pop_front().expect("not empty");
            self.memory_bytes -= record_bytes(&frame);
            match fate(frame.timestamp, &session.play, margins, confirmed_at) {
                Fate::Keep => session.keep(frame, &mut self.audio)?,
                Fate::Drop => session.close()?,
                Fate::Wait => session.write_undecided(frame)?,
            }
        }
        if session.segments.len() != before {
            self.notify_finished()?;
        }
        while self.writer.unwritten_bytes() > self.memory_budget {
            self.writer.wait(MEMORY_INTERVAL);
            self.measure_memory();
        }
        Ok(())
    }

    /// Wakes whoever waits for finished footage once what's been written so
    /// far is on disk.
    fn notify_finished(&self) -> Result<()> {
        let finished = self.config.finished.clone();
        self.writer.run(0, move || {
            finished.notify_one();
            Ok(())
        })
    }

    fn finish(&mut self, mut session: Session) -> Result<()> {
        session.close()?;
        session.track.flush()?;
        self.finished.insert(session.match_id.clone());
        self.config.open_match.send_replace(None);
        if session.segments.is_empty() {
            tracing::info!("match {} had no recorded footage; discarding", session.match_id);
            let dir = session.dir;
            return self.writer.run(0, move || Ok(fs::remove_dir_all(dir)?));
        }
        tracing::info!(
            "finished match {} with {} segments",
            session.match_id,
            session.segments.len()
        );
        let stored = StoredMatch {
            audio: session.audio,
            segments: session.segments,
        };
        let bytes = serde_json::to_vec(&stored)?;
        let dir = session.dir;
        self.writer.run(0, move || {
            let temp = dir.join(format!("{MANIFEST_FILE}.tmp"));
            fs::write(&temp, bytes)?;
            fs::rename(&temp, dir.join(MANIFEST_FILE))?;
            Ok(())
        })?;
        self.notify_finished()
    }
}

/// The recording of one match in progress.
struct Session {
    match_id: String,
    play: Vec<Span>,
    dir: PathBuf,
    audio: bool,
    segments: Vec<StoredSegment>,
    track: Track,
    open: Option<OpenSegment>,
    /// Frames written before a confirmation reached them, oldest first. All
    /// come after the open segment's.
    undecided: VecDeque<Undecided>,
}

struct OpenSegment {
    segment: Segment,
    video: [Range<u64>; 2],
    audio: Option<AudioFile>,
}

/// A segment's audio file, which the writer opens, writes and closes.
#[derive(Clone, Default)]
struct AudioFile(Arc<Mutex<Option<BufWriter<File>>>>);

struct Undecided {
    timestamp: Timestamp,
    keyframe: bool,
    written: Written,
}

impl Session {
    fn keep(&mut self, frame: StereoFrame, audio: &mut VecDeque<AudioChunk>) -> Result<()> {
        // Footage can only start at a keyframe; what's before it is left out.
        if self.open.is_none() && !frame.keyframe {
            return Ok(());
        }
        let timestamp = frame.timestamp;
        let written = self.track.append(frame, self.open.is_some())?;
        self.extend(timestamp, &written)?;
        self.write_audio_before(timestamp + Duration::from_micros(rig::frame_micros() as u64), audio)
    }

    fn write_undecided(&mut self, frame: StereoFrame) -> Result<()> {
        let (timestamp, keyframe) = (frame.timestamp, frame.keyframe);
        let continues = self.open.is_some() || !self.undecided.is_empty();
        let written = self.track.append(frame, continues)?;
        self.undecided.push_back(Undecided { timestamp, keyframe, written });
        Ok(())
    }

    /// Keeps the undecided frames a confirmation at `confirmed_at` covers
    /// where they were written, and cuts out the ones it doesn't.
    fn decide(&mut self, margins: Margins, confirmed_at: Timestamp, audio: &mut VecDeque<AudioChunk>) -> Result<()> {
        let mut cut = Cut::default();
        while let Some(undecided) = self.undecided.front() {
            match fate(undecided.timestamp, &self.play, margins, confirmed_at) {
                Fate::Wait => break,
                // Footage can only start at a keyframe; what's before it is cut.
                Fate::Keep if self.open.is_none() && !self.undecided.front().expect("not empty").keyframe => {
                    let Undecided { written, .. } = self.undecided.pop_front().expect("not empty");
                    cut.add(&mut self.track, written.start, written.end)?;
                }
                Fate::Keep => {
                    let Undecided { timestamp, written, .. } = self.undecided.pop_front().expect("not empty");
                    if self.open.is_none() {
                        cut.add(&mut self.track, written.start, written.frame)?;
                    }
                    self.extend(timestamp, &written)?;
                    self.write_audio_before(timestamp + Duration::from_micros(rig::frame_micros() as u64), audio)?;
                }
                Fate::Drop => {
                    let Undecided { written, .. } = self.undecided.pop_front().expect("not empty");
                    self.close()?;
                    cut.add(&mut self.track, written.start, written.end)?;
                }
            }
        }
        cut.apply(&mut self.track)
    }

    /// Adds a frame `written` to the open segment, or starts one with it.
    fn extend(&mut self, timestamp: Timestamp, written: &Written) -> Result<()> {
        match &mut self.open {
            Some(open) => {
                open.segment.frames += written.repeats + 1;
                for side in Side::BOTH {
                    open.video[side.index()].end = written.end[side.index()];
                }
            }
            None => {
                let segment = Segment { start: timestamp, frames: 1 };
                let audio = if self.audio {
                    let file = AudioFile::default();
                    let opened = file.clone();
                    let dir = self.dir.join(segment.dir_name());
                    self.track.writer.run(0, move || {
                        fs::create_dir_all(&dir)?;
                        *opened.0.lock().unwrap() = Some(BufWriter::new(File::create(dir.join(AUDIO_FILE))?));
                        Ok(())
                    })?;
                    Some(file)
                } else {
                    None
                };
                self.open = Some(OpenSegment {
                    segment,
                    video: Side::BOTH.map(|side| written.frame[side.index()]..written.end[side.index()]),
                    audio,
                });
            }
        }
        Ok(())
    }

    /// Consumes buffered audio up to `t`, writing whatever falls inside the
    /// open segment.
    fn write_audio_before(&mut self, t: Timestamp, audio: &mut VecDeque<AudioChunk>) -> Result<()> {
        let mut bytes = Vec::new();
        while let Some(chunk) = audio.front_mut() {
            let n = samples_between(chunk.start, t).min(chunk.samples.len());
            if n == 0 {
                break;
            }
            let start = chunk.start;
            let samples: Vec<i16> = chunk.samples.drain(..n).collect();
            chunk.start = start + samples_duration(n);
            if chunk.samples.is_empty() {
                audio.pop_front();
            }
            if let Some(open) = &self.open
                && open.audio.is_some()
            {
                let skip = samples_between(start, open.segment.start).min(n);
                for sample in &samples[skip..] {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
            }
        }
        if let Some(OpenSegment { audio: Some(file), .. }) = &self.open
            && !bytes.is_empty()
        {
            let file = file.clone();
            self.track.writer.run(bytes.len() as u64, move || {
                let mut file = file.0.lock().unwrap();
                file.as_mut().expect("opened before it is written").write_all(&bytes)?;
                Ok(())
            })?;
        }
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        if let Some(open) = self.open.take() {
            if let Some(audio) = open.audio {
                self.track.writer.run(0, move || {
                    if let Some(file) = audio.0.lock().unwrap().take() {
                        file.into_inner()?;
                    }
                    Ok(())
                })?;
            }
            // What closed.json lists has to be in the files, for a recording
            // taken up again after a crash.
            self.track.flush()?;
            self.segments.push(StoredSegment {
                segment: open.segment,
                video: open.video,
            });
            self.write_closed()?;
        }
        Ok(())
    }

    fn write_closed(&self) -> Result<()> {
        let stored = StoredMatch {
            audio: self.audio,
            segments: self.segments.clone(),
        };
        let bytes = serde_json::to_vec(&stored)?;
        let dir = self.dir.clone();
        self.track.writer.run(0, move || {
            let temp = dir.join(format!("{CLOSED_FILE}.tmp"));
            fs::write(&temp, bytes)?;
            fs::rename(temp, dir.join(CLOSED_FILE))?;
            Ok(())
        })
    }
}

fn samples_between(from: Timestamp, to: Timestamp) -> usize {
    let micros = to.micros_since(from).max(0) as u64;
    (micros * rig::AUDIO_SAMPLE_RATE as u64 / 1_000_000) as usize
}

fn samples_duration(samples: usize) -> Duration {
    Duration::from_micros(samples as u64 * 1_000_000 / rig::AUDIO_SAMPLE_RATE as u64)
}

/// Each camera's footage of a match, in files frames are only appended to.
/// A stretch that turns out to be outside every point is cut back out.
struct Track {
    /// Indexed by [`Side::index`]. Only the writer uses them.
    files: Arc<Mutex<[BufWriter<File>; 2]>>,
    /// What the files will be once the writer has caught up.
    lengths: [u64; 2],
    /// The frame appended last, which fills in frames missing before the next.
    last: Option<StereoFrame>,
    writer: Writer,
}

/// Where an appended frame went in each file: from `start`, repeats of the
/// frame before it for frames the camera missed, then from `frame` its own
/// record, up to `end`.
struct Written {
    start: [u64; 2],
    frame: [u64; 2],
    end: [u64; 2],
    repeats: u32,
}

impl Track {
    fn open(dir: &Path, writer: Writer) -> Result<Track> {
        let open = |side: Side| -> Result<File> {
            Ok(OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(side.file_name()))?)
        };
        let files = [open(Side::Left)?, open(Side::Right)?];
        let lengths = [files[0].metadata()?.len(), files[1].metadata()?.len()];
        Ok(Track {
            files: Arc::new(Mutex::new(files.map(|file| BufWriter::with_capacity(1 << 20, file)))),
            lengths,
            last: None,
            writer,
        })
    }

    /// Appends `frame`, after repeats of the last one for the frames missing
    /// between them if it `continues` the last one's stretch.
    fn append(&mut self, frame: StereoFrame, continues: bool) -> Result<Written> {
        let repeats = match &self.last {
            Some(last) if continues => {
                let period = rig::frame_micros();
                ((frame.timestamp.micros_since(last.timestamp) + period / 2) / period - 1).max(0) as u32
            }
            _ => 0,
        };
        let start = self.lengths;
        let mut records = Vec::with_capacity(repeats as usize + 1);
        if repeats > 0 {
            let repeat: Arc<[u8]> = Arc::from(scene_codec::REPEAT_RECORD);
            records.extend(std::iter::repeat_n([repeat.clone(), repeat], repeats as usize));
        }
        records.push(frame.records.clone());
        self.write(records)?;
        let end = self.lengths;
        let frame_start = Side::BOTH.map(|side| end[side.index()] - frame.records[side.index()].len() as u64);
        self.last = Some(frame);
        Ok(Written {
            start,
            frame: frame_start,
            end,
            repeats,
        })
    }

    /// Appends each of `frames`' records to its side's file.
    fn write(&mut self, frames: Vec<[Arc<[u8]>; 2]>) -> Result<()> {
        let mut bytes = 0;
        for records in &frames {
            for side in Side::BOTH {
                let length = records[side.index()].len() as u64;
                self.lengths[side.index()] += length;
                bytes += length;
            }
        }
        let files = self.files.clone();
        self.writer.run(bytes, move || {
            let mut files = files.lock().unwrap();
            for records in &frames {
                for side in Side::BOTH {
                    files[side.index()].write_all(&records[side.index()])?;
                }
            }
            Ok(())
        })
    }

    fn flush(&mut self) -> Result<()> {
        let files = self.files.clone();
        self.writer.run(0, move || {
            for file in files.lock().unwrap().iter_mut() {
                file.flush()?;
            }
            Ok(())
        })
    }

    /// Frees `ranges` of the files: the end of a file is cut off, and
    /// anything before it is punched out, keeping later bytes where they are.
    fn cut(&mut self, ranges: [Range<u64>; 2]) -> Result<()> {
        let at_end = Side::BOTH.map(|side| ranges[side.index()].end == self.lengths[side.index()]);
        for side in Side::BOTH {
            if at_end[side.index()] {
                self.lengths[side.index()] = ranges[side.index()].start;
            }
        }
        let files = self.files.clone();
        self.writer.run(0, move || {
            let mut files = files.lock().unwrap();
            for file in files.iter_mut() {
                file.flush()?;
            }
            for side in Side::BOTH {
                cut_file(files[side.index()].get_ref(), &ranges[side.index()], at_end[side.index()])?;
            }
            Ok(())
        })
    }
}

/// Frees `range` of `file`: cuts it off if it's `at_end`, or else punches
/// it out, keeping later bytes where they are.
fn cut_file(file: &File, range: &Range<u64>, at_end: bool) -> Result<()> {
    if at_end {
        file.set_len(range.start)?;
        return Ok(());
    }
    // SAFETY: fallocate only reads its arguments; the descriptor is open for
    // as long as `file` is borrowed.
    let result = unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            range.start as libc::off_t,
            (range.end - range.start) as libc::off_t,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// Does the recorder's file work in order on a thread of its own, keeping
/// count of the bytes it has yet to write.
#[derive(Clone)]
struct Writer {
    /// None in tests, where the work is done at once.
    jobs: Option<Sender<Job>>,
    backlog: Arc<Backlog>,
}

struct Job {
    bytes: u64,
    work: Box<dyn FnOnce() -> Result<()> + Send>,
}

#[derive(Default)]
struct Backlog {
    unwritten: Mutex<Unwritten>,
    progressed: Condvar,
}

#[derive(Default)]
struct Unwritten {
    jobs: usize,
    bytes: u64,
    /// The longest job since last taken.
    longest_micros: u128,
}

impl Writer {
    fn spawn() -> Writer {
        let (jobs, received) = unbounded::<Job>();
        let backlog = Arc::new(Backlog::default());
        let done = backlog.clone();
        std::thread::Builder::new()
            .name("recorder-writer".into())
            .spawn(move || {
                for job in received {
                    let started = Instant::now();
                    if let Err(error) = (job.work)() {
                        tracing::error!("recorder writer failed: {error:#}");
                        std::process::exit(1);
                    }
                    let mut unwritten = done.unwritten.lock().unwrap();
                    unwritten.jobs -= 1;
                    unwritten.bytes -= job.bytes;
                    unwritten.longest_micros = unwritten.longest_micros.max(started.elapsed().as_micros());
                    done.progressed.notify_all();
                }
            })
            .expect("spawn recorder writer thread");
        Writer {
            jobs: Some(jobs),
            backlog,
        }
    }

    #[cfg(test)]
    fn inline() -> Writer {
        Writer {
            jobs: None,
            backlog: Arc::default(),
        }
    }

    /// Queues `work`, which writes `bytes` of frames or audio.
    fn run(&self, bytes: u64, work: impl FnOnce() -> Result<()> + Send + 'static) -> Result<()> {
        let Some(jobs) = &self.jobs else {
            return work();
        };
        {
            let mut unwritten = self.backlog.unwritten.lock().unwrap();
            unwritten.jobs += 1;
            unwritten.bytes += bytes;
        }
        jobs.send(Job {
            bytes,
            work: Box::new(work),
        })
        .map_err(|_| anyhow!("recorder writer stopped"))
    }

    fn unwritten_bytes(&self) -> u64 {
        self.backlog.unwritten.lock().unwrap().bytes
    }

    /// Waits until a job is done, or `timeout` passes.
    fn wait(&self, timeout: Duration) {
        let unwritten = self.backlog.unwritten.lock().unwrap();
        let _ = self.backlog.progressed.wait_timeout(unwritten, timeout).unwrap();
    }

    /// Waits until every job queued is done.
    fn sync(&self) {
        let mut unwritten = self.backlog.unwritten.lock().unwrap();
        while unwritten.jobs > 0 {
            unwritten = self.backlog.progressed.wait(unwritten).unwrap();
        }
    }

    fn take_longest_micros(&self) -> u128 {
        std::mem::take(&mut self.backlog.unwritten.lock().unwrap().longest_micros)
    }
}

/// Stretches of a [`Track`] to cut out, joined while they are adjacent.
#[derive(Default)]
struct Cut(Option<[Range<u64>; 2]>);

impl Cut {
    /// Adds the bytes of each file from `from` up to `to`.
    fn add(&mut self, track: &mut Track, from: [u64; 2], to: [u64; 2]) -> Result<()> {
        let ranges = Side::BOTH.map(|side| from[side.index()]..to[side.index()]);
        if ranges.iter().all(Range::is_empty) {
            return Ok(());
        }
        match &mut self.0 {
            Some(cut) if Side::BOTH.into_iter().all(|side| cut[side.index()].end == ranges[side.index()].start) => {
                for side in Side::BOTH {
                    cut[side.index()].end = ranges[side.index()].end;
                }
            }
            _ => {
                self.apply(track)?;
                self.0 = Some(ranges);
            }
        }
        Ok(())
    }

    fn apply(&mut self, track: &mut Track) -> Result<()> {
        match self.0.take() {
            Some(ranges) => track.cut(ranges),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    fn at(seconds: i64) -> Timestamp {
        Timestamp(seconds * 1_000_000)
    }

    /// The time of the `n`th frame.
    fn frame(n: i64) -> Timestamp {
        Timestamp(n * rig::frame_micros())
    }

    fn margins() -> Margins {
        Margins {
            before: Duration::from_secs(10),
            after: Duration::from_secs(10),
        }
    }

    fn state(root: &Path, buffer: Duration) -> State {
        let (_margins, margins) = watch::channel(Margins {
            before: Duration::ZERO,
            after: Duration::ZERO,
        });
        let (_buffer, buffer) = watch::channel(buffer);
        State::new(
            Recorder {
                root: root.to_owned(),
                audio: Arc::new(AtomicBool::new(false)),
                recording: Arc::new(AtomicBool::new(false)),
                finished: Arc::new(Notify::new()),
                margins,
                buffer,
                open_match: watch::channel(None).0,
                keyframe_span: Duration::ZERO,
                memory_budget: Box::new(|_| u64::MAX),
            },
            Writer::inline(),
        )
    }

    fn temp(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("recorder-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn record(match_id: &str, play: Vec<Span>) -> Directive {
        Directive::Record {
            match_id: match_id.to_owned(),
            play,
        }
    }

    fn finalize(match_id: &str, play: Vec<Span>) -> Directive {
        Directive::Finalize {
            match_id: match_id.to_owned(),
            play,
        }
    }

    fn span(start: Timestamp, end: Option<Timestamp>) -> Span {
        Span { start, end }
    }

    /// The records of frame `n`: a byte for each side, telling the frames apart.
    fn records(n: i64) -> [Arc<[u8]>; 2] {
        [Arc::from([2 * n as u8]), Arc::from([2 * n as u8 + 1])]
    }

    fn feed(state: &mut State, n: i64) -> Result<()> {
        state.hold(StereoFrame {
            timestamp: frame(n),
            keyframe: true,
            records: records(n),
            after_gap: false,
        });
        state.release()
    }

    fn stored(root: &Path, match_id: &str) -> StoredMatch {
        let bytes = fs::read(root.join(match_id).join(MANIFEST_FILE)).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The left camera's bytes of `segment`.
    fn left(root: &Path, match_id: &str, segment: &StoredSegment) -> Vec<u8> {
        let file = fs::read(root.join(match_id).join(Side::Left.file_name())).unwrap();
        let range = &segment.video[Side::Left.index()];
        file[range.start as usize..range.end as usize].to_vec()
    }

    fn left_bytes(frames: Range<i64>) -> Vec<u8> {
        frames.map(|n| 2 * n as u8).collect()
    }

    #[test]
    fn a_frame_waits_until_it_is_confirmed() {
        let play = [Span {
            start: at(0),
            end: Some(at(10)),
        }];
        assert_eq!(fate(at(5), &play, margins(), at(5)), Fate::Wait);
        assert_eq!(fate(at(5), &play, margins(), at(6)), Fate::Keep);
    }

    #[test]
    fn a_confirmed_open_point_is_kept() {
        let play = [Span { start: at(0), end: None }];
        assert_eq!(fate(at(100), &play, margins(), at(1_000)), Fate::Keep);
    }

    #[test]
    fn a_confirmed_gap_is_discarded() {
        let play = [Span {
            start: at(0),
            end: Some(at(10)),
        }];
        assert_eq!(fate(at(15), &play, margins(), at(40)), Fate::Keep);
        assert_eq!(fate(at(21), &play, margins(), at(40)), Fate::Drop);
    }

    #[test]
    fn idle_does_not_finish_an_open_match() -> Result<()> {
        let root = temp("idle");
        let mut state = state(&root, Duration::from_secs(12));
        state.on_guide(record("a", vec![Span { start: at(0), end: None }]), at(1))?;
        state.on_guide(Directive::Idle, at(2))?;
        assert!(state.session.is_some());
        assert!(!root.join("a").join(MANIFEST_FILE).exists());
        Ok(())
    }

    #[test]
    fn restarting_an_open_match_keeps_its_closed_segments() -> Result<()> {
        let root = temp("restart");
        let directory = root.join("a");
        fs::create_dir_all(&directory)?;
        let segment = StoredSegment {
            segment: Segment {
                start: at(1),
                frames: 2,
            },
            video: [0..2, 0..2],
        };
        fs::write(
            directory.join(CLOSED_FILE),
            serde_json::to_vec(&StoredMatch {
                audio: true,
                segments: vec![segment.clone()],
            })?,
        )?;
        fs::write(directory.join(Side::Left.file_name()), [1, 2])?;

        let mut state = state(&root, Duration::from_secs(12));
        state.start("a".to_owned(), Vec::new())?;
        let session = state.session.as_ref().unwrap();
        assert!(session.audio);
        assert_eq!(session.segments, vec![segment]);
        assert_eq!(session.track.lengths, [2, 0]);
        Ok(())
    }

    #[test]
    fn a_finished_match_is_not_recorded_again() -> Result<()> {
        let root = temp("finished");
        let mut state = state(&root, Duration::from_secs(12));
        let play = vec![Span {
            start: at(0),
            end: Some(at(1)),
        }];
        state.on_guide(record("a", play.clone()), at(1))?;
        state.on_guide(finalize("a", play), at(2))?;
        assert!(state.session.is_none());
        state.on_guide(record("a", vec![Span { start: at(5), end: None }]), at(6))?;
        assert!(state.session.is_none());
        assert!(!root.join("a").exists());
        Ok(())
    }

    #[test]
    fn a_stopped_match_keeps_the_points_it_knows_up_to_the_stop() -> Result<()> {
        let root = temp("stopped");
        let mut state = state(&root, Duration::from_secs(12));
        state.on_guide(record("a", vec![span(frame(0), None)]), frame(0))?;
        for n in 0..10 {
            feed(&mut state, n)?;
        }
        state.on_guide(Directive::Stop { match_id: "b".to_owned() }, frame(5))?;
        assert!(state.session.is_some(), "only the open match is stopped");
        state.on_guide(Directive::Stop { match_id: "a".to_owned() }, frame(5))?;
        assert!(state.session.is_none());
        let stored = stored(&root, "a");
        assert_eq!(stored.segments.len(), 1);
        assert_eq!(left(&root, "a", &stored.segments[0]), left_bytes(0..6));
        state.on_guide(record("a", vec![span(frame(20), None)]), frame(20))?;
        assert!(state.session.is_none(), "a stopped match is not recorded again");
        Ok(())
    }

    #[test]
    fn switching_matches_keeps_frames_the_old_point_does_not_cover() -> Result<()> {
        let root = temp("switch");
        let mut state = state(&root, Duration::from_secs(12));
        state.on_guide(record("a", vec![span(frame(0), Some(frame(1)))]), frame(2))?;
        feed(&mut state, 0)?;
        feed(&mut state, 1)?;
        feed(&mut state, 20)?;
        let play = vec![span(frame(20), Some(frame(21)))];
        state.on_guide(record("b", play.clone()), frame(30))?;
        state.on_guide(finalize("b", play), frame(31))?;
        let old = stored(&root, "a");
        assert_eq!(old.segments.len(), 1);
        assert_eq!(old.segments[0].segment.start, frame(0));
        assert_eq!(left(&root, "a", &old.segments[0]), left_bytes(0..2));
        let new = stored(&root, "b");
        assert_eq!(new.segments.len(), 1);
        assert_eq!(new.segments[0].segment.start, frame(20));
        assert_eq!(left(&root, "b", &new.segments[0]), left_bytes(20..21));
        Ok(())
    }

    #[test]
    fn undecided_frames_are_kept_where_they_were_written() -> Result<()> {
        let root = temp("undecided");
        let mut state = state(&root, Duration::ZERO);
        let play = vec![span(frame(0), None)];
        state.on_guide(record("a", play.clone()), frame(3))?;
        for n in 0..6 {
            feed(&mut state, n)?;
        }
        assert_eq!(state.session.as_ref().unwrap().undecided.len(), 3);
        state.on_guide(record("a", play), frame(10))?;
        assert!(state.session.as_ref().unwrap().undecided.is_empty());
        state.on_guide(finalize("a", vec![span(frame(0), Some(frame(5)))]), frame(11))?;
        let stored = stored(&root, "a");
        assert_eq!(stored.segments.len(), 1);
        assert_eq!(stored.segments[0].segment.frames, 6);
        assert_eq!(left(&root, "a", &stored.segments[0]), left_bytes(0..6));
        Ok(())
    }

    #[test]
    fn undecided_frames_outside_the_points_are_cut_out() -> Result<()> {
        let root = temp("cut");
        let mut state = state(&root, Duration::ZERO);
        state.on_guide(record("a", vec![span(frame(0), None)]), frame(0))?;
        for n in 0..13 {
            feed(&mut state, n)?;
        }
        assert_eq!(state.session.as_ref().unwrap().undecided.len(), 13);
        let play = vec![span(frame(0), Some(frame(2))), span(frame(6), Some(frame(9)))];
        state.on_guide(finalize("a", play), frame(20))?;
        let stored = stored(&root, "a");
        let segments: Vec<_> = stored.segments.iter().map(|stored| stored.segment).collect();
        assert_eq!(
            segments,
            [
                Segment {
                    start: frame(0),
                    frames: 3
                },
                Segment {
                    start: frame(6),
                    frames: 4
                },
            ]
        );
        assert_eq!(left(&root, "a", &stored.segments[0]), left_bytes(0..3));
        assert_eq!(left(&root, "a", &stored.segments[1]), left_bytes(6..10));
        // The frames after the last point are cut off the end; the ones
        // between the points are punched out in place.
        assert_eq!(fs::metadata(root.join("a").join(Side::Left.file_name()))?.len(), 10);
        Ok(())
    }

    #[test]
    fn a_new_match_carries_on_in_the_files_of_the_one_it_replaces() -> Result<()> {
        let root = temp("carry");
        let mut state = state(&root, Duration::ZERO);
        state.on_guide(record("a", vec![span(frame(0), Some(frame(2)))]), frame(0))?;
        for n in 0..10 {
            feed(&mut state, n)?;
        }
        state.on_guide(record("b", vec![span(frame(6), None)]), frame(10))?;
        assert_eq!(state.session.as_ref().unwrap().undecided.len(), 0);
        let play = vec![span(frame(6), Some(frame(9)))];
        state.on_guide(finalize("b", play), frame(11))?;
        let old = stored(&root, "a");
        assert_eq!(old.segments.len(), 1);
        assert_eq!(left(&root, "a", &old.segments[0]), left_bytes(0..3));
        let new = stored(&root, "b");
        assert_eq!(new.segments.len(), 1);
        assert_eq!(new.segments[0].segment.start, frame(6));
        assert_eq!(left(&root, "b", &new.segments[0]), left_bytes(6..10));
        Ok(())
    }

    #[test]
    fn the_writer_works_in_order_and_counts_what_it_has_yet_to_write() -> Result<()> {
        let writer = Writer::spawn();
        let (unblock, blocked) = crossbeam_channel::bounded::<()>(0);
        let done = Arc::new(Mutex::new(Vec::new()));
        let first = done.clone();
        writer.run(5, move || {
            blocked.recv()?;
            first.lock().unwrap().push(1);
            Ok(())
        })?;
        let second = done.clone();
        writer.run(3, move || {
            second.lock().unwrap().push(2);
            Ok(())
        })?;
        assert_eq!(writer.unwritten_bytes(), 8);
        unblock.send(())?;
        writer.sync();
        assert_eq!(*done.lock().unwrap(), [1, 2]);
        assert_eq!(writer.unwritten_bytes(), 0);
        Ok(())
    }

    #[test]
    fn frames_beyond_the_memory_budget_are_decided_early() -> Result<()> {
        let root = temp("budget");
        let mut state = state(&root, Duration::from_secs(10));
        state.memory_budget = 4;
        state.on_guide(record("a", vec![span(frame(0), None)]), frame(100))?;
        for n in 0..5 {
            feed(&mut state, n)?;
        }
        assert_eq!(state.frames.len(), 2);
        assert_eq!(state.held_span(), Duration::from_micros(rig::frame_micros() as u64));
        let session = state.session.as_ref().unwrap();
        assert_eq!(session.open.as_ref().unwrap().segment.frames, 3);
        Ok(())
    }

    /// Each side's frame `n` as its camera thread sends it, with a keyframe
    /// every `every` pairs.
    fn camera_frames(n: i64, every: i64) -> [CameraFrame; 2] {
        Side::BOTH.map(|side| CameraFrame {
            side,
            timestamp: frame(n),
            pair: n as u64,
            keyframe: n % every == 0,
            record: records(n)[side.index()].clone(),
        })
    }

    fn repeat() -> Vec<u8> {
        scene_codec::REPEAT_RECORD.to_vec()
    }

    #[test]
    fn footage_starts_at_a_keyframe_kept_from_a_keyframe_span_before_the_point() -> Result<()> {
        let root = temp("keyframes");
        // Keyframes every fourth frame; the point is frames 6 to 9.
        for (span_frames, first) in [(0, 8), (4, 4)] {
            let mut state = state(&root, Duration::from_secs(12));
            state.config.keyframe_span = Duration::from_micros((span_frames * rig::frame_micros()) as u64);
            let match_id = format!("span{span_frames}");
            let play = vec![span(frame(6), Some(frame(9)))];
            state.on_guide(record(&match_id, play.clone()), frame(0))?;
            let mut pairer = Pairer::default();
            for n in 0..12 {
                for side in camera_frames(n, 4) {
                    for stereo in pairer.push(side) {
                        state.take(stereo)?;
                    }
                }
            }
            state.on_guide(finalize(&match_id, play), frame(20))?;
            let stored = stored(&root, &match_id);
            assert_eq!(stored.segments.len(), 1);
            assert_eq!(stored.segments[0].segment.start, frame(first));
            assert_eq!(left(&root, &match_id, &stored.segments[0]), left_bytes(first..10));
        }
        Ok(())
    }

    #[test]
    fn a_missed_frame_is_a_repeat() -> Result<()> {
        let root = temp("repeat");
        let mut state = state(&root, Duration::from_secs(12));
        let play = vec![span(frame(0), Some(frame(4)))];
        state.on_guide(record("a", play.clone()), frame(0))?;
        for n in [0, 1, 3, 4] {
            feed(&mut state, n)?;
        }
        state.on_guide(finalize("a", play), frame(10))?;
        let stored = stored(&root, "a");
        assert_eq!(stored.segments[0].segment.frames, 5);
        assert_eq!(left(&root, "a", &stored.segments[0]), [vec![0, 2], repeat(), vec![6, 8]].concat());
        Ok(())
    }

    #[test]
    fn after_a_lost_frame_footage_waits_for_a_keyframe() -> Result<()> {
        let root = temp("lost");
        let mut state = state(&root, Duration::from_secs(12));
        let play = vec![span(frame(0), Some(frame(7)))];
        state.on_guide(record("a", play.clone()), frame(0))?;
        let mut pairer = Pairer::default();
        for n in 0..8 {
            for side in camera_frames(n, 4) {
                // The left camera's frame 2 never comes.
                if !(n == 2 && side.side == Side::Left) {
                    for stereo in pairer.push(side) {
                        state.take(stereo)?;
                    }
                }
            }
        }
        state.on_guide(finalize("a", play), frame(10))?;
        let stored = stored(&root, "a");
        assert_eq!(stored.segments.len(), 1);
        assert_eq!(stored.segments[0].segment.frames, 8);
        assert_eq!(left(&root, "a", &stored.segments[0]), [vec![0, 2], repeat(), repeat(), vec![8, 10, 12, 14]].concat());
        Ok(())
    }
}
