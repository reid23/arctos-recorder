//! Restreaming a stitched live preview over RTMP (e.g. to YouTube Live),
//! or to a virtual camera, using `ffmpeg`.

use std::collections::VecDeque;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use protocol::rig;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::encode::LiveEncoding;
use crate::{ffmpeg_program, live};

/// How many of ffmpeg's last error lines say why it stopped.
const ERROR_LINES: usize = 5;

/// An RTMP server and the stream key it gave, kept apart so the key stays
/// out of logs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Destination {
    pub server: String,
    /// Empty if the server's URL needs none.
    pub key: String,
}

impl Destination {
    fn url(&self) -> String {
        if self.key.is_empty() {
            self.server.clone()
        } else {
            format!("{}/{}", self.server.trim_end_matches('/'), self.key)
        }
    }

    fn redact(&self, text: &str) -> String {
        if self.key.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.key, "<stream key>")
        }
    }
}

/// Where ffmpeg reads the stream's audio from.
pub enum Audio<'a> {
    /// Raw PCM (see [`rig::AUDIO_SAMPLE_RATE`]) served in real time at a URL.
    Pcm(&'a str),
    /// The audio track, if any, of an MPEG-TS stream at a URL.
    MpegTs(&'a str),
}

impl Audio<'_> {
    /// ffmpeg arguments for this input. An MPEG-TS stream's timestamps come
    /// from the clock, as for the video, so the two line up. PCM, served in
    /// real time, is timed by its samples: clock timestamps on it come out
    /// about a day from the video's, and the audio is all but dropped.
    pub fn input_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        let (format, url) = match self {
            Audio::Pcm(url) => {
                args.extend(
                    ["-ar", &rig::AUDIO_SAMPLE_RATE.to_string(), "-ac", "1"].map(String::from),
                );
                ("s16le", url)
            }
            Audio::MpegTs(url) => {
                args.extend(["-use_wallclock_as_timestamps", "1"].map(String::from));
                ("mpegts", url)
            }
        };
        args.extend(["-f", format, "-i", url].map(String::from));
        args
    }
}

/// ffmpeg arguments encoding the second input's audio, resampled to keep
/// up with the clock.
pub const AUDIO_OUTPUT_ARGS: [&str; 8] = [
    "-map",
    "1:a?",
    "-c:a",
    "aac",
    "-af",
    "aresample=async=1",
    "-b:a",
    "128k",
];

/// ffmpeg arguments holding the video to `bitrate` megabits a second.
pub fn bitrate_args(bitrate: f64) -> [String; 6] {
    let kilobits = (bitrate * 1000.0).round() as u64;
    [
        "-b:v".to_owned(),
        format!("{kilobits}k"),
        "-maxrate".to_owned(),
        format!("{kilobits}k"),
        "-bufsize".to_owned(),
        format!("{}k", 2 * kilobits),
    ]
}

/// Streams the stitched preview JPEGs, with `audio`, to `destination` at
/// `bitrate` megabits a second until `frames` closes or ffmpeg fails, or
/// (returning `Ok`) until they change size, which the stream can't, so it
/// must be started again.
pub async fn stream(
    destination: &Destination,
    bitrate: f64,
    frames: watch::Receiver<Option<Bytes>>,
    audio: Audio<'_>,
    sent: Arc<AtomicU64>,
) -> Result<()> {
    let fps = live::FPS.to_string();
    let encoding = LiveEncoding::find().await?;
    let ffmpeg = Command::new(ffmpeg_program())
        .args(["-loglevel", "error"])
        .args(encoding.input_args)
        .args([
            "-use_wallclock_as_timestamps",
            "1",
            "-f",
            "mjpeg",
            "-framerate",
            "1000",
            "-i",
            "-",
        ])
        .args(audio.input_args())
        .args(["-map", "0:v"])
        .args(encoding.output_args)
        .args(encoding.constant_bitrate_args)
        .args(["-r", &fps, "-fps_mode", "cfr", "-g", &fps])
        .args(bitrate_args(bitrate))
        .args(AUDIO_OUTPUT_ARGS)
        .args(["-progress", "pipe:2", "-nostats"])
        .args(["-f", "flv"])
        .arg(destination.url())
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting ffmpeg")?;
    tracing::info!("restreaming to {}", destination.server);
    feed(ffmpeg, frames, sent, |errors| destination.redact(errors)).await
}

/// Writes the stitched preview JPEGs to the v4l2loopback `device` (e.g.
/// `/dev/video20`), for programs such as OBS to take as a camera, and
/// `audio` to the PulseAudio sink `audio_sink`, if any, until `frames`
/// closes or ffmpeg fails, or (returning `Ok`) until they change size.
pub async fn to_virtual_camera(
    device: &str,
    audio_sink: Option<&str>,
    frames: watch::Receiver<Option<Bytes>>,
    audio: Audio<'_>,
) -> Result<()> {
    let fps = live::FPS.to_string();
    let mut command = Command::new(ffmpeg_program());
    command
        .args(["-loglevel", "error"])
        .args([
            "-use_wallclock_as_timestamps",
            "1",
            "-f",
            "mjpeg",
            "-framerate",
            "1000",
            "-i",
            "-",
        ]);
    if audio_sink.is_some() {
        command.args(audio.input_args());
    }
    command
        .args(["-map", "0:v", "-r", &fps, "-fps_mode", "cfr", "-pix_fmt", "yuv420p"])
        .args(["-f", "v4l2", device]);
    if let Some(sink) = audio_sink {
        command
            .args(["-map", "1:a", "-af", "aresample=async=1", "-f", "pulse", "-device", sink])
            .arg(sink);
    }
    let ffmpeg = command
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting ffmpeg")?;
    tracing::info!("streaming to the virtual camera {device}");
    feed(ffmpeg, frames, Arc::default(), str::to_owned).await
}

