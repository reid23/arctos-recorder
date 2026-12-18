//! Recording without a base station, as the camera's own web page (see
//! [`crate::web`]) says: a session starts, pauses, resumes and stops.
//!
//! A session is recorded as a match whose points are the stretches between
//! starting or resuming and pausing or stopping, into `root/<session id>/`
//! like any match, with a [`SESSION_FILE`] saying when each of those
//! happened and how the camera's clock compared with the controlling
//! device's and with Arctos's. Sessions stay on the camera until deleted:
//! they are not uploaded to a base station. While one is open the camera
//! doesn't connect to a base station, and while a base station is connected
//! none can start.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use crossbeam_channel::Sender;
use protocol::{Directive, Span, Timestamp};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::clock::Clock;
use crate::recorder::{Input, MANIFEST_FILE};
use crate::setup::{self, KeptSetup};

pub const SESSION_FILE: &str = "session.json";

/// What happened to a session, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Start,
    Pause,
    Resume,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEvent {
    pub action: Action,
    /// On the camera's clock.
    pub at: Timestamp,
}

/// Which clock the camera's was set to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockSource {
    Arctos,
    /// The controlling device's own.
    Device,
}

/// The clocks as a device taking control of the camera read them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockReading {
    /// The camera's clock as the reading arrived, before it was set by it.
    pub camera: Timestamp,
    /// The device's clock then.
    pub device: Timestamp,
    /// Arctos's clock then, as the device measured it, if it could.
    pub arctos: Option<Timestamp>,
    /// The round trip of the device's best probe of Arctos's clock.
    pub arctos_round_trip_micros: Option<i64>,
    /// What the camera's clock was set to: nothing while recording, so the
    /// frames recorded keep their order.
    pub set_to: Option<ClockSource>,
}

/// A session's [`SESSION_FILE`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub camera: String,
    pub software_id: Option<String>,
    pub events: Vec<SessionEvent>,
    /// The latest reading before the session started, and every one since.
    pub clock_readings: Vec<ClockReading>,
    /// The rig's calibration and setup as the session started, to stitch
    /// it with.
    pub calibration: serde_json::Value,
    pub setup: Option<serde_json::Value>,
}

/// Where a session is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Recording,
    Paused,
    Stopped,
    /// Left open when the camera software stopped.
    Interrupted,
}

impl Session {
    /// The stretches recorded.
    fn play(&self) -> Vec<Span> {
        let mut play: Vec<Span> = Vec::new();
        for event in &self.events {
            match event.action {
                Action::Start | Action::Resume => play.push(Span {
                    start: event.at,
                    end: None,
                }),
                Action::Pause | Action::Stop => {
                    if let Some(span) = play.last_mut().filter(|span| span.end.is_none()) {
                        span.end = Some(event.at);
                    }
                }
            }
        }
        play
    }

    /// Where it is if it is the open session, or else where it was left.
    fn state(&self, open: bool) -> SessionState {
        match self.events.last().map(|event| event.action) {
            Some(Action::Stop) => SessionState::Stopped,
            _ if !open => SessionState::Interrupted,
            Some(Action::Pause) => SessionState::Paused,
            _ => SessionState::Recording,
        }
    }
}

/// A session as listed on the web page.
#[derive(Clone, Debug, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub state: SessionState,
    pub events: Vec<SessionEvent>,
    /// On the camera's disk.
    pub bytes: u64,
}

pub struct Standalone {
    /// Where recordings are kept.
    pub root: PathBuf,
    pub data_dir: PathBuf,
    pub camera: String,
    pub software_id: Option<String>,
    pub calibration: serde_json::Value,
    pub clock: Arc<Clock>,
    pub recorder: Sender<Input>,
    /// Set while any match is recorded.
    pub recording: Arc<AtomicBool>,
    pub base_connected: watch::Receiver<bool>,
    /// Whether a session is open.
    pub busy: watch::Sender<bool>,
    /// The open session and its id.
    pub open: Mutex<Option<(String, Session)>>,
    /// The newest session, if the camera software stopped while it was
    /// open, until another starts.
    pub interrupted: Mutex<Option<SessionSummary>>,
    pub last_reading: Mutex<Option<ClockReading>>,
}

