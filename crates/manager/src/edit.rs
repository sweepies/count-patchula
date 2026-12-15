//! Surgical edits against the exact extracted UTF-8 contents.
use crate::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
}

/// Render only extracted scalars; surrounding documents are never serialized.
pub fn edits(
    dep: &Dependency,
    text: &str,
    value: &str,
    digest: Option<&str>,
) -> Result<Vec<Edit>, String> {
    match dep.proposing().edits {
        Edits::ReportOnly(reason) => return Err(reason.into()),
        // A locked input is never declared: the tool rewrites the lock.
        Edits::Relock | Edits::Regenerate => return Ok(Vec::new()),
        Edits::Manifest => {}
    }
    // The version lives in the root entry, which is edited in its place.
    if let EditForm::Inherited { file, .. } = &dep.form {
        return Err(format!(
            "{} is inherited from {file}, and moves only with that declaration",
            dep.name
        ));
    }
    let descriptor = ecosystem(dep.manager);
    let raw = text
        .get(dep.location.start..dep.location.end)
        .ok_or("invalid UTF-8 edit range")?;
    if let EditForm::Captured { digest: span } = &dep.form {
        return captured_edits(dep, text, raw, value, digest, span.clone());
    }
    let replacement = if dep.proposing().pin.comment {
        if value.is_empty()
            || value.contains([' ', '\t', '\r', '\n', '\0', '\'', '"', '#', '@', '\\'])
            || digest.is_some_and(|d| !crate::commit_hash(d))
        {
            return Err("invalid action ref or commit digest".into());
        }
        if dep.digest.is_some() && value != dep.current && digest.is_none() {
            return Err("cannot change a pinned action without its target digest".into());
        }
        actions::replacement(dep, text, value, digest)?
    } else if dep.kind == DependencyKind::Runner {
        actions::runner_replacement(dep, text, value)?
    } else if matches!(dep.form, EditForm::Image { .. }) {
        return image_edits(dep, text, raw, value, digest);
    } else if dep.proposing().pin.checksum {
        quote(dep, raw, &crate::pkl::replacement(dep, raw, value, digest)?)?
    } else {
        let current = scalar(dep, raw)?;
        let target = match descriptor.declared_form(dep, &current, value)? {
            Some(form) => form,
            None => {
                if current != dep.current {
                    return Err(format!(
                        "extracted scalar does not match {} at {}",
                        dep.name, dep.location.pointer
                    ));
                }
                value.into()
            }
        };
        quote(dep, raw, &target)?
    };
    Ok(vec![Edit {
        start: dep.location.start,
        end: dep.location.end,
        replacement,
    }])
}

/// Why a value cannot be read or written at an inherited reference.
const INHERITED: &str = "an inherited reference holds no value of its own";

