//! Joins the left and right frames of each pair the cameras' frames were
//! matched into as they were captured (see [`crate::camera`]).
//!
//! The two sides are coded on threads of their own, so one side's frames
//! can run ahead of the other's; a frame waits for its partner, which is
//! always coming.

use std::collections::BTreeMap;
use std::sync::Arc;

use protocol::{Side, Timestamp};

use crate::recorder::CameraFrame;

pub struct StereoFrame {
    pub timestamp: Timestamp,
    /// Whether both sides' frames are keyframes, so the pair can start a
    /// stretch of footage.
    pub keyframe: bool,
    /// Each side's coded frame record, indexed by [`Side::index`].
    pub records: [Arc<[u8]>; 2],
    /// Whether frames were dropped since the pair before, so frames until
    /// the next keyframe can't be decoded.
    pub after_gap: bool,
}

#[derive(Default)]
pub struct Pairer {
    /// Each side's frames waiting for their partners, by pair.
    pending: [BTreeMap<u64, CameraFrame>; 2],
    /// Whether a frame was dropped since the last pair.
    dropped: bool,
}

impl Pairer {
    /// Adds a frame and returns the pairs now whole, oldest first.
    pub fn push(&mut self, frame: CameraFrame) -> Vec<StereoFrame> {
        self.pending[frame.side.index()].insert(frame.pair, frame);
        let mut pairs = Vec::new();
        loop {
            let heads = Side::BOTH.map(|side| self.pending[side.index()].first_key_value().map(|(&pair, _)| pair));
            match heads {
                [Some(left), Some(right)] if left == right => {
                    let [left, right] = Side::BOTH.map(|side| self.pending[side.index()].pop_first().expect("head exists").1);
                    pairs.push(StereoFrame {
                        timestamp: left.timestamp,
                        keyframe: left.keyframe && right.keyframe,
                        records: [left.record, right.record],
                        after_gap: std::mem::take(&mut self.dropped),
                    });
                }
                // A side's frame of a pair the other side has moved past
                // never gets its partner.
                [Some(left), Some(right)] => {
                    let behind = if left < right { Side::Left } else { Side::Right };
                    let (pair, _) = self.pending[behind.index()].pop_first().expect("head exists");
                    tracing::warn!("dropped {behind:?} frame of pair {pair}, which has no partner");
                    self.dropped = true;
                }
                _ => return pairs,
            }
        }
    }

    /// Forgets frames still waiting: the ones whose partners never came.
    pub fn clear(&mut self) {
        for (side, pending) in Side::BOTH.into_iter().zip(&mut self.pending) {
            if !pending.is_empty() {
                tracing::warn!("dropped {} {side:?} frames without partners", pending.len());
                pending.clear();
                self.dropped = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(side: Side, pair: u64, keyframe: bool) -> CameraFrame {
        CameraFrame {
            side,
            timestamp: Timestamp(pair as i64 * 1000),
            pair,
            keyframe,
            record: Arc::from([pair as u8, side.index() as u8]),
        }
    }

    #[test]
    fn frames_join_their_partners_whichever_side_runs_ahead() {
        let mut pairer = Pairer::default();
        for pair in 0..3 {
            assert!(pairer.push(frame(Side::Left, pair, pair == 0)).is_empty());
        }
        let joined: Vec<_> = (0..3).flat_map(|pair| pairer.push(frame(Side::Right, pair, true))).collect();
        assert_eq!(joined.iter().map(|stereo| stereo.records[1][0]).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(joined.iter().map(|stereo| stereo.keyframe).collect::<Vec<_>>(), [true, false, false]);
    }

    #[test]
    fn a_frame_whose_partner_was_passed_over_is_dropped() {
        let mut pairer = Pairer::default();
        pairer.push(frame(Side::Left, 0, true));
        let joined = pairer.push(frame(Side::Right, 1, true));
        assert!(joined.is_empty());
        let joined = pairer.push(frame(Side::Left, 1, true));
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].records[0][0], 1);
        assert!(joined[0].after_gap);
        pairer.push(frame(Side::Left, 2, false));
        assert!(!pairer.push(frame(Side::Right, 2, false))[0].after_gap);
    }
}
