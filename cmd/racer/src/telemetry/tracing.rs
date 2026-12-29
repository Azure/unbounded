//! Minimal `tracing` output for dataplane diagnostics.
//!
//! Racer writes operational logs directly to stderr as `racer: stage=...`.
//! Events use the same prefix so debug forensics stay in that stream. The
//! `RACER_LOG` environment variable selects the maximum level; the default is
//! `info`, which keeps debug and trace events disabled.

use std::fmt;
use std::fmt::Write as _;
use std::io::Write as _;
use tracing::Event;
use tracing::Metadata;
use tracing::Subscriber;
use tracing::field::Field;
use tracing::field::Visit;
use tracing::level_filters::LevelFilter;
use tracing::span::Attributes;
use tracing::span::Id;
use tracing::span::Record;

/// Install the process-wide subscriber. A subscriber already installed by an
/// embedding application wins.
pub fn init() {
    let subscriber = LogSubscriber {
        max_level: level_from_env(),
    };
    let _ = tracing::subscriber::set_global_default(subscriber);
}

fn level_from_env() -> LevelFilter {
    let Ok(value) = std::env::var("RACER_LOG") else {
        return LevelFilter::INFO;
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "info" => LevelFilter::INFO,
        "off" => LevelFilter::OFF,
        "error" => LevelFilter::ERROR,
        "warn" => LevelFilter::WARN,
        "debug" => LevelFilter::DEBUG,
        "trace" => LevelFilter::TRACE,
        _ => {
            eprintln!("racer: stage=logging error=invalid-level value={value}");
            LevelFilter::INFO
        }
    }
}

struct LogSubscriber {
    max_level: LevelFilter,
}

impl Subscriber for LogSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        LevelFilter::from_level(*metadata.level()) <= self.max_level
    }

    fn new_span(&self, _attributes: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut line = String::new();
        format_event(event, &mut line);
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "racer: {line}");
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(self.max_level)
    }
}

fn format_event(event: &Event<'_>, out: &mut String) {
    event.record(&mut EventVisitor {
        out,
        wrote_field: false,
    });
}

struct EventVisitor<'a> {
    out: &'a mut String,
    wrote_field: bool,
}

impl EventVisitor<'_> {
    fn named(&mut self, name: &str) {
        if self.wrote_field {
            self.out.push(' ');
        }
        self.out.push_str(name);
        self.wrote_field = true;
    }

    fn message(&mut self, value: impl fmt::Display) {
        if self.wrote_field {
            self.out.push(' ');
        }
        let _ = write!(self.out, "{value}");
        self.wrote_field = true;
    }
}

impl Visit for EventVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message(format_args!("{value:?}"));
        } else {
            self.named(field.name());
            let _ = write!(self.out, "={value:?}");
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message(value);
        } else {
            self.named(field.name());
            let _ = write!(self.out, "={value}");
        }
    }
}

#[cfg(test)]
thread_local! {
    static CAPTURED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Capture formatted events for the current test thread.
#[cfg(test)]
pub(crate) struct Capture;

#[cfg(test)]
pub(crate) fn capture() -> Capture {
    use std::sync::Once;

    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = tracing::subscriber::set_global_default(CaptureSubscriber);
    });
    CAPTURED.with(|captured| *captured.borrow_mut() = Some(String::new()));
    Capture
}

#[cfg(test)]
impl Capture {
    pub(crate) fn text(&self) -> String {
        CAPTURED.with(|captured| captured.borrow().clone().unwrap_or_default())
    }
}

#[cfg(test)]
impl Drop for Capture {
    fn drop(&mut self) {
        CAPTURED.with(|captured| *captured.borrow_mut() = None);
    }
}

#[cfg(test)]
struct CaptureSubscriber;

#[cfg(test)]
impl Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        CAPTURED.with(|captured| captured.borrow().is_some())
    }

    fn new_span(&self, _attributes: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut line = String::new();
        format_event(event, &mut line);
        CAPTURED.with(|captured| {
            if let Some(text) = captured.borrow_mut().as_mut() {
                text.push_str("racer: ");
                text.push_str(&line);
                text.push('\n');
            }
        });
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::TRACE)
    }
}
