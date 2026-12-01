//! Settings that set something going when changed take effect when their
//! section is applied; the rest, as soon as they are changed.

use std::collections::BTreeMap;
use std::time::Duration;

use dioxus::prelude::*;
use protocol::rig;
use stitching::encode::VideoQuality;

use super::controls::NumberSlider;
use super::{use_hub, use_runtime, use_watch};
use crate::account::AccountStatus;
use crate::camera_port;
use crate::settings::{
    Align, LiveSettings, Overlay, RecordingSettings, Settings as AllSettings, Stitching, Workflow,
};

/// A part of the settings whose changes are held until it is applied,
/// because applying them sets something going: fetching a tournament,
/// reconnecting, restarting the live streams, or telling the cameras.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    Arctos,
    Stitching,
    Workflow,
    Live,
    Recordings,
}

impl Section {
    /// Copies this section's settings from `from` into `to`.
    fn copy(self, from: &AllSettings, to: &mut AllSettings) {
        match self {
            Section::Arctos => to.arctos.tournament = from.arctos.tournament.clone(),
            Section::Stitching => {
                to.stitching = from.stitching;
                to.cloud = from.cloud.clone();
            }
            Section::Workflow => to.workflow = from.workflow.clone(),
            Section::Live => to.live = from.live.clone(),
            Section::Recordings => {
                to.recordings_dir = from.recordings_dir.clone();
                to.recording = from.recording.clone();
            }
        }
    }
}

/// Unapplied changes, by section: the settings as they would be.
type Drafts = Signal<BTreeMap<Section, AllSettings>>;

/// Changes `section` in its draft, dropping the draft if that undoes every
/// change.
fn edit(mut drafts: Drafts, settings: Signal<AllSettings>, section: Section, change: impl FnOnce(&mut AllSettings)) {
    let current = settings.read().clone();
    drafts.with_mut(|drafts| {
        let draft = drafts.entry(section).or_insert_with(|| current.clone());
        change(draft);
        let mut applied = current.clone();
        section.copy(draft, &mut applied);
        if applied == current {
            drafts.remove(&section);
        }
    });
}

