//! Uploads match recordings to the base station, deleting one once the base
//! station has acknowledged it.
//!
//! Each point uploads once it ends, while the match goes on recording. Uploads
//! keep to the rate the base station allows them, so the live previews get
//! what they need, and wait while the Pi is short on CPU or memory, logging
//! why and for how long.

use std::collections::HashSet;
use std::io::SeekFrom;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context as AnyhowContext, Result};
use protocol::{AUDIO_FILE, MatchManifest, Side, UploadStart};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf, Take};
use tokio::sync::watch;
use tokio::time::Sleep;

use crate::base::BaseStation;
use crate::recorder::{CLOSED_FILE, MANIFEST_FILE, StoredMatch, StoredSegment};
use crate::standalone::SESSION_FILE;
use crate::stats::{Pressure, Shortage};

const RETRY: Duration = Duration::from_secs(10);
/// How often an upload checks whether the Pi can spare it.
const PRESSURE_INTERVAL: Duration = Duration::from_secs(1);
/// How far back an upload's rate is held to its limit, so that time spent
/// paused leaves no burst after it.
const PACING_WINDOW: Duration = Duration::from_secs(1);

pub async fn run(
    base: BaseStation,
    root: PathBuf,
    ready: Arc<tokio::sync::Notify>,
    limit: watch::Receiver<Option<u32>>,
) {
    let mut registrations = base.registrations();
    // Nothing goes anywhere before the camera first registers.
    if registrations.changed().await.is_err() {
        return;
    }
    let mut uploaded = HashSet::new();
    let pressure = Arc::new(Mutex::new(Pressure::new()));
    loop {
        registrations.mark_unchanged();
        tokio::select! {
            result = upload_all(&base, &root, &mut uploaded, &pressure, &limit) => {
                if let Err(e) = result {
                    tracing::warn!("upload failed: {e:#}");
                    tokio::time::sleep(RETRY).await;
                    continue;
                }
            }
            _ = registrations.changed() => {
                tracing::info!("registered again; starting uploads over");
                continue;
            }
        }
        ready.notified().await;
    }
}

async fn upload_all(
    base: &BaseStation,
    root: &Path,
    uploaded: &mut HashSet<PathBuf>,
    pressure: &Arc<Mutex<Pressure>>,
    limit: &watch::Receiver<Option<u32>>,
) -> Result<()> {
    let mut entries = tokio::fs::read_dir(root).await?;
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_type().await?.is_dir() {
            continue;
        }
        let dir = entry.path();
        let Some(match_id) = dir.file_name().and_then(|name| name.to_str()).map(str::to_owned) else {
            continue;
        };
        // Recorded without a base station; kept until deleted.
        if tokio::fs::try_exists(dir.join(SESSION_FILE)).await? {
            continue;
        }
        if tokio::fs::try_exists(dir.join(MANIFEST_FILE)).await? {
            let bytes = tokio::fs::read(dir.join(MANIFEST_FILE)).await?;
            let stored: StoredMatch = serde_json::from_slice(&bytes)?;
            let manifest = stored.manifest(match_id);
            tracing::info!("uploading match {}", manifest.match_id);
            upload_files(base, &manifest, &stored, &dir, uploaded, pressure, limit).await?;
            base.upload_manifest(&manifest).await?;
            tokio::fs::remove_dir_all(&dir).await?;
            uploaded.retain(|path| !path.starts_with(&dir));
            tracing::info!("uploaded match {}", manifest.match_id);
        } else if tokio::fs::try_exists(dir.join(CLOSED_FILE)).await? {
            let bytes = tokio::fs::read(dir.join(CLOSED_FILE)).await?;
            let stored: StoredMatch = serde_json::from_slice(&bytes)?;
            let manifest = stored.manifest(match_id);
            let pending = manifest.files().any(|(segment, file)| {
                !uploaded.contains(&dir.join(segment.dir_name()).join(file))
            });
            if pending {
                tracing::info!("uploading finished segments of match {}", manifest.match_id);
                upload_files(base, &manifest, &stored, &dir, uploaded, pressure, limit).await?;
            }
        }
    }
    Ok(())
}

async fn upload_files(
    base: &BaseStation,
    manifest: &MatchManifest,
    stored: &StoredMatch,
    dir: &Path,
    uploaded: &mut HashSet<PathBuf>,
    pressure: &Arc<Mutex<Pressure>>,
    limit: &watch::Receiver<Option<u32>>,
) -> Result<()> {
    let mut files = Vec::new();
    for (segment, file) in manifest.files() {
        let stored_segment = stored
            .segments
            .iter()
            .find(|stored_segment| stored_segment.segment == segment)
            .expect("the manifest is made from the stored segments");
        let (path, range) = source(dir, stored_segment, file).await?;
        files.push((segment, file, dir.join(segment.dir_name()).join(file), path, range));
    }
    let bytes = files.iter().map(|(_, _, _, _, range)| range.end - range.start).sum();
    if bytes > 0 {
        base.start_upload(&manifest.match_id, &UploadStart { bytes }).await?;
    }
    for (segment, file, key, path, range) in files {
        if uploaded.contains(&key) {
            continue;
        }
        let reader = Throttled::open(&path, range, Arc::clone(pressure), limit.clone()).await?;
        base.upload_file(&manifest.match_id, &segment, file, reader)
            .await
            .with_context(|| format!("upload {}", key.display()))?;
        uploaded.insert(key);
    }
    Ok(())
}

