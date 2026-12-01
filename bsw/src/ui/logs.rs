//! The app's recent log lines (see [`crate::logs`]), newest first, to search
//! by several terms at once.

use std::sync::Arc;
use std::time::Duration;

use dioxus::prelude::*;
use tracing::Level;

use super::use_runtime;
use crate::logs::{LogLine, Logs};

/// The most matching lines shown; the newest are.
const SHOWN: usize = 1000;
/// How often the pane catches up with new lines, at most.
const REFRESH: Duration = Duration::from_millis(250);

#[component]
pub fn LogsPane() -> Element {
    let lines = use_log_lines();
    let mut terms = use_signal(Vec::<String>::new);
    let mut typing = use_signal(String::new);

    let lines = lines.read();
    let wanted: Vec<String> = terms
        .iter()
        .map(|term| term.to_lowercase())
        .chain(Some(typing().trim().to_lowercase()).filter(|term| !term.is_empty()))
        .collect();
    let matching: Vec<&LogLine> = lines
        .iter()
        .rev()
        .filter(|line| {
            let text = format!("{} {} {}", line.level, line.target, line.message).to_lowercase();
            wanted.iter().all(|term| text.contains(term))
        })
        .collect();
    let count = matching.len();
    rsx! {
        div { class: "row logs-filters",
            title: "Shows the lines containing every term. Press Enter to keep a term and type another",
            input {
                r#type: "text",
                placeholder: "Search",
                value: "{typing}",
                oninput: move |e| typing.set(e.value()),
                onkeydown: move |e: KeyboardEvent| {
                    let term = typing().trim().to_owned();
                    if e.key() == Key::Enter && !term.is_empty() {
                        terms.push(term);
                        typing.set(String::new());
                    }
                },
            }
        }
        if !terms.is_empty() {
            div { class: "row log-terms",
                for (index, term) in terms().into_iter().enumerate() {
                    button {
                        key: "{index}-{term}",
                        title: "Stop filtering by this term",
                        onclick: move |_| {
                            terms.remove(index);
                        },
                        "{term} ×"
                    }
                }
            }
        }
        p { class: "muted",
            if count > SHOWN {
                "The newest {SHOWN} of {count} lines"
            } else {
                "{count} lines"
            }
        }
        div { class: "log-lines",
            for line in matching.into_iter().take(SHOWN) {
                div { class: "log-line {level_class(line.level)}",
                    span { class: "time", {line.time.format("%H:%M:%S%.3f").to_string()} }
                    span { class: "level", "{line.level}" }
                    span { class: "target", "{line.target}" }
                    span { class: "message", "{line.message}" }
                }
            }
        }
    }
}

fn level_class(level: Level) -> &'static str {
    match level {
        Level::ERROR => "error",
        Level::WARN => "warning",
        _ => "",
    }
}

/// The log lines kept, caught up at most every [`REFRESH`].
fn use_log_lines() -> Signal<Vec<LogLine>> {
    let logs: Arc<Logs> = use_context();
    let runtime = use_runtime();
    let logged = use_hook(|| logs.logged.subscribe());
    let mut lines = use_signal(|| logs.lines());
    use_future(move || {
        let (logs, runtime, mut logged) = (logs.clone(), runtime.clone(), logged.clone());
        async move {
            while logged.changed().await.is_ok() {
                lines.set(logs.lines());
                let _ = runtime.spawn(tokio::time::sleep(REFRESH)).await;
            }
        }
    });
    lines
}