#[component]
pub fn Settings() -> Element {
    let hub = use_hub();
    let settings_now = use_watch(|hub| &hub.settings);
    let fields = use_watch(|hub| &hub.arctos_fields);
    let drafts: Drafts = use_signal(BTreeMap::new);
    let settings = {
        let mut shown = settings_now.read().clone();
        for (section, draft) in drafts.read().iter() {
            section.copy(draft, &mut shown);
        }
        shown
    };
    let toggle = move |section: Section, change: fn(&mut Workflow, bool)| {
        move |on: bool| edit(drafts, settings_now, section, |s| change(&mut s.workflow, on))
    };
    let overlay = {
        let hub = hub.clone();
        move |change: fn(&mut Overlay, f64)| {
            let hub = hub.clone();
            move |value: f64| hub.update_settings(|s| change(&mut s.overlay, value))
        }
    };
    let recording_time = move |change: fn(&mut RecordingSettings, Duration)| {
        move |seconds: f64| {
            edit(drafts, settings_now, Section::Recordings, |s| {
                change(&mut s.recording, Duration::from_secs_f64(seconds))
            })
        }
    };

    rsx! {
        fieldset {
            legend { "Arctos" }
            Account {}
            TextInput {
                label: "Tournament",
                title: "The tournament's name in its address on Arctos: for events.californiajugger.org/spring-open, \
                        spring-open",
                value: settings.arctos.tournament.clone(),
                onchange: move |v: String| edit(drafts, settings_now, Section::Arctos, |s| s.arctos.tournament = v),
            }
            match &*fields.read() {
                Ok(fields) if fields.is_empty() => rsx! { p { class: "muted", "No fields found." } },
                Ok(fields) => rsx! { p { class: "muted", "Fields: {fields.join(\", \")}" } },
                Err(error) => rsx! { p { class: "error", "Can't load the tournament's fields: {error}" } },
            }
            Apply { section: Section::Arctos, drafts }
        }
        if cfg!(target_os = "linux") {
            CameraNetwork {}
        }
        fieldset {
            legend { "Stitching" }
            div { class: "row",
                title: "Where recordings and live streams are stitched: on this computer's GPU, or on a cloud \
                        stitching server, which then also uploads the videos and restreams the live streams",
                for (mode, label) in [(Stitching::Local, "On this computer"), (Stitching::Cloud, "In the cloud")] {
                    label { class: "radio",
                        input {
                            r#type: "radio",
                            name: "stitching",
                            checked: settings.stitching == mode,
                            onchange: move |_| edit(drafts, settings_now, Section::Stitching, |s| s.stitching = mode),
                        }
                        "{label}"
                    }
                }
            }
            if settings.stitching == Stitching::Cloud {
                TextInput {
                    label: "Server URL",
                    title: "The cloud stitching server's address, port included",
                    placeholder: "http://stitcher.example.org:7800",
                    value: settings.cloud.url.clone(),
                    onchange: move |v: String| edit(drafts, settings_now, Section::Stitching, |s| s.cloud.url = v),
                }
                TextInput {
                    label: "Token",
                    title: "The secret the cloud stitching server was started with (its SSW_TOKEN)",
                    kind: "password",
                    value: settings.cloud.token.clone(),
                    onchange: move |v: String| edit(drafts, settings_now, Section::Stitching, |s| s.cloud.token = v),
                }
            }
            Apply { section: Section::Stitching, drafts }
        }
        fieldset {
            legend { "Resource Usage" }
            WorkflowCheck {
                label: "Live stream",
                title: "Restream each camera's stitched view to the stream server set in its box",
                checked: settings.workflow.live_stream,
                onchange: toggle(Section::Workflow, |w, on| w.live_stream = on),
            }
            match settings.stitching {
                Stitching::Local => rsx! {
                    WorkflowCheck {
                        label: "Stitch later",
                        title: "Keep recordings here until you stitch them from the Jobs pane",
                        checked: settings.workflow.stitch_later,
                        onchange: toggle(Section::Workflow, |w, on| w.stitch_later = on),
                    }
                    WorkflowCheck {
                        label: "Upload later",
                        title: "Keep stitched videos until you upload them from the Jobs pane",
                        checked: settings.workflow.upload_later,
                        onchange: toggle(Section::Workflow, |w, on| w.upload_later = on),
                    }
                },
                // The stitching server uploads what it stitches.
                Stitching::Cloud => rsx! {
                    WorkflowCheck {
                        label: "Stitch and upload later",
                        title: "Keep recordings here until you send them to the cloud from the Jobs pane",
                        checked: settings.stitches_later(),
                        onchange: toggle(Section::Workflow, |w, on| {
                            w.stitch_later = on;
                            w.upload_later = on;
                        }),
                    }
                },
            }
            Apply { section: Section::Workflow, drafts }
        }
        if settings.workflow.live_stream {
            fieldset { class: "wide-labels",
                legend { "Live Stream" }
                NumberInput {
                    label: "Width",
                    title: "Of the stitched live previews and streams; their height follows from each camera's shape",
                    min: f64::from(*LiveSettings::WIDTHS.start()),
                    max: f64::from(*LiveSettings::WIDTHS.end()),
                    step: 8.0,
                    value: f64::from(settings.live.width),
                    unit: "px",
                    onchange: move |width: f64| {
                        edit(drafts, settings_now, Section::Live, |s| s.live.width = (width / 8.0).round() as u32 * 8)
                    },
                }
                match settings.stitching {
                    Stitching::Cloud => rsx! {
                        NumberInput {
                            label: "Stream bitrate",
                            title: "Of the restream the cloud server sends. Higher looks better and uses more of the server's connection",
                            min: *LiveSettings::BITRATES.start(),
                            max: *LiveSettings::BITRATES.end(),
                            step: 0.5,
                            value: settings.live.bitrate,
                            unit: "Mbps",
                            onchange: move |bitrate: f64| edit(drafts, settings_now, Section::Live, |s| s.live.bitrate = bitrate),
                        }
                        NumberInput {
                            label: "Bitrate to cloud",
                            title: "Of each camera's video sent to the cloud server for stitching. Higher looks better but needs a faster upload from here",
                            min: *LiveSettings::BITRATES.start(),
                            max: *LiveSettings::BITRATES.end(),
                            step: 0.5,
                            value: settings.live.forward_bitrate,
                            unit: "Mbps",
                            onchange: move |bitrate: f64| {
                                edit(drafts, settings_now, Section::Live, |s| s.live.forward_bitrate = bitrate)
                            },
                        }
                    },
                    Stitching::Local => rsx! {
                        NumberInput {
                            label: "Bitrate",
                            title: "Of the streams' video. Higher looks better but needs a faster upload",
                            min: *LiveSettings::BITRATES.start(),
                            max: *LiveSettings::BITRATES.end(),
                            step: 0.5,
                            value: settings.live.bitrate,
                            unit: "Mbps",
                            onchange: move |bitrate: f64| edit(drafts, settings_now, Section::Live, |s| s.live.bitrate = bitrate),
                        }
                    },
                }
                label { class: "row",
                    title: "Of the previews the cameras send, which the streams are stitched from. Bigger looks sharper \
                            but takes more of the cameras' CPU and of the network. A camera recording a match waits \
                            for it to end before changing",
                    span { class: "label", "Camera frames" }
                    select {
                        onchange: move |e: FormEvent| {
                            if let Ok(index) = e.value().parse::<usize>() {
                                edit(drafts, settings_now, Section::Live, |s| s.live.camera_size = rig::PREVIEW_SIZES[index]);
                            }
                        },
                        for (index, (width, height)) in rig::PREVIEW_SIZES.into_iter().enumerate() {
                            option {
                                value: "{index}",
                                selected: (width, height) == settings.live.camera_size,
                                "{width} by {height}"
                            }
                        }
                    }
                }
                NumberInput {
                    label: "Camera JPEG quality",
                    title: "How finely the cameras compress their previews, out of 100. Higher looks sharper but takes \
                            more of the cameras' CPU and of the network",
                    min: f64::from(*LiveSettings::CAMERA_QUALITIES.start()),
                    max: f64::from(*LiveSettings::CAMERA_QUALITIES.end()),
                    step: 1.0,
                    value: f64::from(settings.live.camera_quality),
                    onchange: move |quality: f64| {
                        edit(drafts, settings_now, Section::Live, |s| s.live.camera_quality = quality.round() as u8)
                    },
                }
                Apply { section: Section::Live, drafts }
            }
        }
        fieldset {
            legend { "Recordings" }
            FolderInput {
                label: "Folder",
                title: "Where match videos are stored; by default, in the data directory. Used the next time the \
                        app starts; videos already stored stay where they are",
                value: settings.recordings_dir.clone(),
                onchange: move |directory: String| {
                    edit(drafts, settings_now, Section::Recordings, |s| s.recordings_dir = directory)
                },
            }
            NumberInput {
                label: "JPEG quality",
                title: "How finely the cameras compress the frames they record, out of 100. Higher keeps more detail \
                        but takes more of the cameras' CPU, so they may drop frames, and makes bigger uploads",
                min: f64::from(*RecordingSettings::CAMERA_QUALITIES.start()),
                max: f64::from(*RecordingSettings::CAMERA_QUALITIES.end()),
                step: 1.0,
                value: f64::from(settings.recording.camera_quality),
                onchange: move |quality: f64| {
                    edit(drafts, settings_now, Section::Recordings, |s| s.recording.camera_quality = quality.round() as u8)
                },
            }
            NumberSlider {
                label: "Before points",
                title: "Footage the cameras keep from before each point starts. Shorter than the camera buffer, \
                        which must also cover how late a point's start reaches the cameras (see Performance)",
                min: *RecordingSettings::MARGINS.start(),
                max: RecordingSettings::MARGINS.end().min(settings.recording.buffer.as_secs_f64() - RecordingSettings::STEP),
                step: RecordingSettings::STEP,
                value: settings.recording.margins.before.as_secs_f64(),
                decimals: 1,
                unit: " s",
                oninput: recording_time(|recording, before| recording.margins.before = before),
            }
            NumberSlider {
                label: "After points",
                title: "Footage the cameras keep from after each point ends",
                min: *RecordingSettings::MARGINS.start(),
                max: *RecordingSettings::MARGINS.end(),
                step: RecordingSettings::STEP,
                value: settings.recording.margins.after.as_secs_f64(),
                decimals: 1,
                unit: " s",
                oninput: recording_time(|recording, after| recording.margins.after = after),
            }
            NumberSlider {
                label: "Camera buffer",
                title: "How long a camera keeps undecided frames in memory. Older ones stay on disk until a \
                        confirmation says whether they fall in a point. Longer than Before points by at least how \
                        late a point's start reaches the cameras (see Performance). Longer uses more memory",
                min: RecordingSettings::BUFFERS.start().max(settings.recording.margins.before.as_secs_f64() + RecordingSettings::STEP),
                max: *RecordingSettings::BUFFERS.end(),
                step: RecordingSettings::STEP,
                value: settings.recording.buffer.as_secs_f64(),
                decimals: 1,
                unit: " s",
                oninput: recording_time(|recording, buffer| recording.buffer = buffer),
            }
            label { class: "row",
                title: "How finely stitched videos are compressed. Higher keeps more detail and makes bigger files",
                span { class: "label", "Video quality" }
                select {
                    onchange: move |e: FormEvent| {
                        if let Ok(index) = e.value().parse::<usize>() {
                            edit(drafts, settings_now, Section::Recordings, |s| s.recording.video_quality = VideoQuality::ALL[index]);
                        }
                    },
                    for (index, (quality, name)) in VideoQuality::ALL.into_iter().zip(["Low", "Standard", "High", "Very high"]).enumerate() {
                        option { value: "{index}", selected: quality == settings.recording.video_quality, "{name}" }
                    }
                }
            }
            Apply { section: Section::Recordings, drafts }
        }
        fieldset {
            legend { "Scoreboard overlay" }
            label { class: "check",
                title: "Videos show the score as it was at each moment of the match; live streams show the field's \
                        live scoreboard",
                input {
                    r#type: "checkbox",
                    checked: settings.overlay.enabled,
                    onchange: {
                        let hub = hub.clone();
                        move |e: FormEvent| hub.update_settings(|s| s.overlay.enabled = e.checked())
                    },
                }
                "Draw the scoreboard onto videos and live streams"
            }
            if settings.overlay.enabled {
                AlignSelect {
                    label: "Horizontal",
                    title: "Whether the scoreboard sits against the left or right edge of the video, or is centered",
                    names: ["Left", "Center", "Right"],
                    value: settings.overlay.horizontal,
                    onchange: {
                        let hub = hub.clone();
                        move |a| hub.update_settings(|s| s.overlay.horizontal = a)
                    },
                }
                AlignSelect {
                    label: "Vertical",
                    title: "Whether the scoreboard sits against the top or bottom edge of the video, or is centered",
                    names: ["Top", "Center", "Bottom"],
                    value: settings.overlay.vertical,
                    onchange: {
                        let hub = hub.clone();
                        move |a| hub.update_settings(|s| s.overlay.vertical = a)
                    },
                }
                NumberSlider {
                    label: "X offset",
                    title: "How far in from that edge the scoreboard sits, in percent of the video's width (right of \
                            center, when centered)",
                    min: -50.0,
                    max: 50.0,
                    step: 0.5,
                    value: settings.overlay.x,
                    decimals: 1,
                    unit: "%",
                    oninput: overlay(|overlay, x| overlay.x = x),
                }
                NumberSlider {
                    label: "Y offset",
                    title: "How far in from that edge the scoreboard sits, in percent of the video's height (below \
                            center, when centered)",
                    min: -50.0,
                    max: 50.0,
                    step: 0.5,
                    value: settings.overlay.y,
                    decimals: 1,
                    unit: "%",
                    oninput: overlay(|overlay, y| overlay.y = y),
                }
                NumberSlider {
                    label: "Width",
                    title: "The scoreboard's width, in percent of the video's width",
                    min: 10.0,
                    max: 100.0,
                    step: 0.5,
                    value: settings.overlay.width,
                    decimals: 1,
                    unit: "%",
                    oninput: overlay(|overlay, width| overlay.width = width),
                }
            }
        }
    }
}

