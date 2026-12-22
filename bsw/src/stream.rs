//! Takes in a camera's stream (see [`protocol::stream`]): its frames go to
//! its recording and its live view, and its audio to both and to whoever
//! listens.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use bytes::Bytes;
use protocol::{Acknowledgement, Side, StreamMessage, Timestamp, Welcome};
use recorder::{AudioChunk, StereoFrame};

use crate::cutting::Feed;
use crate::hub::{CameraLink, Hub};

/// How often the camera is told what has been taken, so it can let it go.
const ACKNOWLEDGE_INTERVAL: Duration = Duration::from_millis(250);

/// Where a camera's stream is up to, across its connections.
#[derive(Default)]
pub struct Position {
    /// The last message's sequence number.
    sequence: Option<u64>,
    /// Of the last frames and audio taken: anything not after them is
    /// already taken, sent again because its acknowledgement was lost.
    frames: Option<Timestamp>,
    audio: Option<Timestamp>,
    /// Whether messages were lost since the last frames taken.
    gap: bool,
}

/// What to do with a message.
#[derive(Debug, PartialEq)]
enum Take {
    /// Frames, after frames were lost if `after_gap`.
    Frames { after_gap: bool },
    Audio,
    /// Already taken.
    Again,
}

impl Position {
    fn take(&mut self, sequence: u64, message: &StreamMessage<Bytes>) -> Take {
        // Numbers going back are messages sent again; ones skipped were lost.
        if self.sequence.is_some_and(|last| sequence > last + 1) {
            self.gap = true;
        }
        self.sequence = Some(sequence);
        match message {
            StreamMessage::Frames { timestamp, after_gap, .. } => {
                if self.frames.is_some_and(|last| *timestamp <= last) {
                    return Take::Again;
                }
                self.frames = Some(*timestamp);
                Take::Frames { after_gap: std::mem::take(&mut self.gap) || *after_gap }
            }
            StreamMessage::Audio { start, .. } => {
                if self.audio.is_some_and(|last| *start <= last) {
                    return Take::Again;
                }
                self.audio = Some(*start);
                Take::Audio
            }
        }
    }
}

