//! What the camera reports about itself with each poll for instructions:
//! the Pi's CPU, memory, disk and temperature, how many frames each camera
//! dropped, what of its stream the base station has yet to take, where
//! autofocusing put the lenses, and the network link that reaches the base
//! station. Also logs how loaded the Pi is.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use std::ffi::CString;
use std::net::Ipv4Addr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use protocol::{AutofocusOutcome, CameraStats, FrameCounts, Link, Memory, Side};
use tokio::sync::watch;

use crate::queue::SendQueue;

const CPU_TIMES_FILE: &str = "/proc/stat";
const MEMORY_FILE: &str = "/proc/meminfo";
const TEMPERATURE_FILE: &str = "/sys/class/thermal/thermal_zone0/temp";

/// Running totals of each camera's frames, indexed by [`Side::index`], kept
/// by the capture and encoding threads.
#[derive(Default)]
pub struct FrameCounters([SideCounters; 2]);

#[derive(Default)]
struct SideCounters {
    captured: AtomicU64,
    dropped: AtomicU64,
}

impl FrameCounters {
    /// Counts a frame from the sensor, which missed `dropped` frames since
    /// the last.
    pub fn count_capture(&self, side: Side, dropped: u64) {
        let counters = &self.0[side.index()];
        counters.captured.fetch_add(1, Ordering::Relaxed);
        counters.dropped.fetch_add(dropped, Ordering::Relaxed);
    }

    fn totals(&self) -> [FrameCounts; 2] {
        self.0.each_ref().map(|counters| FrameCounts {
            captured: counters.captured.load(Ordering::Relaxed),
            dropped: counters.dropped.load(Ordering::Relaxed),
        })
    }
}

/// Makes the [`CameraStats`] for each poll.
pub struct Reporter {
    counters: Arc<FrameCounters>,
    autofocus: watch::Receiver<Option<AutofocusOutcome>>,
    queue: Arc<SendQueue>,
    capturing_audio: Arc<AtomicBool>,
    /// Where recordings are kept, whose disk is reported.
    recordings: PathBuf,
    /// When last reported, to measure the CPU's use since.
    cpu_times: Option<CpuTimes>,
}

impl Reporter {
    pub fn new(
        counters: Arc<FrameCounters>,
        autofocus: watch::Receiver<Option<AutofocusOutcome>>,
        queue: Arc<SendQueue>,
        capturing_audio: Arc<AtomicBool>,
        recordings: PathBuf,
    ) -> Reporter {
        Reporter {
            counters,
            autofocus,
            queue,
            capturing_audio,
            recordings,
            cpu_times: read_cpu_times(),
        }
    }

    pub fn stats(&mut self, base_url: &str) -> CameraStats {
        let cpu_times = read_cpu_times();
        let cpu = self
            .cpu_times
            .zip(cpu_times)
            .and_then(|(before, now)| now.busy_share_since(&before));
        self.cpu_times = cpu_times;
        CameraStats {
            cpu,
            memory: read_memory(),
            disk: read_disk(&self.recordings),
            temperature: std::fs::read_to_string(TEMPERATURE_FILE)
                .ok()
                .and_then(|text| parse_temperature(&text)),
            frames: self.counters.totals(),
            autofocus: *self.autofocus.borrow(),
            backlog: self.queue.backlog(),
            link: read_link(base_url),
            capturing_audio: self.capturing_audio.load(Ordering::Relaxed),
        }
    }
}

/// The link carrying traffic to the base station: its byte counters since
/// boot and, when the operating system reports one, its speed.
fn read_link(base_url: &str) -> Option<Link> {
    let table = std::fs::read_to_string("/proc/net/route").ok()?;
    let interface = protocol::route_interface(&table, host_address(base_url))
        .or_else(|| protocol::route_interface(&table, None))?;
    if interface.contains('/') {
        return None;
    }
    let counter = |name: &str| {
        std::fs::read_to_string(format!("/sys/class/net/{interface}/statistics/{name}"))
            .ok()?
            .trim()
            .parse()
            .ok()
    };
    Some(Link {
        megabits: std::fs::read_to_string(format!("/sys/class/net/{interface}/speed"))
            .ok()
            .and_then(|text| link_speed(&text)),
        sent: counter("tx_bytes")?,
        received: counter("rx_bytes")?,
    })
}