/// The wired port the cameras are on (see [`camera_port`]).
#[component]
fn CameraNetwork() -> Element {
    let hub = use_hub();
    let runtime = use_runtime();
    let port = use_watch(|hub| &hub.camera_port);
    let port = port.read();
    let mut choices = port.choices.clone();
    if let Some(chosen) = &port.chosen
        && !choices.contains(chosen)
    {
        choices.push(chosen.clone());
    }
    rsx! {
        fieldset {
            legend { "Camera network" }
            label { class: "row",
                title: "The wired port the cameras' switch is plugged into. Choose a port only the cameras are on",
                span { class: "label", "Port" }
                select {
                    onchange: move |e: FormEvent| {
                        let port = Some(e.value()).filter(|port| !port.is_empty());
                        let hub = hub.clone();
                        runtime.spawn(async move { camera_port::choose(&hub, port).await });
                    },
                    option { value: "", selected: port.chosen.is_none(), "None" }
                    for choice in choices {
                        option {
                            selected: port.chosen.as_ref() == Some(&choice),
                            value: "{choice}",
                            "{choice}"
                        }
                    }
                }
            }
            if let Some(error) = &port.error {
                p { class: "error", "{error}" }
            }
        }
    }
}

#[component]
fn Account() -> Element {
    const TITLE: &str = "The Arctos account the base station reads the tournament with and uploads videos as. It \
                         must organize the tournament";
    let hub = use_hub();
    let status = use_watch(|hub| &hub.account.status);
    let sign_in = {
        let hub = hub.clone();
        move |_| hub.account.sign_in()
    };
    match status() {
        AccountStatus::SignedIn(user) => rsx! {
            div { class: "row", title: TITLE,
                span { class: "label", "Account" }
                span { class: "account", "{user.name}" }
                button {
                    onclick: move |_| {
                        let hub = hub.clone();
                        spawn(async move {
                            if let Err(e) = hub.account.sign_out().await {
                                tracing::warn!("signing out of Arctos: {e:#}");
                            }
                        });
                    },
                    "Sign out"
                }
            }
        },
        AccountStatus::SigningIn => rsx! {
            div { class: "row", title: TITLE,
                span { class: "label", "Account" }
                span { class: "account muted", "Allow access in your browser…" }
                button { onclick: move |_| hub.account.cancel_sign_in(), "Cancel" }
            }
        },
        AccountStatus::SignedOut { error } => rsx! {
            div { class: "row", title: TITLE,
                span { class: "label", "Account" }
                span { class: "account muted", "Not signed in" }
                button { onclick: sign_in, "Sign in with Arctos" }
            }
            if let Some(error) = error {
                p { class: "error", "{error}" }
            }
        },
    }
}

