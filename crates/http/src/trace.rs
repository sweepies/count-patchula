//! Explicit allowlist of diagnostic fields. Never format a request or error.
use crate::{Response, Transport};
use reqwest::{Request, StatusCode, Url};
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use tracing::Instrument;

/// Prefixes that mark credential material: the token shapes tracing and
/// test recordings both redact on. `v1.` keeps its own pattern in recordings:
/// only a long run after it is a token, so versions such as v1.2.3 survive.
pub const TOKEN_SHAPES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "ghr_",
    "github_pat_",
    "npm_",
    "sk-",
    "xoxb-",
    "xoxp-",
];

/// Whether `text` holds a token shape at a word boundary: `sk-` inside
/// `task-1` is not a key.
fn shaped(text: &str) -> bool {
    TOKEN_SHAPES.iter().any(|shape| {
        text.match_indices(shape).any(|(at, _)| {
            !text[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

/// Words that mark credential material in a path without being a token
/// shape: the schemes authorization headers use and credential query
/// parameters. Tracing only; recordings get them from their own rules.
const PATH_MARKERS: &[&str] = &["bearer", "authorization", "token="];

pub struct RequestTrace {
    span: tracing::Span,
    started: Instant,
}

impl RequestTrace {
    pub fn new(method: &str, url: &Url) -> Self {
        // Queries, userinfo, headers and bodies are never passed to tracing.
        // Also redact recognizable credentials accidentally placed in paths.
        let path = url
            .path()
            .split('/')
            .map(|part| {
                let lower = percent_encoding::percent_decode_str(part)
                    .decode_utf8_lossy()
                    .to_ascii_lowercase();
                if shaped(&lower) || PATH_MARKERS.iter().any(|marker| lower.contains(marker)) {
                    "[redacted]"
                } else {
                    part
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        Self {
            span: tracing::debug_span!(target: "patchula_http", "http", method, host = url.host_str().unwrap_or(""), path, protocol = tracing::field::Empty, freshness = tracing::field::Empty, ttl_seconds = tracing::field::Empty),
            started: Instant::now(),
        }
    }

    pub fn fresh(&self, response: &Response) {
        self.finish(
            Some((response.status, response.body.len())),
            "fresh-hit",
            Duration::ZERO,
        );
    }

    pub fn cache_policy(&self, reason: &'static str, ttl_seconds: Option<i64>) {
        self.span.record("freshness", reason);
        if let Some(ttl) = ttl_seconds {
            self.span.record("ttl_seconds", ttl);
        }
    }

    pub async fn send(
        &self,
        transport: &dyn Transport,
        request: Request,
        queued: Duration,
        cached: bool,
    ) -> Result<Response, crate::Error> {
        let result = transport.send(request).instrument(self.span.clone()).await;
        self.sent(
            result.as_ref().ok().map(|r| (r.status, r.body.len())),
            cached,
            queued,
        );
        result
    }

    /// The same exchange with the body still streaming: the record logs when
    /// headers arrive, so it carries no byte count.
    pub async fn send_streaming(
        &self,
        transport: &dyn Transport,
        request: Request,
        queued: Duration,
        cached: bool,
    ) -> Result<crate::Streaming, crate::Error> {
        let result = transport
            .send_streaming(request)
            .instrument(self.span.clone())
            .await;
        self.sent(result.as_ref().ok().map(|r| (r.status, 0)), cached, queued);
        result
    }

    /// Log a sent exchange: its status and body size when it was answered,
    /// and whether a `cached` entry's validators made it a hit.
    fn sent(&self, response: Option<(StatusCode, usize)>, cached: bool, queued: Duration) {
        let outcome = match response {
            Some((status, _)) if status == 304 => "304",
            Some((status, _)) if cached && status == 200 => "200",
            _ => "miss",
        };
        self.finish(response, outcome, queued);
    }

    fn finish(&self, response: Option<(StatusCode, usize)>, outcome: &str, queued: Duration) {
        tracing::debug!(parent: &self.span,
            status = response.map_or(0, |(status, _)| status.as_u16()), cache = outcome,
            bytes = response.map_or(0, |(_, bytes)| bytes),
            queued_ms = queued.as_secs_f64() * 1000.0,
            total_ms = self.started.elapsed().as_secs_f64() * 1000.0,
            connection_reuse = "unavailable", connect_tls_ms = "unavailable",
            "request"
        );
    }
}

/// Scope guard so errors also close phase spans; safe across async suspension.
pub struct PhaseTrace {
    name: &'static str,
    started: Instant,
}
impl PhaseTrace {
    pub fn new(name: &'static str) -> Self {
        tracing::debug!(target: "patchula_http", phase = name, "phase.start");
        Self {
            name,
            started: Instant::now(),
        }
    }
}
impl Drop for PhaseTrace {
    fn drop(&mut self) {
        tracing::debug!(target: "patchula_http", phase = self.name, total_ms = self.started.elapsed().as_secs_f64() * 1000.0, "phase.end");
    }
}

/// The time spent in named steps, summed over the work that ran side by
/// side, so a step's sum can exceed the wall time it took.
#[derive(Default)]
pub struct Steps(Mutex<BTreeMap<&'static str, Duration>>);
impl Steps {
    /// Times `name` until the guard drops, so an early return counts too.
    #[must_use]
    pub fn start(&self, name: &'static str) -> Step<'_> {
        Step {
            steps: self,
            name,
            started: Instant::now(),
        }
    }
    /// What was timed since the last call.
    pub fn take(&self) -> BTreeMap<&'static str, Duration> {
        std::mem::take(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// A step being timed; see [`Steps::start`].
pub struct Step<'a> {
    steps: &'a Steps,
    name: &'static str,
    started: Instant,
}
impl Drop for Step<'_> {
    fn drop(&mut self) {
        let mut steps = self.steps.0.lock().unwrap_or_else(PoisonError::into_inner);
        *steps.entry(self.name).or_default() += self.started.elapsed();
    }
}

#[cfg(test)]
mod shape_tests {
    use super::shaped;

    #[test]
    fn token_shapes_count_only_at_a_word_boundary() {
        assert!(shaped("ghp_abc123"));
        assert!(shaped("x-npm_abc"));
        assert!(!shaped("task-1"));
        assert!(!shaped("v1.0.0.info"));
        assert!(!shaped("@v"));
    }
}