fn scalar(dep: &Dependency, raw: &str) -> Result<String, String> {
    let syntax = dep.form.syntax().ok_or(INHERITED)?;
    if syntax == Syntax::Json {
        serde_json::from_str(raw).map_err(|e| e.to_string())
    } else if syntax == Syntax::Yaml {
        let value: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(raw).map_err(|e| e.to_string())?;
        // Any plain scalar that is no string, a number, boolean or null,
        // is read as written, as extraction reads it: a tag `1.10` is not
        // the float 1.1, and `true` or `null` is the text a tool sees.
        Ok(match value {
            serde_yaml_ng::Value::String(text) => text,
            serde_yaml_ng::Value::Number(_)
            | serde_yaml_ng::Value::Bool(_)
            | serde_yaml_ng::Value::Null => raw.trim().into(),
            _ => return Err("the located YAML value is not a scalar".into()),
        })
    } else if syntax == Syntax::Toml {
        let doc = toml_edit::Document::parse(format!("v = {raw}")).map_err(|e| e.to_string())?;
        doc["v"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "unsupported TOML scalar".into())
    } else {
        Ok(raw.into())
    }
}
fn quote(dep: &Dependency, raw: &str, target: &str) -> Result<String, String> {
    if target.contains(['\n', '\r', '\0']) {
        return Err("multiline or NUL update is not supported".into());
    }
    let syntax = dep.form.syntax().ok_or(INHERITED)?;
    if syntax == Syntax::InnerToken && target.contains(['"', '\'', '\\']) {
        return Err("unsafe replacement inside a TOML string".into());
    }
    if syntax == Syntax::Json || raw.starts_with('"') {
        if raw.starts_with("\"\"\"") {
            if target.contains(['"', '\\']) {
                return Err("unsafe multiline TOML replacement".into());
            }
            return Ok(format!("\"\"\"{target}\"\"\""));
        }
        return serde_json::to_string(target).map_err(|e| e.to_string());
    }
    if raw.starts_with('\'') {
        let delimiter = if raw.starts_with("'''") { "'''" } else { "'" };
        let escaped = if syntax == Syntax::Yaml {
            target.replace('\'', "''")
        } else {
            if target.contains('\'') {
                return Err("unsafe literal string replacement".into());
            }
            target.into()
        };
        return Ok(format!("{delimiter}{escaped}{delimiter}"));
    }
    if syntax == Syntax::Yaml {
        // A plain scalar stays plain only when YAML reads it back as this
        // very text. Anything else, a number such as `1.10` (read as 1.1)
        // or `20240101` (rendered by Helm as 2.0240101e+07) included, is
        // quoted.
        if !plain_yaml(target) {
            return serde_json::to_string(target).map_err(|e| e.to_string());
        }
    } else if syntax == Syntax::Gradle {
        // Gradle versions sit inside script strings and properties, where
        // quotes, `$` and backslashes would change their meaning.
        if !target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
        {
            return Err("unsafe replacement inside a Gradle string".into());
        }
    } else if syntax == Syntax::Inner {
        // Gem requirements sit inside a Ruby string and Composer constraints
        // inside a JSON string; both may contain spaces (`^7.0 || ^8.0`).
        if target.contains(['"', '\'', '\\']) {
            return Err("unsafe replacement inside a quoted requirement".into());
        }
    } else if syntax != Syntax::Text && target.chars().any(char::is_whitespace) {
        return Err("unsafe unquoted replacement".into());
    }
    Ok(target.into())
}

/// Whether `target`, written as a plain YAML scalar, reads back as the
/// string `target`. Checked under YAML 1.2 (serde_yaml_ng) and the YAML 1.1
/// spellings Go and Ruby parsers still give other types: `yes` and `on`,
/// `010` octals, `1_000` integers, sexagesimals like `1:20` and floats.
fn plain_yaml(target: &str) -> bool {
    let Ok(parsed) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(target) else {
        return false;
    };
    if parsed.as_str() != Some(target) {
        return false;
    }
    static YAML_1_1: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^(?:y|Y|yes|Yes|YES|n|N|no|No|NO|on|On|ON|off|Off|OFF",
            r"|[-+]?(?:[0-9][0-9_]*)?\.[0-9_]*(?:[eE][-+]?[0-9]+)?",
            r"|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+(?:\.[0-9_]*)?",
            r"|[-+]?0b[01_]+|[-+]?0[0-7_]+|[-+]?0x[0-9a-fA-F_]+|[-+]?[0-9][0-9_]*",
            r"|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN)|~|null|Null|NULL|=)$"
        ))
        .expect("YAML 1.1 scalar pattern")
    });
    !YAML_1_1.is_match(target)
}

/// A custom extractor's `current` and the digest it captured apart from it,
/// each rewritten in its own place: the digest of the tag written, never a
/// new tag beside the old digest.
fn captured_edits(
    dep: &Dependency,
    text: &str,
    raw: &str,
    value: &str,
    digest: Option<&str>,
    span: std::ops::Range<usize>,
) -> Result<Vec<Edit>, String> {
    if raw != dep.current {
        return Err(format!(
            "extracted scalar does not match {} at {}",
            dep.name, dep.location.pointer
        ));
    }
    if text.get(span.clone()) != dep.digest.as_deref() {
        return Err(format!("extracted digest does not match {}", dep.name));
    }
    if let Some(digest) = digest
        && !patchula_config::captured_digest(dep.source)
            .is_some_and(|kind| captured_digest(kind, digest))
    {
        return Err(format!("invalid digest {digest:?} for {}", dep.source));
    }
    if value != dep.current && digest.is_none() {
        return Err("cannot change a pinned dependency without its target digest".into());
    }
    let mut out = vec![Edit {
        start: dep.location.start,
        end: dep.location.end,
        replacement: quote(dep, raw, value)?,
    }];
    if let Some(digest) = digest {
        out.push(Edit {
            start: span.start,
            end: span.end,
            replacement: digest.into(),
        });
    }
    Ok(out)
}