#[component]
fn WorkflowCheck(
    label: &'static str,
    title: String,
    checked: bool,
    onchange: EventHandler<bool>,
) -> Element {
    rsx! {
        label { class: "check", title,
            input {
                r#type: "checkbox",
                checked,
                onchange: move |e: FormEvent| onchange.call(e.checked()),
            }
            "{label}"
        }
    }
}

#[component]
fn TextInput(
    label: &'static str,
    title: &'static str,
    value: String,
    #[props(default = "text")] kind: &'static str,
    #[props(default)] placeholder: &'static str,
    onchange: EventHandler<String>,
) -> Element {
    rsx! {
        label { class: "row", title,
            span { class: "label", "{label}" }
            input {
                r#type: kind,
                placeholder,
                value,
                onchange: move |e| onchange.call(e.value()),
            }
        }
    }
}

#[component]
fn AlignSelect(
    label: &'static str,
    title: &'static str,
    names: [&'static str; 3],
    value: Align,
    onchange: EventHandler<Align>,
) -> Element {
    rsx! {
        label { class: "row", title,
            span { class: "label", "{label}" }
            select {
                onchange: move |e| {
                    if let Ok(index) = e.value().parse::<usize>() {
                        onchange.call(Align::ALL[index]);
                    }
                },
                for (index, (align, name)) in Align::ALL.into_iter().zip(names).enumerate() {
                    option { value: "{index}", selected: align == value, "{name}" }
                }
            }
        }
    }
}

/// Calls `onchange` only with numbers from `min` to `max`.
#[component]
fn NumberInput(
    label: &'static str,
    title: &'static str,
    min: f64,
    max: f64,
    step: f64,
    value: f64,
    #[props(default)] unit: &'static str,
    onchange: EventHandler<f64>,
) -> Element {
    rsx! {
        label { class: "row", title,
            span { class: "label", "{label}" }
            input {
                r#type: "number",
                min,
                max,
                step,
                value,
                onchange: move |e: FormEvent| {
                    if let Ok(number) = e.value().parse::<f64>()
                        && (min..=max).contains(&number)
                    {
                        onchange.call(number);
                    }
                },
            }
            span { "{unit}" }
        }
    }
}

/// Applies `section`'s changes; only clickable while there are some.
#[component]
fn Apply(section: Section, mut drafts: Drafts) -> Element {
    let hub = use_hub();
    let changed = drafts.read().contains_key(&section);
    rsx! {
        div { class: "row apply",
            button {
                disabled: !changed,
                title: if changed { "Use the changes made above" } else { "Nothing has changed" },
                onclick: move |_| {
                    let draft = drafts.write().remove(&section);
                    if let Some(draft) = draft {
                        hub.update_settings(|s| section.copy(&draft, s));
                    }
                },
                "Apply"
            }
        }
    }
}

/// A folder chosen with the system's folder picker; empty for the default.
#[component]
fn FolderInput(label: &'static str, title: &'static str, value: String, onchange: EventHandler<String>) -> Element {
    let start = value.clone();
    rsx! {
        div { class: "row", title,
            span { class: "label", "{label}" }
            span { class: if value.is_empty() { "folder muted" } else { "folder" },
                if value.is_empty() { "Inside the data directory" } else { "{value}" }
            }
            button {
                onclick: move |_| {
                    let start = start.clone();
                    spawn(async move {
                        let mut dialog = rfd::AsyncFileDialog::new().set_title("Where to store match videos");
                        if !start.is_empty() {
                            dialog = dialog.set_directory(&start);
                        }
                        if let Some(folder) = dialog.pick_folder().await {
                            onchange.call(folder.path().to_string_lossy().into_owned());
                        }
                    });
                },
                "Browse…"
            }
            if !value.is_empty() {
                button {
                    title: "Store them in the data directory",
                    onclick: move |_| onchange.call(String::new()),
                    "Default"
                }
            }
        }
    }
}