impl Standalone {
    /// Starts, pauses, resumes or stops the session. The error says why it
    /// can't, for the user.
    pub fn act(&self, action: Action) -> Result<()> {
        let mut open = self.open.lock().unwrap();
        let now = self.clock.now();
        let state = open.as_ref().map(|(_, session)| session.state(true));
        match (action, state) {
            (Action::Start, None) => {
                if *self.base_connected.borrow() {
                    bail!("This camera is connected to a base station, which controls its recording.");
                }
                let id = session_id(&self.camera, now);
                let session = Session {
                    camera: self.camera.clone(),
                    software_id: self.software_id.clone(),
                    events: vec![SessionEvent { action, at: now }],
                    clock_readings: self.last_reading.lock().unwrap().iter().copied().collect(),
                    calibration: self.calibration.clone(),
                    setup: KeptSetup::load(self.data_dir.join(setup::FILE)).current().cloned(),
                };
                std::fs::create_dir_all(self.root.join(&id))?;
                *open = Some((id, session));
                *self.interrupted.lock().unwrap() = None;
                self.busy.send_replace(true);
            }
            (Action::Start, Some(_)) => bail!("A recording is already going."),
            (Action::Pause, Some(SessionState::Recording))
            | (Action::Resume, Some(SessionState::Paused))
            | (Action::Stop, Some(SessionState::Recording | SessionState::Paused)) => {
                let (_, session) = open.as_mut().expect("open");
                session.events.push(SessionEvent { action, at: now });
            }
            (_, None) => bail!("Nothing is being recorded."),
            (_, Some(_)) => bail!("The recording is already {}.", if action == Action::Resume { "going" } else { "paused" }),
        }
        let (id, session) = open.as_ref().expect("open");
        write_session(&self.root.join(id), session)?;
        let directive = match action {
            Action::Stop => Directive::Finalize {
                match_id: id.clone(),
                play: session.play(),
            },
            _ => Directive::Record {
                match_id: id.clone(),
                play: session.play(),
            },
        };
        self.recorder.send(Input::Guide {
            directive,
            confirmed_at: now,
        })?;
        tracing::info!("{action:?} recording {id}");
        if action == Action::Stop {
            *open = None;
            self.busy.send_replace(false);
        }
        Ok(())
    }

    /// Takes the clocks as a device read them on taking control: sets the
    /// camera's to Arctos's, or else the device's, unless recording, and
    /// keeps the reading with the open session.
    pub fn read_clocks(&self, device: Timestamp, arctos: Option<(Timestamp, i64)>) -> Result<ClockReading> {
        let recording = self.recording.load(Ordering::Relaxed);
        let set_to = (!recording).then_some(if arctos.is_some() {
            ClockSource::Arctos
        } else {
            ClockSource::Device
        });
        let reading = ClockReading {
            camera: self.clock.now(),
            device,
            arctos: arctos.map(|(time, _)| time),
            arctos_round_trip_micros: arctos.map(|(_, round_trip)| round_trip),
            set_to,
        };
        if set_to.is_some() {
            let time = reading.arctos.unwrap_or(device);
            self.clock.set_offset(time.0 - Clock::boottime_micros());
            match self.clock.set_system_clock() {
                Ok(Some(off)) => tracing::info!(
                    "set the clock to {}'s; it was {:.1}s off",
                    if reading.arctos.is_some() { "Arctos" } else { "the controlling device" },
                    off as f64 / 1e6
                ),
                Ok(None) => {}
                Err(error) => tracing::warn!("setting the system clock: {error}"),
            }
        }
        *self.last_reading.lock().unwrap() = Some(reading);
        if let Some((id, session)) = self.open.lock().unwrap().as_mut() {
            session.clock_readings.push(reading);
            write_session(&self.root.join(id.as_str()), session)?;
        }
        Ok(reading)
    }

    /// The open session, if any.
    pub fn open_session(&self) -> Option<SessionSummary> {
        let open = self.open.lock().unwrap();
        let (id, session) = open.as_ref()?;
        Some(SessionSummary {
            id: id.clone(),
            state: session.state(true),
            events: session.events.clone(),
            bytes: directory_bytes(&self.root.join(id)),
        })
    }

