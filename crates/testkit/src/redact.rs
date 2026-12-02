use crate::Error;
use crate::{Body, failure};
use regex::Regex;
use reqwest::Url;
use serde_json::Value;

const MARKER: &str = "[REDACTED]";

#[derive(Clone)]
pub struct Redactor {
    patterns: Vec<Regex>,
    /// The token shapes as they occur in a repository's files, where
    /// `npm_config_cache` and "basic auth" are ordinary text: a prefix
    /// followed by a run of at least 20 letters and digits, which every
    /// token of those shapes has and identifiers and prose do not.
    file_patterns: Vec<Regex>,
    literals: Vec<String>,
}

impl Default for Redactor {
    fn default() -> Self {
        // The token shapes the HTTP layer owns, each a prefix at a word
        // boundary: `sk-` inside `task-1` is not a key. Recordings add a long-run
        // `v1.` pattern of their own: only a long run after it is a token, so
        // versions such as v1.2.3 survive.
        let shapes = patchula_http::TOKEN_SHAPES
            .iter()
            .map(|shape| regex::escape(shape))
            .collect::<Vec<_>>()
            .join("|");
        Self {
            patterns: vec![
                Regex::new(&format!(r"\b(?:{shapes})[A-Za-z0-9_.\-]+"))
                    .expect("static token regex"),
                Regex::new(r"v1\.[A-Za-z0-9_]{20,}").expect("static token regex"),
                Regex::new(r"(?i)(?:bearer|basic)\s+[A-Za-z0-9+/_-]+(?:\.[A-Za-z0-9+/_=-]+)*")
                    .expect("static authorization regex"),
            ],
            file_patterns: vec![
                Regex::new(&format!(r"\b(?:{shapes})[A-Za-z0-9_\-]*?[A-Za-z0-9]{{20}}"))
                    .expect("static token regex"),
                Regex::new(r"\bv1\.[A-Za-z0-9]{20}").expect("static token regex"),
            ],
            literals: Vec::new(),
        }
    }
}

impl Redactor {
    pub fn with_literals(mut self, values: impl IntoIterator<Item = String>) -> Self {
        self.literals
            .extend(values.into_iter().filter(|value| !value.is_empty()));
        self
    }

    fn sensitive(name: &str) -> bool {
        let name = name.to_ascii_lowercase().replace('-', "_");
        matches!(
            name.as_str(),
            "auth" | "key" | "apikey" | "jwt" | "session" | "session_id"
        ) || [
            "authorization",
            "cookie",
            "token",
            "password",
            "secret",
            "credential",
            "api_key",
            "access_key",
            "signature",
        ]
        .iter()
        .any(|needle| name.contains(needle))
    }

    pub fn text(&self, text: &str) -> String {
        static URLS: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let urls =
            URLS.get_or_init(|| Regex::new(r#"https?://[^\s<>\"\\]+"#).expect("static URL regex"));
        // A URL with nothing to redact keeps its bytes, so a body checked
        // against its digest still matches it.
        let text = urls.replace_all(text, |captures: &regex::Captures<'_>| {
            Url::parse(&captures[0])
                .map(|url| {
                    if self.keeps(&url) {
                        captures[0].to_owned()
                    } else {
                        self.url(&url)
                    }
                })
                .unwrap_or_else(|_| MARKER.into())
        });
        self.pattern_text(&text)
    }

    fn pattern_text(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for literal in &self.literals {
            text = text.replace(literal, MARKER);
        }
        for pattern in &self.patterns {
            text = pattern
                .replace_all(&text, |caps: &regex::Captures<'_>| {
                    // WWW-Authenticate has a scheme followed by public parameters,
                    // not a credential. Preserve it so recorded challenges replay.
                    if caps[0].eq_ignore_ascii_case("Bearer realm") {
                        caps[0].to_owned()
                    } else {
                        MARKER.into()
                    }
                })
                .into_owned();
        }
        text
    }

    /// Whether `text`, a repository file, holds a credential: one of the
    /// literals or a token by [`Self::file_patterns`]. A URL's userinfo is
    /// not one: files hold placeholders there.
    pub(crate) fn has_credential(&self, text: &str) -> bool {
        self.literals
            .iter()
            .any(|literal| text.contains(literal.as_str()))
            || self
                .file_patterns
                .iter()
                .any(|pattern| pattern.is_match(text))
    }

    pub fn field(&self, name: &str, value: &str) -> String {
        if Self::sensitive(name) {
            MARKER.into()
        } else {
            self.text(value)
        }
    }

    /// Whether `url` has nothing to redact, whatever its serialization.
    fn keeps(&self, url: &Url) -> bool {
        let path = percent_encoding::percent_decode_str(url.path()).decode_utf8_lossy();
        url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && self.pattern_text(&path) == path
            && url
                .query_pairs()
                .all(|(name, value)| self.field(&name, &value) == value)
    }

    pub fn url(&self, url: &Url) -> String {
        let mut result = url.clone();
        if !result.username().is_empty() {
            let _ = result.set_username("redacted");
        }
        if result.password().is_some() {
            let _ = result.set_password(Some("redacted"));
        }
        result.set_fragment(None);
        let decoded_path = percent_encoding::percent_decode_str(result.path()).decode_utf8_lossy();
        let redacted_path = self.pattern_text(&decoded_path);
        if redacted_path != decoded_path {
            result.set_path(&redacted_path);
        }
        let pairs: Vec<_> = result
            .query_pairs()
            .map(|(name, value)| (name.to_string(), self.field(&name, &value)))
            .collect();
        if result.query().is_some() {
            result.query_pairs_mut().clear().extend_pairs(pairs);
        }
        self.pattern_text(result.as_str())
    }

    fn json(&self, value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    if Self::sensitive(name) {
                        *value = Value::String(MARKER.into());
                    } else {
                        self.json(value);
                    }
                }
            }
            Value::Array(values) => {
                for value in values {
                    self.json(value);
                }
            }
            Value::String(text) => {
                *text = match Url::parse(text) {
                    Ok(url) if matches!(url.scheme(), "https" | "http") => self.url(&url),
                    _ => self.text(text),
                };
            }
            _ => {}
        }
    }

    pub(crate) fn body(&self, body: &mut Body) {
        match body {
            Body::Json(value) => self.json(value),
            Body::Text(text) => *text = self.text(text),
        }
    }

    /// Scan both raw bytes and parsed values, so JSON escaping cannot hide tokens.
    pub fn check(&self, bytes: &[u8]) -> Result<(), Error> {
        let text = String::from_utf8_lossy(bytes);
        if self.text(&text) != text {
            return Err(failure("possible secret in cassette"));
        }
        let mut json: Value =
            serde_json::from_slice(bytes).map_err(|_| failure("invalid cassette JSON"))?;
        let before = json.clone();
        // Header names occur in nested maps; replace entire sensitive values.
        self.json(&mut json);
        normalize_redacted_headers(&mut json);
        let mut before = before;
        normalize_redacted_headers(&mut before);
        if before != json {
            return Err(failure("possible secret in cassette fields or URL"));
        }
        Ok(())
    }
}

fn normalize_redacted_headers(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                if Redactor::sensitive(name)
                    && value
                        .as_array()
                        .is_some_and(|values| values.iter().all(|value| value == MARKER))
                {
                    *value = Value::String(MARKER.into());
                } else {
                    normalize_redacted_headers(value);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                normalize_redacted_headers(value);
            }
        }
        _ => {}
    }
}
