//! The camera's stream on its way to the base station.
//!
//! Each message waits in memory until the base station acknowledges it, so
//! one lost with a broken connection is sent again. While more waits than
//! [`MEMORY_LIMIT`] holds, as while the link is slow or down, the oldest
//! spill to files on disk, which survive the camera software restarting.
//! Everything on disk is older than everything in memory, so messages go
//! out oldest first from one or the other. What is older than
//! [`RETENTION`], or doesn't fit on the disk beside [`DISK_RESERVE`], is
//! dropped, oldest first: footage the base station could no longer use.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use futures_util::{Sink, SinkExt};
use protocol::{StreamMessage, Timestamp};

/// Bytes of messages waiting in memory before the oldest spill to disk:
/// some seconds of the stream.
const MEMORY_LIMIT: u64 = 32 << 20;
/// Bytes of messages per file on disk, each read whole to be sent.
const SPILL_FILE_BYTES: u64 = 8 << 20;
/// How long messages wait for the base station before they are dropped.
/// What it catches up on after a lost link it receives some twenty times
/// faster than it was captured, so this much takes it some thirty seconds.
pub const RETENTION: Duration = Duration::from_secs(600);
/// Space kept free on the disk.
const DISK_RESERVE: u64 = 1 << 30;
const SPILL_EXTENSION: &str = "spill";

/// A message of the stream, encoded for the wire.
#[derive(Clone)]
pub struct Entry {
    pub sequence: u64,
    /// Of the frames, or the start of the audio.
    timestamp: Timestamp,
    /// Whether it is a pair of keyframes, which decoding can start from.
    keyframe: bool,
    pub encoded: Bytes,
}

/// Where the next messages to send are.
pub enum Next {
    /// In memory.
    Entries(Vec<Entry>),
    /// In a file on disk, which has those up to and including `last`.
    File { path: PathBuf, last: u64 },
}

pub struct SendQueue {
    dir: PathBuf,
    /// [`MEMORY_LIMIT`] and [`SPILL_FILE_BYTES`], but for tests.
    memory_limit: u64,
    spill_file_bytes: u64,
    state: Mutex<State>,
    added: tokio::sync::Notify,
}

struct State {
    next_sequence: u64,
    /// Oldest first; all newer than every spill file's.
    memory: VecDeque<Entry>,
    memory_bytes: u64,
    /// Oldest first. The last is the one being written.
    spilled: VecDeque<Spilled>,
    writing: Option<File>,
}

/// A file of messages on disk: each a length (u32, little-endian) and the
/// encoded message.
struct Spilled {
    path: PathBuf,
    first: u64,
    last: u64,
    bytes: u64,
    oldest: Timestamp,
}

impl SendQueue {
    /// Takes up the messages left on disk in `dir`, numbering new ones on
    /// from them.
    pub fn open(dir: PathBuf) -> Result<SendQueue> {
        Self::open_with_limits(dir, MEMORY_LIMIT, SPILL_FILE_BYTES)
    }