/// Feeds `frames` to `ffmpeg`, which reads them on its standard input, as
/// [`stream`] says. `redact` hides secrets in ffmpeg's errors.
async fn feed(
    mut ffmpeg: Child,
    mut frames: watch::Receiver<Option<Bytes>>,
    sent: Arc<AtomicU64>,
    redact: impl Fn(&str) -> String,
) -> Result<()> {
    let mut stdin = ffmpeg.stdin.take().expect("piped stdin");
    sent.store(0, Ordering::Relaxed);
    let errors = tokio::spawn(last_lines(
        ffmpeg.stderr.take().expect("piped stderr"),
        sent,
    ));
    let mut size = None;
    loop {
        tokio::select! {
            status = ffmpeg.wait() => return Err(failure(status, errors, &redact).await),
            changed = frames.changed() => changed?,
        }
        let jpeg = frames.borrow_and_update().clone();
        if let Some(jpeg) = jpeg {
            let header = turbojpeg::read_header(&jpeg).context("reading a preview's size")?;
            let this = (header.width, header.height);
            if *size.get_or_insert(this) != this {
                tracing::info!("the preview changed size; restarting the restream");
                return Ok(());
            }
            if stdin.write_all(&jpeg).await.is_err() {
                return Err(failure(ffmpeg.wait().await, errors, &redact).await);
            }
        }
    }
}

/// Why ffmpeg stopped: what it last wrote to stderr, or else how it exited.
async fn failure(
    status: std::io::Result<ExitStatus>,
    errors: JoinHandle<VecDeque<String>>,
    redact: impl Fn(&str) -> String,
) -> anyhow::Error {
    let errors = Vec::from(errors.await.unwrap_or_default());
    if errors.is_empty() {
        match status {
            Ok(status) => anyhow!("ffmpeg stopped ({status})"),
            Err(e) => anyhow!("ffmpeg stopped: {e}"),
        }
    } else {
        anyhow!("ffmpeg failed: {}", redact(&errors.join(" / ")))
    }
}

/// The last [`ERROR_LINES`] lines ffmpeg wrote to `stderr` before closing
/// it. Progress lines (`-progress pipe:2`) are not errors; `total_size` is
/// stored in `sent`.
async fn last_lines(stderr: ChildStderr, sent: Arc<AtomicU64>) -> VecDeque<String> {
    let mut lines = BufReader::new(stderr).lines();
    let mut last = VecDeque::with_capacity(ERROR_LINES);
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(bytes) = total_size(&line) {
            let before = sent.swap(bytes, Ordering::Relaxed);
            if before == 0 && bytes > 0 {
                tracing::info!("the restream is sending");
            }
        }
        if is_progress(&line) {
            continue;
        }
        if last.len() == ERROR_LINES {
            last.pop_front();
        }
        last.push_back(line);
    }
    last
}

/// Bytes ffmpeg has written to the restream, from a `-progress` line.
fn total_size(line: &str) -> Option<u64> {
    let value = line.strip_prefix("total_size=")?;
    let bytes: i64 = value.parse().ok()?;
    (bytes >= 0).then_some(bytes as u64)
}

/// Whether `line` is one field of ffmpeg's `-progress` output.
fn is_progress(line: &str) -> bool {
    let Some((key, _)) = line.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_holds_the_stream_to_it() {
        assert_eq!(bitrate_args(4.5), ["-b:v", "4500k", "-maxrate", "4500k", "-bufsize", "9000k"]);
    }

    #[test]
    fn the_key_ends_the_url_but_not_what_is_logged() {
        let destination = Destination {
            server: "rtmp://a.rtmp.youtube.com/live2/".to_owned(),
            key: "abcd-1234".to_owned(),
        };
        assert_eq!(destination.url(), "rtmp://a.rtmp.youtube.com/live2/abcd-1234");
        assert_eq!(
            destination.redact(&format!("Error opening output {}: Input/output error", destination.url())),
            "Error opening output rtmp://a.rtmp.youtube.com/live2/<stream key>: Input/output error"
        );
        let keyless = Destination {
            server: "rtmp://example.org/live/stream".to_owned(),
            key: String::new(),
        };
        assert_eq!(keyless.url(), "rtmp://example.org/live/stream");
        assert_eq!(keyless.redact("Connection refused"), "Connection refused");
    }

    #[test]
    fn progress_counts_bytes_written_and_is_not_an_error() {
        assert_eq!(total_size("total_size=2048"), Some(2048));
        assert_eq!(total_size("total_size=-1"), None);
        assert!(is_progress("total_size=2048"));
        assert!(is_progress("progress=continue"));
        assert!(!is_progress("Error opening output: Input/output error"));
    }
}
