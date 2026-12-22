//! The release-age wait of a lockfile refresh. A refresh moves packages no
//! update names, and not every package manager waits, so the locks it wrote
//! are read back and each release they newly record is dated.
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use futures_util::StreamExt;
use patchula_config::PackageId;
use patchula_datasource::{Client, Published};
use patchula_lockfiles::{Failure, GeneratedFile, Work, refreshes};
use patchula_manager::{Releases, roles};
use patchula_versioning::Ecosystem;
use patchula_words::LookupErrorKind;
use std::collections::BTreeMap;

/// How many packages are looked up at once.
const LOOKUPS: usize = 16;
/// How many releases a reason names.
const NAMED: usize = 5;

/// One release whose age decides whether the refresh goes through.
struct Checked {
    id: PackageId,
    version: String,
    /// The date its lockfile records.
    recorded: Option<String>,
    /// The refresh replaced this release with a lower one.
    lowered: bool,
    wait: Duration,
}

/// Refuse the refresh in `files` while a release it newly locks is inside
/// the wait, or while one it replaced with a lower release is: then the
/// wait itself is why the tool went back.
pub(crate) async fn check(
    sources: &Client,
    work: &Work<'_>,
    files: &BTreeMap<String, GeneratedFile>,
    now: DateTime<Utc>,
) -> Result<(), Failure> {
    let mut checks = Vec::new();
    for (path, file) in files {
        let leaf = roles::leaf(path);
        let wait = work
            .jobs
            .iter()
            .filter(|job| refreshes(job.ecosystem, leaf))
            .map(|job| job.wait_hours)
            .max()
            .unwrap_or(0);
        let Some(content) = file.content.as_deref().filter(|_| wait > 0) else {
            continue;
        };
        let Some(after) = Releases::read(path, content) else {
            continue;
        };
        let before = match &file.base {
            Some(base) => Releases::read(path, &base.content).transpose()?,
            None => None,
        };
        checks.extend(moved(
            before.as_ref(),
            &after?,
            Duration::hours(wait.into()),
        ));
    }
    let mut waiting: Vec<String> = futures_util::stream::iter(checks)
        .map(|release| async move { young(sources, &release, now).await })
        .buffer_unordered(LOOKUPS)
        .filter_map(std::future::ready)
        .collect()
        .await;
    if waiting.is_empty() {
        return Ok(());
    }
    waiting.sort();
    let more = waiting.len().saturating_sub(NAMED);
    waiting.truncate(NAMED);
    let mut reason = format!(
        "the lockfile refresh waits for its release age: {}",
        waiting.join("; ")
    );
    if more > 0 {
        reason.push_str(&format!("; and {more} more"));
    }
    Err(Failure::Refused(reason))
}

/// The releases `after` newly locks, and those of `before` it replaced with
/// a lower one.
fn moved(before: Option<&Releases>, after: &Releases, wait: Duration) -> Vec<Checked> {
    let none = BTreeMap::new();
    let mut out = Vec::new();
    for (id, versions) in after.packages() {
        let scheme = Ecosystem::of(after.scheme(), id.source);
        let old = before
            .and_then(|before| before.packages().get(id))
            .unwrap_or(&none);
        let added = || versions.iter().filter(|(v, _)| !old.contains_key(*v));
        let checked = |(version, recorded): (&String, &Option<String>), lowered| Checked {
            id: id.clone(),
            version: version.clone(),
            recorded: recorded.clone(),
            lowered,
            wait,
        };
        out.extend(added().map(|release| checked(release, false)));
        out.extend(
            old.iter()
                .filter(|(v, _)| !versions.contains_key(*v))
                .filter(|(v, _)| added().any(|(new, _)| lower(scheme, new, v)))
                .map(|release| checked(release, true)),
        );
    }
    out
}

/// Whether `new` is a lower release than `old`.
fn lower(scheme: Ecosystem, new: &str, old: &str) -> bool {
    match (scheme.parse(new), scheme.parse(old)) {
        (Ok(new), Ok(old)) => scheme.order(&new, &old).is_lt(),
        _ => false,
    }
}

/// Why `release` is inside the wait, or `None` when it is not or nothing
/// dates it.
async fn young(sources: &Client, release: &Checked, now: DateTime<Utc>) -> Option<String> {
    let name = format!("{} {}", shown(&release.id), release.version);
    let published = match release.recorded.as_deref().and_then(Published::parse) {
        Some(published) => published,
        None => match sources.lookup(&release.id).await {
            Ok(catalog) => {
                let version = catalog
                    .versions
                    .into_iter()
                    .find(|v| v.version == release.version)?;
                if version.unchecked {
                    return Some(format!("the registry did not date {name}"));
                }
                version.published_at?
            }
            // The next run may get an answer. A package its registry does
            // not have, or does not show the Count, has no date to wait for.
            Err(error)
                if matches!(
                    error.kind(),
                    LookupErrorKind::Network | LookupErrorKind::RateLimit
                ) =>
            {
                return Some(format!("the date of {name} could not be read: {error}"));
            }
            Err(_) => return None,
        },
    };
    let ready = published.at() + release.wait;
    (ready > now).then(|| {
        let ready = ready.to_rfc3339_opts(SecondsFormat::Secs, true);
        if release.lowered {
            format!("{name} would go back to an older release, and is old enough at {ready}")
        } else {
            format!("{name} is old enough at {ready}")
        }
    })
}

/// The package as people name it, without its registry.
fn shown(id: &PackageId) -> &str {
    patchula_config::split_package(&id.name).map_or(&id.name, |(_, name)| name)
}
