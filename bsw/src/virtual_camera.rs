//! Virtual cameras: v4l2loopback devices, which programs such as OBS take
//! as cameras, and PulseAudio sinks carrying their sound. Both are Linux's;
//! elsewhere there are no devices to choose.

use std::path::Path;

use anyhow::{Result, ensure};
use tokio::process::Command;

/// A v4l2loopback device.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    /// E.g. `/dev/video20`.
    pub path: String,
    /// The label it was given (v4l2loopback's `card_label`).
    pub name: String,
}

/// This computer's v4l2loopback devices, in order.
pub fn devices() -> Vec<Device> {
    let Ok(entries) = std::fs::read_dir("/sys/class/video4linux") else {
        return Vec::new();
    };
    let mut devices: Vec<(u32, Device)> = entries
        .flatten()
        .filter_map(|entry| {
            // Loopback devices are virtual; real cameras hang off a bus.
            let target = std::fs::canonicalize(entry.path()).ok()?;
            if !target.starts_with(Path::new("/sys/devices/virtual")) {
                return None;
            }
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let number = file_name.strip_prefix("video")?.parse().ok()?;
            let name = std::fs::read_to_string(target.join("name")).ok()?.trim().to_owned();
            Some((number, Device { path: format!("/dev/{file_name}"), name }))
        })
        .collect();
    devices.sort_by_key(|(number, _)| *number);
    devices.into_iter().map(|(_, device)| device).collect()
}

/// A PulseAudio null sink for a camera's sound, which programs record from
/// its monitor, for as long as it lives.
pub struct AudioSink {
    pub name: String,
    module: String,
}

impl AudioSink {
    pub async fn load(camera: &str) -> Result<AudioSink> {
        let name = format!("arctos-{camera}");
        // One left behind by a base station that stopped without unloading
        // it would take the name.
        let modules = pactl(&["list", "short", "modules"]).await?;
        for line in modules.lines() {
            let mut columns = line.split('\t');
            let (Some(module), Some(_), Some(arguments)) = (columns.next(), columns.next(), columns.next()) else {
                continue;
            };
            if arguments.split(' ').any(|argument| argument == format!("sink_name={name}")) {
                pactl(&["unload-module", module]).await?;
            }
        }
        let module = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={name}"),
            &format!("sink_properties=device.description=Arctos-{camera}"),
        ])
        .await?;
        Ok(AudioSink {
            name,
            module: module.trim().to_owned(),
        })
    }
}

impl Drop for AudioSink {
    fn drop(&mut self) {
        let unloaded = std::process::Command::new("pactl")
            .args(["unload-module", &self.module])
            .output();
        if let Err(e) = unloaded {
            tracing::warn!("unloading the audio sink {}: {e}", self.name);
        }
    }
}

async fn pactl(arguments: &[&str]) -> Result<String> {
    let output = Command::new("pactl").args(arguments).output().await?;
    ensure!(
        output.status.success(),
        "pactl {}: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