fn host_address(url: &str) -> Option<Ipv4Addr> {
    url.split("://")
        .nth(1)?
        .split([':', '/'])
        .next()?
        .parse()
        .ok()
}

/// Megabits a second from `/sys/class/net/<interface>/speed`. Absent for the
/// `-1` that means the speed isn't known.
fn link_speed(text: &str) -> Option<u32> {
    let speed: i64 = text.trim().parse().ok()?;
    (speed > 0).then_some(speed as u32)
}

fn read_memory() -> Option<Memory> {
    parse_memory(&std::fs::read_to_string(MEMORY_FILE).ok()?)
}

/// Bytes in use on the disk holding `path`, out of what it can hold.
pub fn read_disk(path: &Path) -> Option<Memory> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut disk = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a valid C string and `disk` is written by a
    // successful call before it is read.
    if unsafe { libc::statvfs(path.as_ptr(), disk.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: the call succeeded.
    let disk = unsafe { disk.assume_init() };
    let block = disk.f_frsize as u64;
    let total = disk.f_blocks as u64 * block;
    Some(Memory {
        used: total - disk.f_bavail as u64 * block,
        total,
    })
}

/// Bytes the kernel estimates it could hand out without swapping.
pub fn available_memory() -> Option<u64> {
    let memory = read_memory()?;
    Some(memory.total - memory.used)
}

fn read_cpu_times() -> Option<CpuTimes> {
    parse_cpu_times(&std::fs::read_to_string(CPU_TIMES_FILE).ok()?)
}

/// Time all the CPU's cores spent since boot, in clock ticks.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CpuTimes {
    busy: u64,
    /// Idle while a disk read or write was outstanding.
    iowait: u64,
    total: u64,
}

impl CpuTimes {
    fn busy_share_since(&self, earlier: &CpuTimes) -> Option<f64> {
        self.share_since(earlier, |times| times.busy)
    }

    fn iowait_share_since(&self, earlier: &CpuTimes) -> Option<f64> {
        self.share_since(earlier, |times| times.iowait)
    }

    fn share_since(&self, earlier: &CpuTimes, part: impl Fn(&CpuTimes) -> u64) -> Option<f64> {
        let total = self.total.checked_sub(earlier.total).filter(|&total| total > 0)?;
        let part = part(self).checked_sub(part(earlier))?;
        Some(part as f64 / total as f64)
    }
}

/// From the first line of `/proc/stat`: `cpu` then the ticks spent in
/// user, nice, system, idle, iowait, irq, softirq and steal time (and guest
/// time, which user time already includes).
fn parse_cpu_times(stat: &str) -> Option<CpuTimes> {
    let ticks: Vec<u64> = stat
        .lines()
        .next()?
        .strip_prefix("cpu ")?
        .split_whitespace()
        .take(8)
        .map(|field| field.parse().ok())
        .collect::<Option<_>>()?;
    let [_, _, _, idle, iowait, ..] = ticks[..] else {
        return None;
    };
    let total: u64 = ticks.iter().sum();
    Some(CpuTimes {
        busy: total - idle - iowait,
        iowait,
        total,
    })
}

/// From `/proc/meminfo`, whose values are in kibibytes.
fn parse_memory(meminfo: &str) -> Option<Memory> {
    let field = |name: &str| -> Option<u64> {
        let line = meminfo.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?;
        let kibibytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
        Some(kibibytes * 1024)
    };
    let total = field("MemTotal")?;
    Some(Memory {
        used: total.saturating_sub(field("MemAvailable")?),
        total,
    })
}

/// From a thermal zone's `temp`, in thousandths of a degree.
fn parse_temperature(text: &str) -> Option<f64> {
    Some(text.trim().parse::<f64>().ok()? / 1000.0)
}