/// Where a segment's `file` is on the camera: its stretch of the match's
/// file for a camera, or its own audio file.
async fn source(dir: &Path, stored: &StoredSegment, file: &str) -> Result<(PathBuf, Range<u64>)> {
    if file == AUDIO_FILE {
        let path = dir.join(stored.segment.dir_name()).join(AUDIO_FILE);
        let length = tokio::fs::metadata(&path)
            .await
            .with_context(|| path.display().to_string())?
            .len();
        return Ok((path, 0..length));
    }
    let side = Side::BOTH
        .into_iter()
        .find(|side| side.file_name() == file)
        .expect("the manifest lists audio and each camera's frames");
    Ok((dir.join(file), stored.video[side.index()].clone()))
}

/// A stretch of a file whose reads keep to the upload limit and wait while
/// the Pi is short on CPU or memory.
struct Throttled {
    file: Take<tokio::fs::File>,
    pressure: Arc<Mutex<Pressure>>,
    /// Megabits a second, as in [`protocol::Instructions::upload_megabits`].
    limit: watch::Receiver<Option<u32>>,
    /// When the current pacing window started, and the bytes read in it.
    window: (Instant, u64),
    last_check: Instant,
    pause: Option<Pin<Box<Sleep>>>,
    /// What the Pi is short of, and since when the upload has waited; logged
    /// as it changes.
    waiting: Option<(Shortage, Instant)>,
}

impl Throttled {
    async fn open(
        path: &Path,
        range: Range<u64>,
        pressure: Arc<Mutex<Pressure>>,
        limit: watch::Receiver<Option<u32>>,
    ) -> Result<Self> {
        let mut file = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("open {}", path.display()))?;
        file.seek(SeekFrom::Start(range.start)).await?;
        let file = file.take(range.end - range.start);
        Ok(Throttled {
            file,
            pressure,
            limit,
            window: (Instant::now(), 0),
            last_check: Instant::now()
                .checked_sub(PRESSURE_INTERVAL)
                .unwrap_or_else(Instant::now),
            pause: None,
            waiting: None,
        })
    }
}

impl AsyncRead for Throttled {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pause.is_some() {
            let ready = {
                let pause = self.pause.as_mut().expect("a pause is in progress");
                matches!(pause.as_mut().poll(context), Poll::Ready(()))
            };
            if !ready {
                return Poll::Pending;
            }
            self.pause = None;
        }
        if self.last_check.elapsed() >= PRESSURE_INTERVAL {
            self.last_check = Instant::now();
            let shortage = self.pressure.lock().unwrap().shortage();
            if let Some(shortage) = shortage {
                let same_reason = self.waiting.is_some_and(|(waiting, _)| {
                    std::mem::discriminant(&waiting) == std::mem::discriminant(&shortage)
                });
                if !same_reason {
                    tracing::info!("pausing an upload; {shortage}");
                    let since = self.waiting.map_or_else(Instant::now, |(_, since)| since);
                    self.waiting = Some((shortage, since));
                }
                let mut pause = Box::pin(tokio::time::sleep(PRESSURE_INTERVAL));
                let _ = pause.as_mut().poll(context);
                self.pause = Some(pause);
                return Poll::Pending;
            }
            if let Some((_, since)) = self.waiting.take() {
                tracing::info!("resuming an upload after {}s paused", since.elapsed().as_secs());
            }
        }
        let limit = *self.limit.borrow();
        if let Some(megabits) = limit {
            if self.window.0.elapsed() >= PACING_WINDOW {
                self.window = (Instant::now(), 0);
            }
            let bytes_per_second = f64::from(megabits) * 1e6 / 8.0;
            let (started, read) = self.window;
            let ahead = read as f64 - bytes_per_second * started.elapsed().as_secs_f64();
            if ahead > 0.0 {
                let wait = if bytes_per_second > 0.0 {
                    Duration::from_secs_f64(ahead / bytes_per_second).min(PACING_WINDOW)
                } else {
                    PACING_WINDOW
                };
                let mut pause = Box::pin(tokio::time::sleep(wait));
                if pause.as_mut().poll(context).is_pending() {
                    self.pause = Some(pause);
                    return Poll::Pending;
                }
            }
        }
        let filled = buffer.filled().len();
        let result = Pin::new(&mut self.file).poll_read(context, buffer);
        self.window.1 += (buffer.filled().len() - filled) as u64;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_only_its_stretch_of_the_file() -> Result<()> {
        let path = std::env::temp_dir().join(format!("csw-upload-{}", std::process::id()));
        tokio::fs::write(&path, b"0123456789").await?;
        let pressure = Arc::new(Mutex::new(Pressure::new()));
        let (_limit, limit) = watch::channel(None);
        let mut reader = Throttled::open(&path, 3..7, pressure, limit).await?;
        let mut read = Vec::new();
        reader.read_to_end(&mut read).await?;
        assert_eq!(read, b"3456");
        Ok(())
    }

    #[tokio::test]
    async fn keeps_to_the_upload_limit() -> Result<()> {
        let path = std::env::temp_dir().join(format!("csw-upload-limit-{}", std::process::id()));
        tokio::fs::write(&path, vec![0; 300_000]).await?;
        let pressure = Arc::new(Mutex::new(Pressure::new()));
        let (_limit, limit) = watch::channel(Some(8));
        let mut reader = Throttled::open(&path, 0..300_000, pressure, limit).await?;
        let started = Instant::now();
        let mut read = Vec::new();
        reader.read_to_end(&mut read).await?;
        assert_eq!(read.len(), 300_000);
        // 8 megabits a second is a megabyte a second.
        assert!(started.elapsed() >= Duration::from_millis(250));
        tokio::fs::remove_file(&path).await?;
        Ok(())
    }
}
