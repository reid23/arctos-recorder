//! How fast each camera may upload, so the live previews always get what they
//! need: uploads take only what the previews leave of the camera's own link
//! and of its even share of the base station's camera port, less headroom on
//! each for the previews to vary into.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Share of each link kept free of uploads.
const HEADROOM: f64 = 0.1;
/// How long a camera's live traffic is measured over.
const MEASURE: Duration = Duration::from_secs(1);
/// A measurement older than this is of a camera no longer streaming.
const STALE: Duration = Duration::from_secs(5);

/// A camera's live previews and audio, counted as they arrive.
pub struct LiveTraffic(Mutex<Window>);

struct Window {
    started: Instant,
    bytes: u64,
    /// Megabits a second over the last full window, and when it ended.
    last: Option<(f64, Instant)>,
}

impl Default for LiveTraffic {
    fn default() -> Self {
        LiveTraffic(Mutex::new(Window {
            started: Instant::now(),
            bytes: 0,
            last: None,
        }))
    }
}

impl LiveTraffic {
    pub fn add(&self, bytes: u64) {
        let mut window = self.0.lock().unwrap();
        window.bytes += bytes;
        let elapsed = window.started.elapsed();
        if elapsed >= MEASURE {
            let now = Instant::now();
            window.last = Some((window.bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1e6, now));
            window.started = now;
            window.bytes = 0;
        }
    }

    /// Megabits a second over the last second measured, unless the camera
    /// has stopped streaming.
    pub fn megabits(&self) -> Option<f64> {
        let window = self.0.lock().unwrap();
        window.last.filter(|(_, at)| at.elapsed() < STALE).map(|(megabits, _)| megabits)
    }
}

/// Megabits a second a camera may upload, given the speed of its own link
/// and of the camera port when known, its live traffic, and that of the
/// other cameras streaming. `None` when neither speed is known.
pub fn megabits(camera_link: Option<u32>, live: f64, port: Option<u32>, others_live: &[f64]) -> Option<u32> {
    let spare = |megabits: u32| f64::from(megabits) * (1.0 - HEADROOM);
    let own = camera_link.map(|megabits| spare(megabits) - live);
    let share = port.map(|megabits| {
        let all_live = live + others_live.iter().sum::<f64>();
        (spare(megabits) - all_live) / (others_live.len() + 1) as f64
    });
    let budget = [own, share].into_iter().flatten().reduce(f64::min)?;
    Some(budget.max(0.0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cameras_own_link_limits_it_behind_a_fast_port() {
        assert_eq!(megabits(Some(1000), 280.0, Some(10_000), &[280.0; 4]), Some(620));
    }

    #[test]
    fn cameras_share_what_the_previews_leave_of_the_port() {
        assert_eq!(megabits(Some(1000), 270.0, Some(1000), &[270.0]), Some(180));
    }

    #[test]
    fn previews_that_fill_a_link_leave_nothing() {
        assert_eq!(megabits(Some(1000), 950.0, None, &[]), Some(0));
    }

    #[test]
    fn unknown_speeds_leave_uploads_unlimited() {
        assert_eq!(megabits(None, 280.0, None, &[280.0]), None);
    }
}
