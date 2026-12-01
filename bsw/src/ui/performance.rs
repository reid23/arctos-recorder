//! How this computer and the online cameras are doing (see
//! [`crate::performance`]).

use dioxus::prelude::*;
use protocol::Memory;

use super::use_watch;
use crate::performance::{CameraUsage, ComputerUsage, DELAYED_POINTS, LOSS_WINDOW};

/// In degrees Celsius; Raspberry Pis start slowing down at 80.
const HOT: f64 = 80.0;
const GIGABYTE: f64 = 1e9;

#[component]
pub fn Performance() -> Element {
    let performance = use_watch(|hub| &hub.performance);
    let cameras = use_watch(|hub| &hub.cameras);
    let performance = performance.read();
    let online: Vec<_> = cameras
        .read()
        .iter()
        .filter(|(_, status)| status.online)
        .map(|(camera, _)| (camera.clone(), performance.cameras.get(camera).cloned()))
        .collect();
    rsx! {
        fieldset {
            legend { "This computer" }
            match &performance.computer {
                Some(computer) => rsx! { Computer { usage: computer.clone() } },
                None => rsx! { p { class: "muted", "Measuring…" } },
            }
        }
        if online.is_empty() {
            p { class: "muted", "No cameras online." }
        }
        for (camera, usage) in online {
            fieldset { key: "{camera}",
                legend { "{camera}" }
                match usage {
                    Some(usage) => rsx! { Camera { usage } },
                    None => rsx! { p { class: "muted", "Waiting for its report…" } },
                }
            }
        }
    }
}

#[component]
fn Computer(usage: ComputerUsage) -> Element {
    rsx! {
        Usage { label: "CPU", title: "Share of all the cores' time", share: usage.cpu }
        MemoryUsage { label: "Memory", memory: usage.memory }
        if usage.gpus.is_empty() {
            p { class: "muted", "No NVIDIA GPU found." }
        }
        for gpu in usage.gpus {
            Usage { label: "GPU", title: "{gpu.name}: share of the time it was busy", share: gpu.busy }
            MemoryUsage { label: "GPU memory", memory: gpu.memory }
        }
    }
}

#[component]
fn Camera(usage: CameraUsage) -> Element {
    let window = LOSS_WINDOW.as_secs();
    rsx! {
        match usage.cpu {
            Some(cpu) => rsx! { Usage { label: "CPU", title: "Share of all the cores' time", share: cpu } },
            None => rsx! { Unknown { label: "CPU" } },
        }
        match usage.memory {
            Some(memory) => rsx! { MemoryUsage { label: "Memory", memory } },
            None => rsx! { Unknown { label: "Memory" } },
        }
        match usage.disk {
            Some(disk) => rsx! { MemoryUsage { label: "Disk", memory: disk } },
            None => rsx! { Unknown { label: "Disk" } },
        }
        match usage.temperature {
            Some(temperature) => rsx! {
                div { class: "row",
                    title: "Of the processor; it slows down from {HOT} °C",
                    span { class: "label", "Temperature" }
                    span { class: if temperature >= HOT { "error" }, "{temperature:.1} °C" }
                }
            },
            None => rsx! { Unknown { label: "Temperature" } },
        }
        div { class: "row",
            title: "How far back the footage the camera holds in memory reaches, for points that start late. Less than the camera buffer setting when the camera is short on memory.",
            span { class: "label", "Buffer" }
            match usage.buffer {
                Some(buffer) => rsx! { span { "{buffer.as_secs_f64():.1} s" } },
                None => rsx! { span { class: "muted", "Not recording" } },
            }
        }
        div { class: "row",
            title: "How late the start of a point typically reaches the camera: the median of its last {DELAYED_POINTS} \
                    points. The camera buffer must exceed Before points by at least this, or the footage before \
                    points is cut short",
            span { class: "label", "Point delay" }
            match usage.point_delay {
                Some(delay) => rsx! { span { "{delay.as_secs_f64():.1} s" } },
                None => rsx! { span { class: "muted", "No points yet" } },
            }
        }
        table { class: "values losses",
            tr {
                th { "Lost in {window} s" }
                th { "Left" }
                th { "Right" }
            }
            tr { title: "Frames the camera couldn't record in time, which leave gaps in recordings",
                td { "Frames" }
                for loss in usage.losses {
                    td { {loss_share(loss.dropped)} }
                }
            }
            tr { title: "Previews the camera didn't encode or this computer didn't take in time, which only make the live view stutter",
                td { "Previews" }
                for loss in usage.losses {
                    td { {loss_share(loss.previews_dropped)} }
                }
            }
        }
    }
}

fn loss_share(share: Option<f64>) -> String {
    share.map_or_else(|| "no frames".to_owned(), |share| format!("{:.1}%", share * 100.0))
}

#[component]
fn Usage(label: &'static str, title: String, share: f64) -> Element {
    rsx! {
        div { class: "row usage", title,
            span { class: "label", "{label}" }
            progress { max: 1, value: share }
            span { class: "value", "{share * 100.0:.0}%" }
        }
    }
}

#[component]
fn MemoryUsage(label: &'static str, memory: Memory) -> Element {
    let (used, total) = (memory.used as f64 / GIGABYTE, memory.total as f64 / GIGABYTE);
    rsx! {
        Usage {
            label,
            title: "{used:.1} of {total:.1} GB in use",
            share: if memory.total > 0 { used / total } else { 0.0 },
        }
    }
}

#[component]
fn Unknown(label: &'static str) -> Element {
    rsx! {
        div { class: "row",
            span { class: "label", "{label}" }
            span { class: "muted", "Unknown" }
        }
    }
}
