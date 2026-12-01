//! How this computer and the cameras are doing, for the Performance pane.
//! This computer is sampled while the pane is open; the cameras report
//! with each poll for their instructions.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nvml_wrapper::Nvml;
use nvml_wrapper::error::NvmlError;
use protocol::{CameraStats, Directive, FrameCounts, Memory, Timestamp};
use sysinfo::System;
use tokio::time::MissedTickBehavior;

use crate::hub::Hub;

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// How far back the shares of frames the cameras lost are measured.
pub const LOSS_WINDOW: Duration = Duration::from_secs(10);
/// How many of a camera's latest points its typical point start delay is
/// taken from.
pub const DELAYED_POINTS: usize = 10;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Performance {
    /// `None` until sampled.
    pub computer: Option<ComputerUsage>,
    /// By camera id.
    pub cameras: BTreeMap<String, CameraUsage>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComputerUsage {
    /// Share of all the cores' time, from 0 to 1.
    pub cpu: f64,
    pub memory: Memory,
    /// None unless NVIDIA's driver is installed.
    pub gpus: Vec<GpuUsage>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuUsage {
    pub name: String,
    /// Share of the time it was busy, from 0 to 1.
    pub busy: f64,
    pub memory: Memory,
}

/// What a camera last reported (see [`CameraStats`]).
#[derive(Clone, Debug, PartialEq)]
pub struct CameraUsage {
    pub cpu: Option<f64>,
    pub memory: Option<Memory>,
    /// Of the disk it keeps recordings on.
    pub disk: Option<Memory>,
    pub temperature: Option<f64>,
    /// See [`CameraStats::buffer`].
    pub buffer: Option<Duration>,
    /// See [`PointDelays::typical`].
    pub point_delay: Option<Duration>,
    /// Indexed by [`protocol::Side::index`], as the sides are shown.
    pub losses: [FrameLoss; 2],
}

impl CameraUsage {
    pub fn new(stats: &CameraStats, losses: [FrameLoss; 2], point_delay: Option<Duration>) -> CameraUsage {
        CameraUsage {
            cpu: stats.cpu,
            memory: stats.memory,
            disk: stats.disk,
            temperature: stats.temperature,
            buffer: stats.buffer,
            point_delay,
            losses,
        }
    }
}

/// Shares (from 0 to 1) of one camera's frames lost over the last
/// [`LOSS_WINDOW`]; `None` while there were none to lose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameLoss {
    pub dropped: Option<f64>,
    /// Of the previews, which the camera didn't encode or the base station
    /// didn't take in time.
    pub previews_dropped: Option<f64>,
}

/// How late the starts of points reach a camera: from a point's start to the
/// camera's first instructions that include it.
#[derive(Default)]
pub struct PointDelays {
    /// The match the camera was last told about, and how many of its points.
    told: Option<(String, usize)>,
    /// Of the latest [`DELAYED_POINTS`] points.
    recent: VecDeque<Duration>,
}

impl PointDelays {
    /// Notes the points of the `directive` a camera is given `now`,
    /// returning the delay of each point that just started, by its number
    /// in the match. Points first heard of already over, or with the
    /// match, don't count: their delay isn't the camera's.
    pub fn tell(&mut self, directive: &Directive, now: Timestamp) -> Vec<(usize, Duration)> {
        let (Directive::Record { match_id, play } | Directive::Finalize { match_id, play }) = directive else {
            return Vec::new();
        };
        let known = match &self.told {
            Some((told_match, count)) if told_match == match_id => *count,
            _ => play.len(),
        };
        self.told = Some((match_id.clone(), play.len()));
        let mut delays = Vec::new();
        for (index, span) in play.iter().enumerate().skip(known) {
            if span.end.is_some() {
                continue;
            }
            let delay = Duration::from_micros(now.micros_since(span.start).max(0) as u64);
            if self.recent.len() == DELAYED_POINTS {
                self.recent.pop_front();
            }
            self.recent.push_back(delay);
            delays.push((index + 1, delay));
        }
        delays
    }

    /// The median of the latest delays; `None` before any.
    pub fn typical(&self) -> Option<Duration> {
        let mut delays: Vec<Duration> = self.recent.iter().copied().collect();
        delays.sort();
        delays.get(delays.len() / 2).copied()
    }
}

/// The frame counts a camera reported over the last [`LOSS_WINDOW`], and
/// the one before, which the losses are measured from.
#[derive(Default)]
pub struct FrameHistory(VecDeque<(Instant, [FrameCounts; 2])>);

impl FrameHistory {
    /// Adds a report, returning each camera's losses over the window up to
    /// it, indexed by [`protocol::Side::index`] as the camera reports them.
    pub fn add(&mut self, now: Instant, counts: [FrameCounts; 2]) -> [FrameLoss; 2] {
        let restarted = self.0.back().is_some_and(|(_, last)| {
            last.iter()
                .zip(&counts)
                .any(|(last, now)| now.captured < last.captured || now.previews < last.previews)
        });
        if restarted {
            self.0.clear();
        }
        self.0.push_back((now, counts));
        while self.0.len() > 1 && now.duration_since(self.0[1].0) >= LOSS_WINDOW {
            self.0.pop_front();
        }
        let (_, first) = self.0.front().expect("just added");
        std::array::from_fn(|side| {
            let (first, last) = (first[side], counts[side]);
            let since = |count: fn(&FrameCounts) -> u64| count(&last).saturating_sub(count(&first));
            FrameLoss {
                dropped: share(since(|c| c.dropped), since(|c| c.captured + c.dropped)),
                previews_dropped: share(since(|c| c.previews_dropped), since(|c| c.previews)),
            }
        })
    }
}

fn share(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| part as f64 / whole as f64)
}

