//! The debug events a full run's bookkeeping comes from: the quiet check's
//! verdict per repository (`patchula_engine::sweep`) and the receipts'
//! restore outcome per repository and per plan (`patchula_update::receipts`).
//! Events inside the server's differential, under its `differential` span,
//! are left out: they belong to the shadow run, not the server's.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing::subscriber::Interest;
use tracing::{Event, Metadata};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

const TARGETS: [&str; 3] = [
    "patchula_engine::sweep",
    "patchula_update::receipts",
    "patchula_server::differential",
];

/// One captured event: its message and fields, as text.
#[derive(Clone, Debug)]
pub struct Captured {
    pub message: String,
    pub fields: BTreeMap<String, String>,
}

impl Captured {
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }
}

#[derive(Clone, Default)]
pub struct Capture {
    events: Arc<Mutex<Vec<Captured>>>,
}

impl Capture {
    /// The events captured since the last take, oldest first.
    pub fn take(&self) -> Vec<Captured> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

fn wanted(metadata: &Metadata<'_>) -> bool {
    TARGETS.contains(&metadata.target())
}

struct Fields(Captured);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let text = format!("{value:?}");
        if field.name() == "message" {
            self.0.message = text;
        } else {
            self.0.fields.insert(field.name().to_owned(), text);
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0.message = value.to_owned();
        } else {
            self.0
                .fields
                .insert(field.name().to_owned(), value.to_owned());
        }
    }
}

impl<S> Layer<S> for Capture
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if wanted(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }
    fn enabled(&self, metadata: &Metadata<'_>, _: Context<'_, S>) -> bool {
        wanted(metadata)
    }
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if event.metadata().target() == "patchula_server::differential" {
            return;
        }
        if ctx
            .event_scope(event)
            .is_some_and(|mut scope| scope.any(|span| span.name() == "differential"))
        {
            return;
        }
        let mut fields = Fields(Captured {
            message: String::new(),
            fields: BTreeMap::new(),
        });
        event.record(&mut fields);
        self.events.lock().unwrap().push(fields.0);
    }
}