    fn open_with_limits(dir: PathBuf, memory_limit: u64, spill_file_bytes: u64) -> Result<SendQueue> {
        fs::create_dir_all(&dir)?;
        let mut paths: Vec<PathBuf> = fs::read_dir(&dir)?
            .map(|entry| Ok(entry?.path()))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|path| path.extension().is_some_and(|extension| extension == SPILL_EXTENSION))
            .collect();
        paths.sort();
        let mut spilled = VecDeque::new();
        for path in paths {
            match read_spilled(&path)? {
                Some(file) => spilled.push_back(file),
                None => fs::remove_file(&path)?,
            }
        }
        let next_sequence = spilled.back().map_or(0, |file: &Spilled| file.last + 1);
        if !spilled.is_empty() {
            tracing::info!("{} MB of the stream are waiting on disk", spilled.iter().map(|file| file.bytes).sum::<u64>() >> 20);
        }
        Ok(SendQueue {
            dir,
            memory_limit,
            spill_file_bytes,
            state: Mutex::new(State {
                next_sequence,
                memory: VecDeque::new(),
                memory_bytes: 0,
                spilled,
                writing: None,
            }),
            added: tokio::sync::Notify::new(),
        })
    }

    /// Adds a message to send, spilling the oldest in memory to disk while
    /// they don't fit.
    pub fn push(&self, message: StreamMessage<impl AsRef<[u8]>>) -> Result<()> {
        let (timestamp, keyframe) = match &message {
            StreamMessage::Frames { timestamp, keyframe, .. } => (*timestamp, *keyframe),
            StreamMessage::Audio { start, .. } => (*start, false),
        };
        let mut state = self.state.lock().unwrap();
        let sequence = state.next_sequence;
        state.next_sequence += 1;
        let encoded = Bytes::from(message.encode(sequence));
        state.memory_bytes += encoded.len() as u64;
        state.memory.push_back(Entry { sequence, timestamp, keyframe, encoded });
        while state.memory_bytes > self.memory_limit {
            let oldest = state.memory.pop_front().expect("over the limit, so not empty");
            state.memory_bytes -= oldest.encoded.len() as u64;
            self.spill(&mut state, oldest)?;
        }
        drop(state);
        self.added.notify_one();
        Ok(())
    }

    fn spill(&self, state: &mut State, entry: Entry) -> Result<()> {
        let full = state.spilled.back().is_none_or(|file| file.bytes >= self.spill_file_bytes);
        if full || state.writing.is_none() {
            let path = self.dir.join(format!("{:020}.{SPILL_EXTENSION}", entry.sequence));
            state.writing = Some(OpenOptions::new().create_new(true).append(true).open(&path)?);
            state.spilled.push_back(Spilled {
                path,
                first: entry.sequence,
                last: entry.sequence,
                bytes: 0,
                oldest: entry.timestamp,
            });
            self.drop_expired(state, entry.timestamp)?;
        }
        let mut record = Vec::with_capacity(4 + entry.encoded.len());
        record.extend_from_slice(&(entry.encoded.len() as u32).to_le_bytes());
        record.extend_from_slice(&entry.encoded);
        state.writing.as_mut().expect("opened above").write_all(&record)?;
        let file = state.spilled.back_mut().expect("pushed above");
        file.last = entry.sequence;
        file.bytes += record.len() as u64;
        Ok(())
    }

    /// Drops the oldest files, other than the one being written, while
    /// they are older than [`RETENTION`] before `now` or the disk is short
    /// of [`DISK_RESERVE`].
    fn drop_expired(&self, state: &mut State, now: Timestamp) -> Result<()> {
        while state.spilled.len() > 1 {
            let oldest = state.spilled.front().expect("more than one");
            let expired = now.micros_since(oldest.oldest) > RETENTION.as_micros() as i64;
            let short = available_bytes(&self.dir).is_some_and(|available| available < DISK_RESERVE);
            if !expired && !short {
                break;
            }
            tracing::warn!(
                "dropping the stream's messages {} to {}, which the base station hasn't taken: {}",
                oldest.first,
                oldest.last,
                if expired { "too old" } else { "the disk is full" }
            );
            remove(&oldest.path)?;
            state.spilled.pop_front();
        }
        Ok(())
    }

    /// Forgets the messages up to and including `through`, which the base
    /// station has.
    pub fn acknowledge(&self, through: u64) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        while state.spilled.front().is_some_and(|file| file.last <= through) {
            let file = state.spilled.pop_front().expect("checked");
            if state.spilled.is_empty() {
                state.writing = None;
            }
            remove(&file.path)?;
        }
        while state.memory.front().is_some_and(|entry| entry.sequence <= through) {
            let entry = state.memory.pop_front().expect("checked");
            state.memory_bytes -= entry.encoded.len() as u64;
        }
        Ok(())
    }

    /// Drops what comes before the newest pair of keyframes in memory, or
    /// at least everything on disk.
    pub fn skip_backlog(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let skipped: u64 = state.spilled.iter().map(|file| file.bytes).sum();
        for file in std::mem::take(&mut state.spilled) {
            remove(&file.path)?;
        }
        state.writing = None;
        let newest_keyframe = state.memory.iter().rposition(|entry| entry.keyframe).unwrap_or(0);
        let dropped: Vec<Entry> = state.memory.drain(..newest_keyframe).collect();
        let dropped_bytes: u64 = dropped.iter().map(|entry| entry.encoded.len() as u64).sum();
        state.memory_bytes -= dropped_bytes;
        if skipped + dropped_bytes > 0 {
            tracing::info!("skipped {} MB of the stream the base station doesn't need", (skipped + dropped_bytes) >> 20);
        }
        Ok(())
    }

    /// The oldest message's sequence number, where sending starts over.
    pub fn oldest(&self) -> u64 {
        let state = self.state.lock().unwrap();
        state
            .spilled
            .front()
            .map(|file| file.first)
            .or(state.memory.front().map(|entry| entry.sequence))
            .unwrap_or(state.next_sequence)
    }

    /// Where the messages from sequence number `from` on are, waiting for
    /// one if there are none yet.
    pub async fn next(&self, from: u64) -> Next {
        loop {
            let added = self.added.notified();
            {
                let state = self.state.lock().unwrap();
                if let Some(file) = state.spilled.iter().find(|file| file.last >= from) {
                    return Next::File { path: file.path.clone(), last: file.last };
                }
                let entries: Vec<Entry> =
                    state.memory.iter().filter(|entry| entry.sequence >= from).cloned().collect();
                if !entries.is_empty() {
                    return Next::Entries(entries);
                }
            }
            added.await;
        }
    }

    /// The bytes waiting, and when the oldest frames waiting were captured.
    pub fn backlog(&self) -> protocol::Backlog {
        let state = self.state.lock().unwrap();
        protocol::Backlog {
            bytes: state.memory_bytes + state.spilled.iter().map(|file| file.bytes).sum::<u64>(),
            oldest: state.spilled.front().map(|file| file.oldest).or(state.memory.front().map(|entry| entry.timestamp)),
        }
    }
}