/// Whether `digest` is the kind of digest a capture of `kind` holds.
pub(crate) fn captured_digest(kind: patchula_config::CapturedDigest, digest: &str) -> bool {
    match kind {
        patchula_config::CapturedDigest::Content => content_digest(digest),
        patchula_config::CapturedDigest::Commit => {
            matches!(digest.len(), 40 | 64) && digest.bytes().all(|b| b.is_ascii_hexdigit())
        }
    }
}

/// Whether `digest` is a `sha256:` or `sha512:` content digest.
pub(crate) fn content_digest(digest: &str) -> bool {
    digest.split_once(':').is_some_and(|(algorithm, hash)| {
        matches!((algorithm, hash.len()), ("sha256", 64) | ("sha512", 128))
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

fn image_edits(
    dep: &Dependency,
    text: &str,
    raw: &str,
    value: &str,
    digest: Option<&str>,
) -> Result<Vec<Edit>, String> {
    let EditForm::Image {
        digest: field,
        comment,
        ..
    } = &dep.form
    else {
        unreachable!("image_edits called for non-image edit form");
    };
    let comment = *comment;
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        || digest.is_some_and(|d| !content_digest(d))
    {
        return Err("invalid image tag or content digest".into());
    }
    let literal = if comment {
        raw.split_once(" #").map_or(raw, |(a, _)| a).trim_end()
    } else {
        raw
    };
    let suffix = &raw[literal.len()..];
    let current = scalar(dep, literal)?;
    if dep.digest.is_some() && value != dep.current && digest.is_none() {
        return Err("cannot change a pinned image without its target digest".into());
    }
    let mut out = Vec::new();
    let target = if let DigestField::Existing(pointer) | DigestField::Insert(pointer) = field {
        let pointer = pointer.as_str();
        if current != dep.current {
            return Err("image tag location mismatch".into());
        }
        let tag_replacement = format!("{}{suffix}", quote(dep, literal, value)?);
        if let Some(digest) = digest {
            let parsed = crate::yaml_locations::parse_with_mappings(&crate::Lines::new(text))?;
            if let Some(location) = parsed
                .locations
                .get(pointer)
                .filter(|location| location.start < location.end)
            {
                let old = text
                    .get(location.start..location.end)
                    .ok_or("invalid digest range")?;
                out.push(Edit {
                    start: location.start,
                    end: location.end,
                    replacement: quote(dep, old, digest)?,
                });
                out.push(Edit {
                    start: dep.location.start,
                    end: dep.location.end,
                    replacement: tag_replacement,
                });
                return Ok(out);
            }
            let Some((digest_parent, digest_key)) = pointer.rsplit_once('/') else {
                return Err("invalid YAML digest pointer".into());
            };
            let Some((tag_parent, tag_key)) = dep.location.pointer.rsplit_once('/') else {
                return Err("invalid YAML tag pointer".into());
            };
            if digest_parent != tag_parent {
                return Err("YAML digest field must share its tag's mapping".into());
            }
            let Some(mapping) = parsed.mappings.get(digest_parent) else {
                return Err("cannot locate parent YAML mapping for digest field".into());
            };
            let digest_value = quote(dep, literal, digest)?;
            if let Some(&key_start) = mapping.keys.get(digest_key) {
                // A digest key with no value (`digest:`) takes one after its
                // colon, when nothing but a comment follows on its line. Its
                // value must be null in the parsed document: a key whose
                // nested block starts on the next line has nothing after
                // its colon either.
                let empty = crate::yaml::docs(text)
                    .ok()
                    .and_then(|docs| crate::yaml::at(&docs, pointer).map(|v| v.is_null()))
                    .unwrap_or(false);
                if !empty {
                    return Err(
                        "existing YAML digest field is not an editable scalar: it holds a nested or block value, not an empty one"
                            .into(),
                    );
                }
                let colon = text[key_start..]
                    .find(':')
                    .map(|n| key_start + n)
                    .filter(|&colon| {
                        let rest = text[colon + 1..].split('\n').next().unwrap_or_default();
                        let rest = rest.trim_start();
                        text[key_start..colon].trim().trim_matches(['"', '\'']) == digest_key
                            && (rest.trim_end().is_empty() || rest.starts_with('#'))
                    })
                    .ok_or("existing YAML digest field is not an editable scalar")?;
                out.push(Edit {
                    start: colon,
                    end: colon + 1,
                    replacement: format!(": {digest_value}"),
                });
                out.push(Edit {
                    start: dep.location.start,
                    end: dep.location.end,
                    replacement: tag_replacement,
                });
                return Ok(out);
            }
            if matches!(field, DigestField::Existing(_)) {
                return Err(
                    "this field has no digest beside it to add; pin the digest where the tool reads one"
                        .into(),
                );
            }
            if mapping.flow {
                out.push(Edit {
                    start: dep.location.start,
                    end: dep.location.end,
                    replacement: format!("{tag_replacement}, {digest_key}: {digest_value}"),
                });
            } else {
                let Some(&key_start) = mapping.keys.get(tag_key) else {
                    return Err("cannot locate YAML tag key for digest insertion".into());
                };
                let key_line_start = text[..key_start].rfind('\n').map_or(0, |n| n + 1);
                let indent = &text[key_line_start..key_start];
                if !indent.bytes().all(|b| matches!(b, b' ' | b'\t')) {
                    return Err("cannot determine indentation for YAML digest field".into());
                }
                let (line_end, newline) = match text[dep.location.end..].find('\n') {
                    Some(n) => {
                        let nl = dep.location.end + n;
                        if nl > dep.location.end && text.as_bytes().get(nl - 1) == Some(&b'\r') {
                            (nl - 1, "\r\n")
                        } else {
                            (nl, "\n")
                        }
                    }
                    None => (
                        text.len(),
                        if text.contains("\r\n") { "\r\n" } else { "\n" },
                    ),
                };
                let tail = &text[dep.location.end..line_end];
                out.push(Edit {
                    start: dep.location.start,
                    end: line_end,
                    replacement: format!(
                        "{tag_replacement}{tail}{newline}{indent}{digest_key}: {digest_value}"
                    ),
                });
            }
            return Ok(out);
        }
        value.into()
    } else if *field == DigestField::Tag {
        // The tag alone, with the digest after it: `1.27.0@sha256:…`.
        if current.split('@').next() != Some(dep.current.as_str()) {
            return Err("image tag location mismatch".into());
        }
        let digest = digest.or(dep.digest.as_deref());
        format!(
            "{value}{}",
            digest.map_or(String::new(), |d| format!("@{d}"))
        )
    } else {
        let prefix = if current.starts_with("docker://") {
            "docker://"
        } else {
            ""
        };
        let image = current.strip_prefix(prefix).unwrap();
        let base = image.split('@').next().unwrap();
        let expected = format!("{}:{}", dep.package, dep.current);
        if base != expected && !(base == dep.package && dep.current == "latest") {
            return Err(
                "image location contains an expression or expanded ARG; no safe literal edit"
                    .into(),
            );
        }
        let digest = digest.or(dep.digest.as_deref());
        format!(
            "{prefix}{}:{value}{}",
            dep.package,
            digest.map_or(String::new(), |d| format!("@{d}"))
        )
    };
    out.push(Edit {
        start: dep.location.start,
        end: dep.location.end,
        replacement: format!("{}{suffix}", quote(dep, literal, &target)?),
    });
    Ok(out)
}

/// Reject ambiguous overlaps before producing any edited contents.
pub fn apply(text: &str, mut edits: Vec<Edit>) -> Result<String, String> {
    edits.sort_by(|a, b| (a.start, a.end, &a.replacement).cmp(&(b.start, b.end, &b.replacement)));
    edits.dedup();
    let mut end = 0;
    for edit in &edits {
        if edit.start < end || edit.start >= edit.end || text.get(edit.start..edit.end).is_none() {
            return Err("overlapping or invalid manifest edits".into());
        }
        end = edit.end;
    }
    let mut result = text.to_owned();
    for edit in edits.into_iter().rev() {
        result.replace_range(edit.start..edit.end, &edit.replacement);
    }
    Ok(result)
}
