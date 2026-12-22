//! A camera's stream to the base station: every pair of coded frames and
//! the microphone's audio, over the WebSocket at [`api::stream`].
//!
//! The base station opens with a [`Welcome`]. The camera then sends its
//! stream's messages in order, each as one binary WebSocket message (see
//! [`StreamMessage::encode`]), starting from the oldest the base station
//! hasn't acknowledged. The base station acknowledges what it has taken
//! every so often (see [`Acknowledgement`]). A camera that reconnects sends
//! again what wasn't acknowledged, so the base station drops what it has
//! already taken. Each message's sequence number is one more than the one
//! before, unless messages between them were lost.
//!
//! [`api::stream`]: crate::api::stream

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::Timestamp;

/// Sent by the base station as the stream opens, as JSON text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// Whether the base station has no use for what the camera coded while
    /// they weren't connected, so it should start from its newest keyframe.
    pub skip_backlog: bool,
}

/// Sent by the base station, as JSON text, once it has taken every message
/// up to and including `through`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acknowledgement {
    pub through: u64,
}

/// One message of a camera's stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamMessage<B> {
    /// Both cameras' frames taken together, as `scene_codec` stream
    /// records, indexed by [`Side::index`](crate::Side::index).
    Frames {
        timestamp: Timestamp,
        /// Whether both are keyframes, so decoding can start there.
        keyframe: bool,
        /// Whether frames were lost before these, so frames up to the next
        /// keyframe can't be decoded.
        after_gap: bool,
        records: [B; 2],
    },
    /// Microphone audio, as in [`AUDIO_FILE`](crate::AUDIO_FILE), from
    /// `start`.
    Audio { start: Timestamp, pcm: B },
}

const FRAMES: u8 = 0;
const AUDIO: u8 = 1;
const KEYFRAME_FLAG: u8 = 1;
const AFTER_GAP_FLAG: u8 = 2;

impl<B: AsRef<[u8]>> StreamMessage<B> {
    /// `[sequence: u64][kind: u8]`, then for frames `[timestamp: i64]
    /// [flags: u8][left length: u32][left][right]`, and for audio
    /// `[start: i64][pcm]`. Numbers are little-endian.
    pub fn encode(&self, sequence: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(32 + self.payload_len());
        out.extend_from_slice(&sequence.to_le_bytes());
        match self {
            StreamMessage::Frames { timestamp, keyframe, after_gap, records: [left, right] } => {
                out.push(FRAMES);
                out.extend_from_slice(&timestamp.0.to_le_bytes());
                let flags = if *keyframe { KEYFRAME_FLAG } else { 0 } | if *after_gap { AFTER_GAP_FLAG } else { 0 };
                out.push(flags);
                out.extend_from_slice(&(left.as_ref().len() as u32).to_le_bytes());
                out.extend_from_slice(left.as_ref());
                out.extend_from_slice(right.as_ref());
            }
            StreamMessage::Audio { start, pcm } => {
                out.push(AUDIO);
                out.extend_from_slice(&start.0.to_le_bytes());
                out.extend_from_slice(pcm.as_ref());
            }
        }
        out
    }

    fn payload_len(&self) -> usize {
        match self {
            StreamMessage::Frames { records: [left, right], .. } => left.as_ref().len() + right.as_ref().len(),
            StreamMessage::Audio { pcm, .. } => pcm.as_ref().len(),
        }
    }
}

impl StreamMessage<Bytes> {
    /// Splits an encoded message into its sequence number and message;
    /// `None` if it is malformed.
    pub fn decode(message: Bytes) -> Option<(u64, Self)> {
        let sequence = u64::from_le_bytes(message.get(..8)?.try_into().ok()?);
        let start = Timestamp(i64::from_le_bytes(message.get(9..17)?.try_into().ok()?));
        let decoded = match *message.get(8)? {
            FRAMES => {
                let flags = *message.get(17)?;
                let left_len = u32::from_le_bytes(message.get(18..22)?.try_into().ok()?) as usize;
                let right_start = 22usize.checked_add(left_len).filter(|&end| end <= message.len())?;
                StreamMessage::Frames {
                    timestamp: start,
                    keyframe: flags & KEYFRAME_FLAG != 0,
                    after_gap: flags & AFTER_GAP_FLAG != 0,
                    records: [message.slice(22..right_start), message.slice(right_start..)],
                }
            }
            AUDIO => StreamMessage::Audio { start, pcm: message.slice(17..) },
            _ => return None,
        };
        Some((sequence, decoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_the_wire() {
        let frames = StreamMessage::Frames {
            timestamp: Timestamp(-5),
            keyframe: true,
            after_gap: false,
            records: [Bytes::from_static(b"left"), Bytes::from_static(b"right!")],
        };
        let audio = StreamMessage::Audio { start: Timestamp(1 << 40), pcm: Bytes::from_static(&[1, 2, 3, 4]) };
        for (sequence, message) in [(7, frames), (u64::MAX, audio)] {
            let encoded = Bytes::from(message.encode(sequence));
            assert_eq!(StreamMessage::decode(encoded), Some((sequence, message)));
        }
    }

    #[test]
    fn a_cut_short_message_is_refused() {
        let frames = StreamMessage::Frames {
            timestamp: Timestamp(0),
            keyframe: false,
            after_gap: true,
            records: [Bytes::from_static(b"left"), Bytes::new()],
        };
        let encoded = frames.encode(1);
        assert!(StreamMessage::decode(Bytes::copy_from_slice(&encoded[..24])).is_none());
        assert!(StreamMessage::decode(Bytes::copy_from_slice(&encoded[..5])).is_none());
    }
}