/// The messages of a spilled file with sequence numbers from `from` up to
/// and including `last`; a message cut short ends them.
pub fn read_spilled_messages(path: &Path, from: u64, last: u64) -> Result<Vec<Bytes>> {
    let bytes = Bytes::from(fs::read(path).with_context(|| format!("reading {}", path.display()))?);
    Ok(records(&bytes)
        .filter(|(sequence, _)| (from..=last).contains(sequence))
        .map(|(_, message)| message)
        .collect())
}

/// Each whole record of a spilled file: its sequence number and message.
fn records(bytes: &Bytes) -> impl Iterator<Item = (u64, Bytes)> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        let length = u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize;
        let message = bytes.get(at + 4..at + 4 + length)?;
        let sequence = u64::from_le_bytes(message.get(..8)?.try_into().ok()?);
        let message = bytes.slice(at + 4..at + 4 + length);
        at += 4 + length;
        Some((sequence, message))
    })
}

/// What a spilled file left from before holds; `None` if nothing whole.
/// A message cut short by a crash is cut off.
fn read_spilled(path: &Path) -> Result<Option<Spilled>> {
    let bytes = Bytes::from(fs::read(path)?);
    let mut summary: Option<Spilled> = None;
    let mut whole = 0;
    for (sequence, message) in records(&bytes) {
        whole += 4 + message.len() as u64;
        let timestamp = match StreamMessage::decode(message) {
            Some((_, StreamMessage::Frames { timestamp, .. })) => timestamp,
            Some((_, StreamMessage::Audio { start, .. })) => start,
            None => break,
        };
        match &mut summary {
            Some(summary) => summary.last = sequence,
            None => {
                summary = Some(Spilled { path: path.to_owned(), first: sequence, last: sequence, bytes: 0, oldest: timestamp })
            }
        }
    }
    if whole < bytes.len() as u64 {
        OpenOptions::new().write(true).open(path)?.set_len(whole)?;
    }
    Ok(summary.map(|summary| Spilled { bytes: whole, ..summary }))
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Bytes free on the disk holding `dir`.
fn available_bytes(dir: &Path) -> Option<u64> {
    let path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(dir.as_os_str())).ok()?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a valid C string and `stats` is written in full.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
        return None;
    }
    Some(stats.f_bavail as u64 * stats.f_frsize as u64)
}

