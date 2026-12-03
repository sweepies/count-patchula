//! Strict, local Pkl configuration evaluation and discovery.
#![forbid(unsafe_code)]

mod imports;
pub use imports::{PklImport, import_files, pkl_imports};
mod matching;
pub use matching::{ConfigRegex, Filter, Pattern, Patterns};
mod model;
mod package;
mod pkl_package;
pub use pkl_package::{PklPackage, VERSION_PLACEHOLDER, github_segment, pkl_semver};
pub mod settings;
pub use package::{PackageId, Registry, join_package, split_package};
mod validate;
mod virtual_files;
pub use model::*;
pub use patchula_words::Window;
pub use virtual_files::load_files;

use chrono::Timelike;
use chrono::{DateTime, Duration, Utc};
use miette::{Diagnostic, IntoDiagnostic, NamedSource, SourceSpan, WrapErr};
use std::path::{Component, Path, PathBuf};

/// `path` with `.` and `..` resolved, or `None` when it climbs out of the
/// tree it started in. The one normaliser the import walk and the virtual
/// filesystem share.
fn normalize_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            part => normalized.push(part.as_os_str()),
        }
    }
    Some(normalized)
}

/// The schema is part of the executable, independent of the current directory.
pub const SCHEMA: &str = include_str!("../../../PatchulaConfig.pkl");

/// The schema module's file name. A config amends it; the Count supplies it
/// when the repository has no copy of its own.
pub const SCHEMA_NAME: &str = "PatchulaConfig.pkl";

/// The longest branch name the Count writes.
pub const MAX_BRANCH_LEN: usize = 240;
/// Room every branch keeps after `prs.branch` for its label: the longest
/// label the Count always writes plus a collision suffix. The update crate
/// asserts at compile time that its fixed labels fit.
pub const BRANCH_LABEL_ROOM: usize = 40;
/// The longest `prs.branch` a config may set, so every fixed label still
/// fits under [`MAX_BRANCH_LEN`].
pub const MAX_BRANCH_PREFIX_LEN: usize = MAX_BRANCH_LEN - BRANCH_LABEL_ROOM;

/// The starter `patchula.pkl`: the schema's defaults and nothing else. The CLI
/// writes it when a working tree has none.
pub const STARTER: &str = include_str!("../../../examples/defaults.pkl");

/// The config a repository gets from `STARTER`, evaluated without touching disk.
pub fn defaults() -> miette::Result<Config> {
    let path = format!("/repo/{CONFIG_PATH}");
    load_files(
        &path,
        std::collections::BTreeMap::from([(path.clone(), STARTER.to_owned())]),
    )
}

/// Parse a cron expression whose day-of-week field uses standard numbering, where
/// 0 and 7 are Sunday and 1 is Monday. The underlying parser counts from 1 for
/// Sunday, so numbers there are rewritten as day names first. `seconds` says the
/// expression starts with a seconds field, as the server's sweep schedule does;
/// schedule windows have five fields and run at second zero.
pub fn schedule(expr: &str, seconds: bool) -> Result<cron::Schedule, cron::error::Error> {
    use std::str::FromStr;
    let mut fields: Vec<String> = expr.split_whitespace().map(str::to_owned).collect();
    if !seconds {
        fields.insert(0, "0".into());
    }
    if let Some(weekdays) = fields.get_mut(5) {
        *weekdays = weekday_names(weekdays);
    }
    cron::Schedule::from_str(&fields.join(" "))
}

/// A day-of-week field in standard numbering as the parser's day names. A field
/// that already uses names, or that cannot be read as numbers, is left alone
/// for the parser to accept or reject.
fn weekday_names(field: &str) -> String {
    const NAMES: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
    let mut days = std::collections::BTreeSet::new();
    for part in field.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => match step.parse::<usize>() {
                Ok(step) if step > 0 => (range, step),
                _ => return field.to_owned(),
            },
            None => (part, 1),
        };
        let (from, to) = match range {
            "*" => (0, 6),
            _ => match range.split_once('-') {
                Some((from, to)) => match (from.parse::<usize>(), to.parse::<usize>()) {
                    (Ok(from), Ok(to)) if from <= to && to <= 7 => (from, to),
                    _ => return field.to_owned(),
                },
                None => match range.parse::<usize>() {
                    // A stepped day runs every `step` days through Sunday, 7.
                    Ok(day) if day <= 7 => (day, if step > 1 { 7 } else { day }),
                    _ => return field.to_owned(),
                },
            },
        };
        days.extend((from..=to).step_by(step).map(|day| day % 7));
    }
    if days.len() == 7 {
        return "*".into();
    }
    days.into_iter()
        .map(|day| NAMES[day])
        .collect::<Vec<_>>()
        .join(",")
}