/// Takes in `camera`'s stream until the connection ends.
pub async fn receive(hub: Arc<Hub>, camera: String, link: Arc<CameraLink>, mut socket: WebSocket) {
    let welcome = Welcome { skip_backlog: hub.skips_backlog(&camera, &link) };
    let Ok(welcome) = serde_json::to_string(&welcome) else {
        return;
    };
    if socket.send(Message::text(welcome)).await.is_err() {
        return;
    }
    tracing::info!("{camera} is streaming");
    let mut acknowledge = tokio::time::interval(ACKNOWLEDGE_INTERVAL);
    let mut acknowledged = None;
    loop {
        let message = tokio::select! {
            message = socket.recv() => message,
            _ = acknowledge.tick() => {
                let through = link.position.lock().unwrap().sequence;
                if let Some(through) = through.filter(|_| through != acknowledged) {
                    let Ok(text) = serde_json::to_string(&Acknowledgement { through }) else {
                        return;
                    };
                    if socket.send(Message::text(text)).await.is_err() {
                        break;
                    }
                    acknowledged = Some(through);
                }
                continue;
            }
        };
        let Some(Ok(message)) = message else {
            break;
        };
        let Message::Binary(message) = message else {
            continue;
        };
        hub.network.camera_received(&camera, message.len() as u64);
        let Some((sequence, message)) = StreamMessage::decode(message) else {
            tracing::warn!("{camera} sent a malformed message");
            break;
        };
        let take = link.position.lock().unwrap().take(sequence, &message);
        let fed = match (take, message) {
            (Take::Again, _) => continue,
            (Take::Frames { after_gap }, StreamMessage::Frames { timestamp, keyframe, records, .. }) => {
                let mut records = records.map(|record| Arc::<[u8]>::from(record.as_ref()));
                if hub.settings.borrow().swaps_sides(&camera) {
                    records.swap(Side::Left.index(), Side::Right.index());
                }
                let frames = StereoFrame { timestamp, keyframe, records, after_gap };
                link.decoding.offer(&frames);
                Feed::Frames(frames)
            }
            (Take::Audio, StreamMessage::Audio { start, pcm }) => {
                let samples = pcm.chunks_exact(2).map(|sample| i16::from_le_bytes([sample[0], sample[1]])).collect();
                let _ = link.audio.send(pcm);
                Feed::Audio(AudioChunk { start, samples })
            }
            (take, _) => unreachable!("{take:?} is of the message it was decided for"),
        };
        if link.cutting.feed.send(fed).await.is_err() {
            break;
        }
    }
    tracing::info!("{camera} stopped streaming");
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use arctos::Arctos;
    use axum::extract::WebSocketUpgrade;
    use futures_util::{SinkExt, StreamExt};
    use stitching::geometry::{Calibration, Orientation};
    use tokio_tungstenite::tungstenite;

    use super::*;
    use crate::account::Account;
    use crate::hub::Paths;
    use crate::settings::Settings;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_camera_is_welcomed_and_what_it_sends_is_acknowledged_and_taken_once() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("bsw-stream-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::new(root.clone(), root.join("recordings"))?;
        let arctos = Arctos::from_env()?;
        let account = Account::load(arctos.clone(), paths.account())?;
        let (job_queue, _jobs) = tokio::sync::mpsc::unbounded_channel();
        let hub = Arc::new(Hub::new(paths, arctos, account, Settings::default(), job_queue));
        let calibration = Calibration::nominal([Orientation::default(); 2]);
        hub.register("ar-1", IpAddr::from([10, 42, 0, 2]), None, calibration, None, Vec::new());
        let link = hub.link("ar-1").expect("registered");
        let mut heard = link.audio.subscribe();
        let (server_hub, server_link) = (hub.clone(), link.clone());
        let app = axum::Router::new().route(
            "/stream",
            axum::routing::get(move |upgrade: WebSocketUpgrade| async move {
                upgrade.on_upgrade(move |socket| receive(server_hub, "ar-1".to_owned(), server_link, socket))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        tokio::spawn(async move { axum::serve(listener, app).await });
        let audio = |sequence: u64, second: i64| {
            let message = StreamMessage::Audio { start: Timestamp(second * 1_000_000), pcm: vec![second as u8, 0] };
            tungstenite::Message::binary(message.encode(sequence))
        };
        let (mut camera, _) = tokio_tungstenite::connect_async(format!("ws://{address}/stream")).await?;
        let welcome: Welcome = match camera.next().await.expect("a welcome")? {
            tungstenite::Message::Text(text) => serde_json::from_str(&text)?,
            other => anyhow::bail!("{other:?} is no welcome"),
        };
        assert!(welcome.skip_backlog, "nothing is being recorded");
        for (sequence, second) in [(0, 1), (1, 2), (1, 2), (2, 3)] {
            camera.send(audio(sequence, second)).await?;
        }
        let acknowledged = loop {
            if let tungstenite::Message::Text(text) = camera.next().await.expect("an acknowledgement")? {
                let acknowledgement: Acknowledgement = serde_json::from_str(&text)?;
                if acknowledgement.through == 2 {
                    break acknowledgement;
                }
            }
        };
        assert_eq!(acknowledged.through, 2);
        let mut taken = Vec::new();
        while let Ok(Ok(pcm)) = tokio::time::timeout(Duration::from_millis(200), heard.recv()).await {
            taken.push(pcm[0]);
        }
        assert_eq!(taken, [1, 2, 3], "the message sent again isn't taken again");
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    fn frames(seconds: i64, after_gap: bool) -> StreamMessage<Bytes> {
        StreamMessage::Frames {
            timestamp: Timestamp(seconds * 1_000_000),
            keyframe: false,
            after_gap,
            records: [Bytes::new(), Bytes::new()],
        }
    }

    fn audio(seconds: i64) -> StreamMessage<Bytes> {
        StreamMessage::Audio { start: Timestamp(seconds * 1_000_000), pcm: Bytes::new() }
    }

    #[test]
    fn what_comes_again_after_reconnecting_is_dropped() {
        let mut position = Position::default();
        assert_eq!(position.take(10, &frames(1, false)), Take::Frames { after_gap: false });
        assert_eq!(position.take(11, &audio(1)), Take::Audio);
        assert_eq!(position.take(12, &frames(2, false)), Take::Frames { after_gap: false });
        // The acknowledgement of 11 and 12 was lost.
        assert_eq!(position.take(11, &audio(1)), Take::Again);
        assert_eq!(position.take(12, &frames(2, false)), Take::Again);
        assert_eq!(position.take(13, &frames(3, false)), Take::Frames { after_gap: false });
    }

    #[test]
    fn frames_after_lost_messages_are_marked() {
        let mut position = Position::default();
        position.take(10, &frames(1, false));
        assert_eq!(position.take(20, &audio(5)), Take::Audio);
        assert_eq!(position.take(21, &frames(5, false)), Take::Frames { after_gap: true }, "messages 11 to 19 were dropped");
        assert_eq!(position.take(22, &frames(6, false)), Take::Frames { after_gap: false });
        assert_eq!(position.take(23, &frames(7, true)), Take::Frames { after_gap: true }, "as the camera says");
    }
}