/// Sends each message in turn from `from` on into `sink`, until it fails.
pub async fn send_from<S>(queue: &SendQueue, mut from: u64, sink: &mut S) -> Result<()>
where
    S: Sink<Bytes> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    loop {
        let messages = match queue.next(from).await {
            Next::Entries(entries) => entries.into_iter().map(|entry| entry.encoded).collect(),
            Next::File { path, last } => {
                tokio::task::spawn_blocking(move || read_spilled_messages(&path, from, last)).await??
            }
        };
        for message in messages {
            let sequence = u64::from_le_bytes(message[..8].try_into().expect("encoded with a sequence number"));
            if sequence < from {
                continue;
            }
            sink.send(message).await?;
            from = sequence + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("csw-queue-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// Frames `n` at `n` seconds, of `size` bytes a side, a keyframe every
    /// `every`.
    fn frames(n: i64, size: usize, every: i64) -> StreamMessage<Vec<u8>> {
        StreamMessage::Frames {
            timestamp: Timestamp(n * 1_000_000),
            keyframe: n % every == 0,
            after_gap: false,
            records: [vec![n as u8; size], vec![n as u8; size]],
        }
    }

    fn sequences(messages: &[Bytes]) -> Vec<u64> {
        messages.iter().map(|message| StreamMessage::decode(message.clone()).unwrap().0).collect()
    }

    /// Takes messages, failing once it has `limit` of them.
    struct Collect {
        sent: Vec<Bytes>,
        limit: usize,
    }

    impl Sink<Bytes> for Collect {
        type Error = std::io::Error;
        fn poll_ready(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn start_send(mut self: std::pin::Pin<&mut Self>, message: Bytes) -> Result<(), Self::Error> {
            self.sent.push(message);
            Ok(())
        }
        fn poll_flush(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(if self.sent.len() < self.limit { Ok(()) } else { Err(std::io::ErrorKind::Other.into()) })
        }
        fn poll_close(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// The first `count` messages sent from `from` on.
    async fn everything_from(queue: &SendQueue, from: u64, count: usize) -> Vec<Bytes> {
        let mut sink = Collect { sent: Vec::new(), limit: count };
        assert!(send_from(queue, from, &mut sink).await.is_err());
        sink.sent
    }

    #[tokio::test]
    async fn what_memory_cant_hold_spills_to_disk_and_still_goes_out_in_order() -> Result<()> {
        let dir = temp("order");
        let queue = SendQueue::open_with_limits(dir.clone(), 2_000, 5_000)?;
        for n in 0..40 {
            queue.push(frames(n, 100, 4))?;
        }
        let state = queue.state.lock().unwrap();
        assert!(state.memory_bytes <= 2_000);
        assert!(state.spilled.len() >= 2, "spills across files");
        drop(state);
        let sent = everything_from(&queue, 0, 40).await;
        assert_eq!(sequences(&sent), (0..40).collect::<Vec<_>>());
        assert_eq!(queue.backlog().oldest, Some(Timestamp(0)));
        queue.acknowledge(34)?;
        assert_eq!(queue.oldest(), 35);
        assert_eq!(queue.backlog().oldest, Some(Timestamp(35_000_000)));
        assert_eq!(fs::read_dir(&dir)?.count(), 0, "what was spilled has been acknowledged");
        assert_eq!(sequences(&everything_from(&queue, 35, 5).await), [35, 36, 37, 38, 39]);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn messages_left_on_disk_are_taken_up_again_and_numbered_on_from() -> Result<()> {
        let dir = temp("restart");
        {
            let queue = SendQueue::open_with_limits(dir.clone(), 2_000, 5_000)?;
            for n in 0..30 {
                queue.push(frames(n, 100, 4))?;
            }
        }
        // A crash cut the last record of the newest file short.
        let newest = fs::read_dir(&dir)?.map(|entry| entry.unwrap().path()).max().unwrap();
        let length = fs::metadata(&newest)?.len();
        OpenOptions::new().write(true).open(&newest)?.set_len(length - 10)?;
        let queue = SendQueue::open_with_limits(dir.clone(), 2_000, 5_000)?;
        let first_left = queue.oldest();
        assert_eq!(first_left, 0);
        let survivors = queue.state.lock().unwrap().spilled.back().unwrap().last;
        queue.push(frames(100, 10, 4))?;
        let sent = everything_from(&queue, 0, survivors as usize + 2).await;
        let mut expected: Vec<u64> = (0..=survivors).collect();
        expected.push(survivors + 1);
        assert_eq!(sequences(&sent), expected);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn skipping_the_backlog_starts_at_the_newest_keyframe() -> Result<()> {
        let dir = temp("skip");
        let queue = SendQueue::open_with_limits(dir.clone(), 2_000, 5_000)?;
        for n in 0..30 {
            queue.push(frames(n, 100, 4))?;
        }
        queue.skip_backlog()?;
        assert_eq!(queue.oldest(), 28);
        assert_eq!(fs::read_dir(&dir)?.count(), 0);
        assert_eq!(sequences(&everything_from(&queue, 0, 2).await), [28, 29]);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn spilled_messages_older_than_the_retention_are_dropped() -> Result<()> {
        let dir = temp("retention");
        let queue = SendQueue::open_with_limits(dir.clone(), 2_000, 5_000)?;
        // Thirty seconds apart, some twenty to a file.
        let step = 30;
        let mut n = 0;
        while n <= RETENTION.as_secs() as i64 * 2 {
            queue.push(frames(n, 100, 1))?;
            n += step;
        }
        let oldest = queue.backlog().oldest.expect("something waits");
        let newest_file = queue.state.lock().unwrap().spilled.back().unwrap().oldest;
        assert!(oldest > Timestamp(0), "the oldest were dropped");
        assert!(newest_file.micros_since(oldest) <= (RETENTION + Duration::from_secs(30 * 25)).as_micros() as i64);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