    /// Every session on the camera, newest first.
    pub fn sessions(&self) -> Result<Vec<SessionSummary>> {
        let open_id = self.open.lock().unwrap().as_ref().map(|(id, _)| id.clone());
        let mut sessions = Vec::new();
        for entry in std::fs::read_dir(&self.root)? {
            let dir = entry?.path();
            let Ok(bytes) = std::fs::read(dir.join(SESSION_FILE)) else {
                continue;
            };
            let Some(id) = dir.file_name().and_then(|name| name.to_str()).map(str::to_owned) else {
                continue;
            };
            let session: Session = serde_json::from_slice(&bytes).with_context(|| format!("reading {id}"))?;
            sessions.push(SessionSummary {
                state: session.state(open_id.as_ref() == Some(&id)),
                events: session.events,
                bytes: directory_bytes(&dir),
                id,
            });
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.events.first().map(|event| event.at)));
        Ok(sessions)
    }

    /// The directory of a session that isn't open, to download or delete.
    pub fn closed_session(&self, id: &str) -> Result<PathBuf> {
        let open = self.open.lock().unwrap();
        if open.as_ref().is_some_and(|(open_id, _)| open_id == id) {
            bail!("Stop the recording first.");
        }
        let dir = self.root.join(id);
        if id.contains(['/', '\\']) || id.starts_with('.') || !dir.join(SESSION_FILE).is_file() {
            bail!("There is no such recording.");
        }
        Ok(dir)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let dir = self.closed_session(id)?;
        std::fs::remove_dir_all(&dir)?;
        self.interrupted.lock().unwrap().take_if(|interrupted| interrupted.id == id);
        tracing::info!("deleted recording {id}");
        Ok(())
    }

    /// The directory of a session to download: one that isn't open, and
    /// that the recorder has finished writing, if it was stopped.
    pub fn downloadable(&self, id: &str) -> Result<PathBuf> {
        let dir = self.closed_session(id)?;
        let session: Session = serde_json::from_slice(&std::fs::read(dir.join(SESSION_FILE))?)?;
        if session.state(false) == SessionState::Stopped && !dir.join(MANIFEST_FILE).is_file() {
            bail!("The recording is still being saved. Try again in a moment.");
        }
        Ok(dir)
    }
}

/// Is what a session is recorded as: the camera and the time it started.
fn session_id(camera: &str, start: Timestamp) -> String {
    let time = chrono::DateTime::from_timestamp_micros(start.0).unwrap_or_default();
    format!("{camera}-{}", time.format("%Y%m%d-%H%M%S"))
}

/// Replaces the session's file whole, so it is never half written.
fn write_session(dir: &Path, session: &Session) -> Result<()> {
    let temp = dir.join(format!("{SESSION_FILE}.new"));
    std::fs::write(&temp, serde_json::to_vec_pretty(session)?)?;
    std::fs::rename(temp, dir.join(SESSION_FILE))?;
    Ok(())
}

/// Bytes the files under `dir` take.
fn directory_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(metadata) if metadata.is_dir() => directory_bytes(&entry.path()),
            Ok(metadata) => metadata.len(),
            Err(_) => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> Timestamp {
        Timestamp(seconds * 1_000_000)
    }

    fn session(actions: &[(Action, i64)]) -> Session {
        Session {
            camera: "ar-1".to_owned(),
            software_id: None,
            events: actions.iter().map(|&(action, seconds)| SessionEvent { action, at: at(seconds) }).collect(),
            clock_readings: Vec::new(),
            calibration: serde_json::Value::Null,
            setup: None,
        }
    }

    #[test]
    fn pauses_divide_a_session_into_the_stretches_recorded() {
        let paused = session(&[(Action::Start, 10), (Action::Pause, 20), (Action::Resume, 30)]);
        assert_eq!(
            paused.play(),
            [
                Span { start: at(10), end: Some(at(20)) },
                Span { start: at(30), end: None },
            ]
        );
        assert_eq!(paused.state(true), SessionState::Recording);
        assert_eq!(paused.state(false), SessionState::Interrupted);

        let stopped = session(&[(Action::Start, 10), (Action::Pause, 20), (Action::Stop, 25)]);
        assert_eq!(stopped.play(), [Span { start: at(10), end: Some(at(20)) }]);
        assert_eq!(stopped.state(false), SessionState::Stopped);
    }

    #[test]
    fn a_session_is_named_for_its_camera_and_start() {
        assert_eq!(session_id("ar-1", Timestamp(1_797_359_065_068_827)), "ar-1-20261215-182425");
    }
}
