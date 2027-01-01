//! Counts of what has happened, served in the Prometheus text format.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use telegraph::guard::Guard;
use telegraph::metrics::Text;

/// Requests, by the status answered.
#[derive(Default)]
pub struct Metrics(Mutex<BTreeMap<u16, u64>>);

/// What there is at the moment.
pub struct Counts {
    /// How many things of each kind.
    pub things: Vec<(&'static str, usize)>,
    pub revision: u64,
    /// Each component, and whether it is connected.
    pub components: Vec<(&'static str, bool)>,
}

impl Metrics {
    pub fn answered(&self, status: u16) {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *all.entry(status).or_default() += 1;
    }

    /// `spans` is how many were sent and dropped, when tracing is on.
    pub fn render(&self, now: &Counts, guard: &Guard, spans: Option<(u64, u64)>) -> String {
        let mut text = Text::default();
        let name = "signalbox_requests_total";
        text.head(name, "counter", "Requests, by the status answered.");
        for (status, count) in self.0.lock().unwrap_or_else(PoisonError::into_inner).iter() {
            text.sample(name, &format!("status=\"{status}\""), count);
        }
        let name = "signalbox_things";
        text.head(name, "gauge", "What is declared, by kind.");
        for (kind, count) in &now.things {
            text.sample(name, &format!("kind=\"{kind}\""), count);
        }
        let name = "signalbox_revision";
        text.head(name, "gauge", "The number of the last change.");
        text.sample(name, "", now.revision);
        let name = "signalbox_component_connected";
        text.head(name, "gauge", "Whether a component is connected.");
        for (component, connected) in &now.components {
            let label = format!("component=\"{component}\"");
            text.sample(name, &label, u8::from(*connected));
        }
        guard.metrics("signalbox", &mut text);
        if let Some((exported, dropped)) = spans {
            let name = "signalbox_spans_total";
            let help =
                "Spans of sampled traces, by whether they reached the collector or were dropped.";
            text.head(name, "counter", help);
            text.sample(name, "result=\"exported\"", exported);
            text.sample(name, "result=\"dropped\"", dropped);
        }
        text.finish()
    }
}