/// Whether one of the window's cron times fell after the repository's
/// previous run (`since`) and at or before `now`, in the window's own
/// timezone. However often runs happen, a daily time is due on the first
/// run after it. With no previous run recorded, the current minute must be
/// one of those times.
fn window_due(window: &Window, since: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    let Ok(zone) = window.zone.parse::<chrono_tz::Tz>() else {
        return false;
    };
    let local = now.with_timezone(&zone);
    let from = since
        .filter(|since| *since < now)
        .map_or(local - Duration::minutes(1), |since| {
            since.with_timezone(&zone)
        });
    window.cron.iter().any(|expr| {
        schedule(expr, false)
            .ok()
            .and_then(|s| s.after(&from).next())
            .is_some_and(|t| t <= local)
    })
}

/// Whether a schedule lets this run act: one of the windows' cron times fell
/// after `since` and at or before `now`. No windows means no restriction.
pub fn due(windows: &[Window], since: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    windows.is_empty() || windows.iter().any(|w| window_due(w, since, now))
}

/// A window's next cron instant strictly after `from`: the first run time at
/// which [`due`] turns true for a run recorded at `from`. A window that
/// cannot be read — a bad zone or cron — is never due and has no answer.
pub fn window_after(window: &Window, from: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let zone = window.zone.parse::<chrono_tz::Tz>().ok()?;
    let local = from.with_timezone(&zone);
    window
        .cron
        .iter()
        .filter_map(|expr| {
            schedule(expr, false)
                .ok()?
                .after(&local)
                .find(|instant| *instant > local)
        })
        .min()
        .map(|instant| instant.with_timezone(&Utc))
}

/// Whether `instant` (a whole minute) is one of the window's cron times.
fn window_includes(window: &Window, instant: DateTime<Utc>) -> bool {
    window_after(window, instant - Duration::minutes(1)) == Some(instant)
}

/// A window's next edge strictly after `from`, and whether it is an
/// opening: an opening is a cron time whose previous minute is not one; a
/// closing is the minute after the last of a run of consecutive times.
/// Inside a run that does not close within 1,500 minutes, the answer is
/// `from` plus a day, a closing. A window that cannot be read has none.
pub fn next_edge(window: &Window, from: DateTime<Utc>) -> Option<(DateTime<Utc>, bool)> {
    // Inside a run of times: the next edge is its closing. `from`'s own
    // minute counts, as `due` counts it.
    let minute = from
        .with_second(0)
        .and_then(|minute| minute.with_nanosecond(0))
        .unwrap_or(from);
    if window_includes(window, minute) {
        let mut instant = minute;
        for _ in 0..1500 {
            let next = instant + Duration::minutes(1);
            if !window_includes(window, next) {
                return Some((next, false));
            }
            instant = next;
        }
        return Some((from + Duration::days(1), false));
    }
    // Outside: the next time is an opening, since the minute before it is
    // at or before `from` and not one.
    window_after(window, from).map(|first| (first, true))
}

