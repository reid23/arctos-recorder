//! Where the coded frames and audio go: paired up, to the base station's
//! stream while the camera streams to one, and to the recorder while it
//! records on its own.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender};
use futures_util::{SinkExt, StreamExt};
use protocol::{Acknowledgement, StreamMessage, Welcome};
use recorder::{AudioChunk, CameraFrame, Input, Pairer};
use tokio_tungstenite::tungstenite::{self, Message};

use crate::base::BaseStation;
use crate::queue::{SendQueue, send_from};

/// What the cameras and the microphone capture, once coded.
pub enum Captured {
    Frame(CameraFrame),
    Audio(AudioChunk),
}

/// Pairs each camera's coded frames up and passes them and the audio on, on
/// a thread of its own.
pub fn spawn_dispatch(
    captured: Receiver<Captured>,
    recorder: Sender<Input>,
    recording: Arc<AtomicBool>,
    streaming: Arc<AtomicBool>,
    queue: Arc<SendQueue>,
) {
    std::thread::Builder::new()
        .name("dispatch".into())
        .spawn(move || {
            let error = dispatch(captured, recorder, recording, streaming, &queue).unwrap_err();
            tracing::error!("dispatching coded frames failed: {error:#}");
            std::process::exit(1);
        })
        .expect("spawn dispatch thread");
}

fn dispatch(
    captured: Receiver<Captured>,
    recorder: Sender<Input>,
    recording: Arc<AtomicBool>,
    streaming: Arc<AtomicBool>,
    queue: &SendQueue,
) -> Result<()> {
    let mut pairer = Pairer::default();
    // Whether frames were left out of the stream since the last sent, as
    // while recording without a base station, so the base station's decoder
    // has to wait for a keyframe.
    let mut left_out = false;
    for captured in captured {
        let streams = streaming.load(Ordering::Relaxed);
        let records = recording.load(Ordering::Relaxed);
        match captured {
            Captured::Frame(frame) => {
                for stereo in pairer.push(frame) {
                    if streams {
                        queue.push(StreamMessage::Frames {
                            timestamp: stereo.timestamp,
                            keyframe: stereo.keyframe,
                            after_gap: stereo.after_gap || std::mem::take(&mut left_out),
                            records: stereo.records.clone(),
                        })?;
                    } else {
                        left_out = true;
                    }
                    if records {
                        recorder.send(Input::Frame(stereo))?;
                    }
                }
            }
            Captured::Audio(chunk) => {
                if streams {
                    let pcm: Vec<u8> = chunk.samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
                    queue.push(StreamMessage::Audio { start: chunk.start, pcm })?;
                }
                // The recorder drops audio while it records nothing.
                recorder.send(Input::Audio(chunk))?;
            }
        }
    }
    Err(anyhow!("the coders stopped"))
}

/// Sends the stream to the base station, connecting again whenever the
/// connection fails or the camera registers again.
pub async fn send(base: BaseStation, queue: Arc<SendQueue>) {
    let mut registrations = base.registrations();
    // There is nowhere to send to before the camera first registers.
    if registrations.changed().await.is_err() {
        return;
    }
    loop {
        registrations.mark_unchanged();
        tokio::select! {
            result = stream(&base, &queue) => {
                if let Err(e) = result {
                    tracing::warn!("streaming to the base station: {e:#}");
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            _ = registrations.changed() => {}
        }
    }
}

async fn stream(base: &BaseStation, queue: &Arc<SendQueue>) -> Result<()> {
    let (socket, _) = tokio_tungstenite::connect_async(base.stream_url()).await?;
    let (mut sink, mut incoming) = socket.split();
    let welcome = loop {
        match incoming.next().await.context("the base station hung up")?? {
            Message::Text(text) => break serde_json::from_str::<Welcome>(&text)?,
            _ => continue,
        }
    };
    if welcome.skip_backlog {
        queue.skip_backlog()?;
    }
    let from = queue.oldest();
    tracing::info!("streaming to the base station from message {from}");
    let mut messages = (&mut sink).with(|message| std::future::ready(Ok::<_, tungstenite::Error>(Message::binary(message))));
    let send = send_from(queue, from, &mut messages);
    let acknowledgements = async {
        while let Some(message) = incoming.next().await {
            if let Message::Text(text) = message? {
                let acknowledgement: Acknowledgement = serde_json::from_str(&text)?;
                queue.acknowledge(acknowledgement.through)?;
            }
        }
        Err::<(), _>(anyhow!("the base station hung up"))
    };
    tokio::select! {
        result = send => result,
        result = acknowledgements => result,
    }
}