/// Samples this computer's use while the Performance pane is open.
pub async fn track_computer(hub: Arc<Hub>) {
    let mut system = System::new();
    // Loaded the first time the pane opens.
    let mut nvml: Option<Option<Nvml>> = None;
    let mut settings = hub.settings.subscribe();
    let mut ticker = tokio::time::interval(SAMPLE_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        if !settings.borrow_and_update().panes.performance {
            if settings.changed().await.is_err() {
                return;
            }
            continue;
        }
        ticker.tick().await;
        system.refresh_cpu_usage();
        system.refresh_memory();
        let nvml = nvml.get_or_insert_with(|| {
            Nvml::init()
                .inspect_err(|e| tracing::info!("not watching NVIDIA GPUs: {e}"))
                .ok()
        });
        let usage = ComputerUsage {
            cpu: f64::from(system.global_cpu_usage()) / 100.0,
            memory: Memory {
                used: system.used_memory(),
                total: system.total_memory(),
            },
            gpus: nvml.as_ref().map(gpu_usage).unwrap_or_default(),
        };
        hub.performance.send_modify(|performance| performance.computer = Some(usage));
    }
}

fn gpu_usage(nvml: &Nvml) -> Vec<GpuUsage> {
    let count = nvml.device_count().unwrap_or_else(|e| {
        tracing::debug!("counting NVIDIA GPUs: {e}");
        0
    });
    (0..count)
        .filter_map(|index| {
            let usage = || -> Result<GpuUsage, NvmlError> {
                let device = nvml.device_by_index(index)?;
                let memory = device.memory_info()?;
                Ok(GpuUsage {
                    name: device.name()?,
                    busy: f64::from(device.utilization_rates()?.gpu) / 100.0,
                    memory: Memory {
                        used: memory.used,
                        total: memory.total,
                    },
                })
            };
            usage()
                .inspect_err(|e| tracing::debug!("reading GPU {index}'s use: {e}"))
                .ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use protocol::Span;

    use super::*;

    #[test]
    fn a_point_start_delay_runs_from_the_start_to_the_first_instructions_with_it() {
        let mut delays = PointDelays::default();
        let record = |play: Vec<Span>| Directive::Record {
            match_id: "a".to_owned(),
            play,
        };
        let open = |start| Span {
            start: Timestamp(start),
            end: None,
        };
        let over = |start, end| Span {
            start: Timestamp(start),
            end: Some(Timestamp(end)),
        };
        assert!(delays.tell(&record(vec![open(0)]), Timestamp(5_000_000)).is_empty(), "heard with the match");
        assert_eq!(
            delays.tell(&record(vec![over(0, 9), open(10_000_000)]), Timestamp(11_500_000)),
            [(2, Duration::from_millis(1500))]
        );
        assert!(delays.tell(&record(vec![over(0, 9), open(10_000_000)]), Timestamp(12_500_000)).is_empty());
        assert!(
            delays.tell(&record(vec![over(0, 9), over(10, 19), over(20, 29)]), Timestamp(31_000_000)).is_empty(),
            "heard of already over"
        );
        assert_eq!(
            delays.tell(&record(vec![over(0, 9), over(10, 19), over(20, 29), open(40_000_000)]), Timestamp(42_500_000)),
            [(4, Duration::from_millis(2500))]
        );
        assert_eq!(delays.typical(), Some(Duration::from_millis(2500)));
    }

    fn counts(captured: u64, dropped: u64, previews: u64, previews_dropped: u64) -> [FrameCounts; 2] {
        let side = FrameCounts {
            captured,
            dropped,
            previews,
            previews_dropped,
        };
        [side, FrameCounts { dropped: 0, ..side }]
    }

    #[test]
    fn losses_are_measured_over_the_window() {
        let start = Instant::now();
        let second = |seconds: u64| start + Duration::from_secs(seconds);
        let mut history = FrameHistory::default();
        let unmeasured = FrameLoss {
            dropped: None,
            previews_dropped: None,
        };
        assert_eq!(history.add(second(0), counts(0, 0, 0, 0)), [unmeasured; 2]);
        let losses = history.add(second(1), counts(54, 2, 28, 7));
        assert_eq!(losses[0].dropped, Some(2.0 / 56.0));
        assert_eq!(losses[0].previews_dropped, Some(0.25));
        assert_eq!(losses[1].dropped, Some(0.0));
        for seconds in 2..=10 {
            history.add(second(seconds), counts(54 * seconds, 2, 28 * seconds, 7));
        }
        let losses = history.add(second(11), counts(54 * 11 + 2, 2, 28 * 11, 7));
        assert_eq!(losses[0].dropped, Some(0.0), "the drops in the first second are out of the window");
        assert_eq!(losses[0].previews_dropped, Some(0.0));
    }

    #[test]
    fn a_restarted_camera_is_measured_afresh() {
        let start = Instant::now();
        let mut history = FrameHistory::default();
        history.add(start, counts(1000, 0, 500, 0));
        let losses = history.add(start + Duration::from_secs(1), counts(50, 6, 25, 0));
        assert_eq!(losses[0].dropped, None);
        let losses = history.add(start + Duration::from_secs(2), counts(104, 8, 52, 0));
        assert_eq!(losses[0].dropped, Some(2.0 / 56.0));
    }
}