/// FNV-1a over `parts`: stable across processes and releases, unlike
/// std's hasher, for the offsets that spread repositories apart.
pub fn fnv(parts: &[&[u8]]) -> u64 {
    parts
        .iter()
        .flat_map(|part| part.iter())
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

impl Config {
    /// Whether any update this config plans can merge on its own: a merge
    /// policy, a security merge, a rule's merge, or the batch PR's.
    pub fn may_merge(&self) -> bool {
        self.defaults.merge
            || self.security.apply.merge == Some(true)
            || self.rules.iter().any(|rule| rule.apply.merge == Some(true))
            || self.prs.batch_merge
    }
    /// The windows lockfile maintenance runs in: `defaults.windows`, or,
    /// when the repository sets none, Monday from 00:00 UTC plus an offset
    /// of up to four hours fixed by the repository's name, to 04:00 UTC.
    /// The offset spreads every repository's refresh over the morning; the
    /// same rule holds for the server, the CLI and the Action.
    pub fn maintenance_windows(&self, repository: &str) -> Vec<Window> {
        if !self.defaults.windows.is_empty() {
            return self.defaults.windows.clone();
        }
        let offset = fnv(&[repository.to_ascii_lowercase().as_bytes()]) % 240;
        let (hour, minute) = (offset / 60, offset % 60);
        let mut cron = Vec::new();
        if minute == 0 {
            cron.push(format!("* {hour}-3 * * 1"));
        } else {
            cron.push(format!("{minute}-59 {hour} * * 1"));
            if hour < 3 {
                cron.push(format!("* {}-3 * * 1", hour + 1));
            }
        }
        vec![Window {
            cron,
            zone: "UTC".into(),
        }]
    }
}

/// A repository's config file, relative to its root.
pub const CONFIG_PATH: &str = "patchula.pkl";

/// Locate a repository's `patchula.pkl`.
/// Absence is distinct from an unreadable path so callers can skip unconfigured repos.
pub fn discover(repo: &Path) -> std::io::Result<Option<PathBuf>> {
    let path = repo.join(CONFIG_PATH);
    match std::fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(path)),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a config file", path.display()),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Evaluate a file or discover a config under a repository directory.
/// Local imports/amends work; network imports and external resource reads are disabled.
pub fn load(path: &Path) -> miette::Result<Config> {
    let path = if path.is_dir() {
        discover(path)
            .into_diagnostic()
            .wrap_err_with(|| format!("cannot discover config in {}", path.display()))?
            .ok_or_else(|| miette::miette!("no patchula.pkl in {}", path.display()))?
    } else {
        path.to_owned()
    };
    let source = std::fs::read_to_string(&path)
        .into_diagnostic()
        .wrap_err_with(|| format!("cannot read config {}", path.display()))?;
    let json = evaluate_local(&path, SCHEMA_NAME, SCHEMA)
        .map_err(|error| evaluation_problem(&path, &source, error))?;
    decode(&path, &source, json)
}

/// Restricted operator modules share the repository evaluator's offline boundary.
/// The bundled schema resolves even when it has not been copied beside the file.
pub fn evaluate_local(
    path: &Path,
    schema_name: &str,
    schema: &str,
) -> miette::Result<serde_json::Value> {
    // Evaluate exactly like API-supplied repository modules. In particular a
    // missing schema must be a real module, so Pkl retains nested class defaults.
    let absolute = std::path::absolute(path).into_diagnostic()?;
    let entry = absolute
        .to_str()
        .ok_or_else(|| miette::miette!("config path {} is not UTF-8", absolute.display()))?
        .to_owned();
    // The module reads are synchronous filesystem reads, so the walk's
    // future completes in one poll and needs no runtime.
    let files =
        futures_executor::block_on(import_files(&entry, schema_name, schema, &mut |module| {
            std::future::ready(match std::fs::read_to_string(module) {
                Ok(text) => Ok(Some(text)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(format!("cannot read config module {module}: {error}")),
            })
        }))
        .map_err(|error| miette::miette!("{error}"))?;
    virtual_files::evaluate(&entry, files)
}

/// An evaluation error that points at no source, such as Pkl's type check of a
/// property, names the file like the Count's own problems do. Its message names
/// the property but not its path, so no assignment is highlighted: one of the
/// same name elsewhere could be the wrong one. An error that already shows its
/// source, such as a syntax error, stays as it is.
fn evaluation_problem(path: &Path, source: &str, error: miette::Report) -> miette::Report {
    if error.source_code().is_some() {
        return error;
    }
    problem(path, source, "", &error.to_string())
}

/// How the key of a map a deserialization error sits under reads in its
/// field path: the map's property name, and the bracketed key.
pub(crate) type KeyedMap<'a> = (&'a str, fn(&str) -> String);

/// A deserialization error's path as the Count writes field paths:
/// `rules[0].select.packages[1]`, with the key of a map `keyed` names in
/// brackets (`security.quietImages[nginx*]`) rather than split at its dots.
/// `.` for the root.
pub(crate) fn field_path(path: &serde_path_to_error::Path, keyed: &[KeyedMap<'_>]) -> String {
    use serde_path_to_error::Segment;
    let mut out = String::new();
    let mut key: Option<fn(&str) -> String> = None;
    for segment in path.iter() {
        let under = key.take();
        match segment {
            Segment::Seq { index } => out.push_str(&format!("[{index}]")),
            Segment::Map { key: name } | Segment::Enum { variant: name } => match under {
                Some(bracketed) => out.push_str(&bracketed(name)),
                None => {
                    if !out.is_empty() {
                        out.push('.');
                    }
                    out.push_str(name);
                    key = keyed
                        .iter()
                        .find(|(map, _)| map == name)
                        .map(|(_, bracketed)| *bracketed);
                }
            },
            Segment::Unknown => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push('?');
            }
        }
    }
    if out.is_empty() { ".".into() } else { out }
}

/// The property a field path ends in, for highlighting: the last name that
/// is not inside a bracketed index or map key, so a key's own dots and
/// brackets never pick an unrelated property. A quoted key (`["a.b"]`) is
/// skipped whole; an unquoted one (`[a.b]`) runs to the end of the path.
fn leaf(field: &str) -> &str {
    let mut leaf = "";
    let mut rest = field;
    loop {
        let end = rest.find(['.', '[']).unwrap_or(rest.len());
        if end > 0 {
            leaf = &rest[..end];
        }
        rest = &rest[end..];
        if let Some(after) = rest.strip_prefix('.') {
            rest = after;
            continue;
        }
        let Some(inside) = rest.strip_prefix('[') else {
            break;
        };
        if let Some(close) = inside.find(']')
            && close > 0
            && inside[..close].bytes().all(|b| b.is_ascii_digit())
        {
            rest = &inside[close + 1..];
        } else if let Some(quoted) = inside.strip_prefix('"') {
            let mut escaped = false;
            let Some(close) = quoted.find(|c| {
                let end = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                end
            }) else {
                break;
            };
            match quoted[close + 1..].strip_prefix(']') {
                Some(after) => rest = after,
                None => break,
            }
        } else {
            break;
        }
    }
    leaf
}

fn decode(path: &Path, source: &str, json: serde_json::Value) -> miette::Result<Config> {
    let config: Config = serde_path_to_error::deserialize(json).map_err(|error| {
        let bracketed: fn(&str) -> String = |key| format!("[{key}]");
        let mut field = field_path(
            error.path(),
            &[("quietImages", bracketed), ("quiet", bracketed)],
        );
        let detail = error.inner().to_string();
        if let Some(unknown) = detail
            .strip_prefix("unknown field `")
            .and_then(|text| text.split('`').next())
        {
            field = if field == "." {
                unknown.to_owned()
            } else if field.rsplit('.').next() == Some(unknown) {
                field
            } else {
                format!("{field}.{unknown}")
            };
        }
        let message = format!("{field}: {detail}");
        problem(path, source, &field, &message)
    })?;
    config
        .validate()
        .map_err(|issue| problem(path, source, &issue.field, &issue.message))?;
    Ok(config)
}

#[derive(Debug, thiserror::Error, Diagnostic)]
#[error("invalid configuration {path}: {message}")]
#[diagnostic(code(patchula::config))]
struct ConfigProblem {
    path: String,
    message: String,
    #[source_code]
    src: NamedSource<String>,
    #[label("check this property")]
    span: Option<SourceSpan>,
}

pub fn problem(path: &Path, source: &str, field: &str, message: &str) -> miette::Report {
    // Highlight only an unambiguous property assignment in this file. Inherited
    // properties have no source map after evaluation; never invent their location.
    let leaf = leaf(field);
    // No name, nothing to find: an empty pattern would match at every byte.
    let assignments: Vec<_> = if leaf.is_empty() {
        Vec::new()
    } else {
        source
            .match_indices(leaf)
            .filter(|(offset, _)| {
                let before = &source[..*offset];
                let after = &source[*offset + leaf.len()..];
                before
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric() && c != '_')
                    && after.trim_start().starts_with(['=', ':', '{'])
            })
            .collect()
    };
    let span = if assignments.len() == 1 {
        Some((assignments[0].0, leaf.len()).into())
    } else {
        None
    };
    miette::Report::new(ConfigProblem {
        path: path.display().to_string(),
        message: message.to_owned(),
        src: NamedSource::new(path.display().to_string(), source.to_owned()),
        span,
    })
}

/// A settings file's problem at `field`, its span highlighted when the file
/// still reads. `None` — the schema's defaults — or an unreadable file gets
/// the bare message.
pub fn settings_problem(path: Option<&Path>, field: &str, message: &str) -> miette::Report {
    match path.and_then(|path| std::fs::read_to_string(path).ok().map(|s| (path, s))) {
        Some((path, source)) => problem(path, &source, field, message),
        None => miette::miette!("{message}"),
    }
}