/// How often [`log_load`] logs, and how often it samples within that.
const LOAD_LOG_INTERVAL: Duration = Duration::from_secs(30);
const LOAD_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// Logs, every [`LOAD_LOG_INTERVAL`], the CPU's average and busiest second,
/// the share of the time waiting on the disk, and the least memory
/// available, so a tournament's logs show how much the Pi had to spare.
pub async fn log_load() {
    let mut ticks = tokio::time::interval(LOAD_SAMPLE_INTERVAL);
    let mut start: Option<(tokio::time::Instant, CpuTimes)> = None;
    let mut previous: Option<CpuTimes> = None;
    let mut busiest: f64 = 0.0;
    let mut least_memory = u64::MAX;
    loop {
        let tick = ticks.tick().await;
        let Some(now) = read_cpu_times() else {
            continue;
        };
        if let Some(share) = previous.and_then(|previous| now.busy_share_since(&previous)) {
            busiest = busiest.max(share);
        }
        previous = Some(now);
        if let Some(available) = available_memory() {
            least_memory = least_memory.min(available);
        }
        let Some((started, first)) = start else {
            start = Some((tick, now));
            continue;
        };
        if tick - started < LOAD_LOG_INTERVAL {
            continue;
        }
        tracing::info!(
            "load: CPU {:.0}% on average, {:.0}% in the busiest second; waiting on the disk {:.1}% of the time; \
             at least {} MiB of memory available",
            now.busy_share_since(&first).unwrap_or(0.0) * 100.0,
            busiest * 100.0,
            now.iowait_share_since(&first).unwrap_or(0.0) * 100.0,
            least_memory >> 20,
        );
        start = Some((tick, now));
        busiest = 0.0;
        least_memory = u64::MAX;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_cpus_busy_share() {
        let before = parse_cpu_times(
            "cpu  100 5 50 800 20 3 2 0 0 0\ncpu0 25 1 12 200 5 1 0 0 0 0\nintr 12345\n",
        )
        .unwrap();
        let after = parse_cpu_times("cpu  160 5 70 900 40 3 2 0 0 0\n").unwrap();
        assert_eq!(before, CpuTimes { busy: 160, iowait: 20, total: 980 });
        assert_eq!(after.iowait_share_since(&before), Some(20.0 / 200.0));
        assert_eq!(after.busy_share_since(&before), Some(80.0 / 200.0));
        assert_eq!(before.busy_share_since(&before), None);
        assert_eq!(parse_cpu_times("intr 12345\n"), None);
    }

    #[test]
    fn reads_memory_in_use() {
        let meminfo = "MemTotal:        8245440 kB\nMemFree:         1000000 kB\nMemAvailable:    6197440 kB\n";
        assert_eq!(
            parse_memory(meminfo),
            Some(Memory {
                used: 2_048_000 * 1024,
                total: 8_245_440 * 1024,
            })
        );
        assert_eq!(parse_memory("MemTotal:        8245440 kB\n"), None);
    }

    #[test]
    fn reads_the_temperature() {
        assert_eq!(parse_temperature("76550\n"), Some(76.55));
        assert_eq!(parse_temperature(""), None);
    }

    #[test]
    fn counts_frames_by_side() {
        let counters = FrameCounters::default();
        counters.count_capture(Side::Left, 0);
        counters.count_capture(Side::Left, 2);
        counters.count_capture(Side::Right, 0);
        assert_eq!(
            counters.totals(),
            [FrameCounts { captured: 2, dropped: 2 }, FrameCounts { captured: 1, dropped: 0 }]
        );
    }

    #[test]
    fn an_unknown_link_speed_is_left_out() {
        assert_eq!(link_speed("1000\n"), Some(1000));
        assert_eq!(link_speed("-1\n"), None);
        assert_eq!(host_address("http://10.42.0.1:7700"), Some(Ipv4Addr::new(10, 42, 0, 1)));
        assert_eq!(host_address("http://ar-base.local:7700"), None);
    }
}
