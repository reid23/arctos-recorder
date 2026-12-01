//! Keeps the app's recent log lines for the Logs pane: the packaged app's
//! output goes nowhere anyone can see.

use std::collections::VecDeque;
use std::fmt::Write;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Local};
use tokio::sync::watch;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// The most lines kept; older ones are let go.
const KEPT: usize = 10_000;

#[derive(Clone, PartialEq)]
pub struct LogLine {
    pub time: DateTime<Local>,
    pub level: Level,
    /// The module that logged it, e.g. `bsw::live`.
    pub target: String,
    pub message: String,
}

#[derive(Default)]
pub struct Logs {
    lines: Mutex<VecDeque<LogLine>>,
    /// Counts the lines logged, so the pane knows when to look again.
    pub logged: watch::Sender<u64>,
}

impl Logs {
    /// The lines kept, oldest first.
    pub fn lines(&self) -> Vec<LogLine> {
        self.lines.lock().unwrap().iter().cloned().collect()
    }
}

/// Adds each event that passes the app's log filter to the logs.
pub struct Collector(pub Arc<Logs>);

impl<S: Subscriber> Layer<S> for Collector {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut message = Message::default();
        event.record(&mut message);
        let line = LogLine {
            time: Local::now(),
            level: *event.metadata().level(),
            target: event.metadata().target().to_owned(),
            message: message.0,
        };
        {
            let mut lines = self.0.lines.lock().unwrap();
            if lines.len() == KEPT {
                lines.pop_front();
            }
            lines.push_back(line);
        }
        self.0.logged.send_modify(|count| *count += 1);
    }
}

/// An event's message followed by its other fields, as the terminal shows
/// them.
#[derive(Default)]
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, "{}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.record_debug(field, &format_args!("{value}"));
        } else {
            self.record_debug(field, &value);
        }
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn keeps_each_event_with_its_fields() {
        let logs = Arc::new(Logs::default());
        let subscriber = tracing_subscriber::registry().with(Collector(logs.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(camera = "ar-1", "forwarding {} to the cloud", "ar-1");
        });
        let lines = logs.lines();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].level, Level::WARN);
        assert_eq!(lines[0].target, "bsw::logs::tests");
        assert_eq!(lines[0].message, "forwarding ar-1 to the cloud camera=\"ar-1\"");
        assert_eq!(*logs.logged.borrow(), 1);
    }
}
