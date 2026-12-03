//! A quiet check's replay reads only the store: catalog views and OSV
//! listings inside their bounds, advisory records and SBOMs already
//! cached, and the digests its candidates' last settles listed, confirmed
//! within their bound. Nothing is read live. What the store cannot answer
//! is a miss, which makes the repositories that read it run in full.
//!
//! The replay is a task-local context ([`Replay`]) around the shared
//! lookup stages, so each stage asks [`current`] whether it serves from
//! the store and books its misses there.
use super::*;
use patchula_cache::watch::{Input, Kind, Listed, scope_column};
use patchula_datasource::AdvisoryQuery;

tokio::task_local! {
    static REPLAY: Arc<Replay>;
}

/// The replay the current task is inside, if any.
pub(crate) fn current() -> Option<Arc<Replay>> {
    REPLAY.try_with(Arc::clone).ok()
}

/// Runs `work` inside `replay`.
pub(crate) async fn scope<F: std::future::Future>(replay: Arc<Replay>, work: F) -> F::Output {
    REPLAY.scope(replay, work).await
}

/// The failure of a read the store could not answer.
pub(crate) fn not_stored() -> Failure {
    Failure {
        kind: LookupErrorKind::Network,
        message: "not fresh in the store; a replay reads nothing live".into(),
    }
}

/// What a replay could not serve from the store, by the input it would
/// have been, and the image packages whose SBOMs were not cached.
#[derive(Debug, Default)]
pub(crate) struct Misses {
    pub reads: crate::inputs::Reads,
    pub sboms: BTreeSet<String>,
}

/// A quiet check's store: the digests its candidates' last settles listed,
/// and what it missed so far.
pub(crate) struct Replay {
    /// Git ref and mutable tag commits.
    git: BTreeMap<DigestKey, Option<String>>,
    /// Image tag digests, each with whether its row is scoped.
    images: BTreeMap<DigestKey, Option<(String, bool)>>,
    misses: std::sync::Mutex<Misses>,
}

impl Replay {
    /// The store `listed` (each candidate's settled input rows) gives at
    /// `now`: every digest row confirmed within its bound. A key two
    /// candidates list with different contents is left out. A public image
    /// row stands in for a read only where no operator entry `covers` the
    /// URL the read would ask for, as a public catalog view does.
    pub(crate) fn new<'a>(
        listed: impl Iterator<Item = &'a Listed>,
        now: i64,
        covers: impl Fn(&str) -> bool,
    ) -> Self {
        fn merge<V: PartialEq>(map: &mut BTreeMap<DigestKey, Option<V>>, key: DigestKey, value: V) {
            map.entry(key)
                .and_modify(|known| {
                    if known.as_ref() != Some(&value) {
                        *known = None;
                    }
                })
                .or_insert(Some(value));
        }
        let mut git = BTreeMap::new();
        let mut images = BTreeMap::new();
        for listed in listed {
            let Some(content) = listed
                .row
                .content
                .clone()
                .filter(|_| listed.row.fresh(now, listed.max_age_ms))
            else {
                continue;
            };
            let Ok(key) = serde_json::from_str::<DigestKey>(&listed.key) else {
                continue;
            };
            match listed.kind {
                Kind::Ref | Kind::Tag => merge(&mut git, key, content),
                Kind::Image => {
                    let scoped = !listed.scope.is_empty();
                    if !scoped
                        && patchula_datasource::manifest_url(&key.0, &key.1)
                            .is_none_or(|url| covers(&url))
                    {
                        continue;
                    }
                    merge(&mut images, key, (content, scoped));
                }
                Kind::Catalog | Kind::Advisory => {}
            }
        }
        Self {
            git,
            images,
            misses: Default::default(),
        }
    }

    /// Books a miss.
    pub(crate) fn miss(&self, book: impl FnOnce(&mut Misses)) {
        book(&mut self.misses.lock().expect("replay misses"));
    }

    /// The misses booked so far.
    pub(crate) fn take_misses(&self) -> Misses {
        std::mem::take(&mut *self.misses.lock().expect("replay misses"))
    }

    /// The commits of `keys`, from the store; a key it does not hold is a
    /// miss.
    pub(crate) fn git(
        &self,
        keys: impl Iterator<Item = DigestKey>,
    ) -> BTreeMap<DigestKey, std::result::Result<String, Failure>> {
        keys.map(|key| {
            let found = self.git.get(&key).cloned().flatten();
            if found.is_none() {
                self.miss(|misses| {
                    misses.reads.git.insert(key.clone());
                });
            }
            (key, found.ok_or_else(not_stored))
        })
        .collect()
    }

    /// The digests of image tags `keys`, from the store; a key it does not
    /// hold is a miss. A scoped row's image is marked in `sent` as a read
    /// that was not public, so its input stays scoped.
    pub(crate) fn images(
        &self,
        keys: impl Iterator<Item = DigestKey>,
        sent: &std::sync::Mutex<BTreeSet<Sent>>,
    ) -> BTreeMap<DigestKey, std::result::Result<String, Failure>> {
        keys.map(|key| {
            let found = match self.images.get(&key).cloned().flatten() {
                Some((digest, scoped)) => {
                    if scoped {
                        sent.lock()
                            .expect("sent packages")
                            .insert(Sent::Image(key.0.clone()));
                    }
                    Ok(digest)
                }
                None => {
                    self.miss(|misses| {
                        misses.reads.images.insert(key.clone());
                    });
                    Err(not_stored())
                }
            };
            (key, found)
        })
        .collect()
    }
}

#[cfg(feature = "testing")]
tokio::task_local! {
    static UNLISTED: DigestKey;
}

/// Runs `work` with every replay in it reading image tag `key` as well, a
/// read no input lists: the replay check must fail it. Test builds only.
#[cfg(feature = "testing")]
pub async fn with_unlisted_replay_read<F: std::future::Future>(
    key: (String, String),
    work: F,
) -> F::Output {
    UNLISTED.scope(key, work).await
}

/// The unlisted read [`with_unlisted_replay_read`] asks for, booked on
/// `replay`. Test builds only; elsewhere nothing.
pub(crate) fn unlisted_read(replay: &Replay, sent: &std::sync::Mutex<BTreeSet<Sent>>) {
    #[cfg(feature = "testing")]
    if let Ok(key) = UNLISTED.try_with(Clone::clone) {
        replay.images(std::iter::once(key), sent);
    }
    #[cfg(not(feature = "testing"))]
    let _ = (replay, sent);
}

/// Whether `misses` holds a read no repository's `inputs` or `packages`
/// account for: the replay read something no input lists, so no
/// repository it touched can be told apart, and none is quiet.
pub(crate) fn unattributed<'a>(
    misses: &Misses,
    inputs: impl Iterator<Item = &'a Input>,
    packages: &BTreeSet<&str>,
) -> bool {
    !crate::inputs::uncovered(&misses.reads, inputs).is_empty()
        || misses
            .sboms
            .iter()
            .any(|package| !packages.contains(package.as_str()))
}

/// Whether `misses` touches a repository with `inputs` and `packages`: a
/// missed read one of its inputs names, or an SBOM of one of its images.
pub(crate) fn touches<'a>(
    misses: &Misses,
    inputs: impl Iterator<Item = &'a Input>,
    mut packages: impl Iterator<Item = &'a str>,
) -> bool {
    let inputs: Vec<&Input> = inputs.collect();
    let missed = |kind: Kind, key: &str| {
        let family = |kind: Kind| if kind == Kind::Tag { Kind::Ref } else { kind };
        inputs
            .iter()
            .any(|input| family(input.kind) == family(kind) && input.key == key)
    };
    misses
        .reads
        .catalogs
        .iter()
        .any(|key| missed(Kind::Catalog, &crate::inputs::catalog_key(key)))
        || misses.reads.advisories.iter().any(|query: &AdvisoryQuery| {
            missed(Kind::Advisory, &crate::inputs::advisory_key(query))
        })
        || misses
            .reads
            .git
            .iter()
            .any(|key| missed(Kind::Ref, &crate::inputs::digest_key(key)))
        || misses
            .reads
            .images
            .iter()
            .any(|key| missed(Kind::Image, &crate::inputs::digest_key(key)))
        || packages.any(|package| misses.sboms.contains(package))
}

/// The replay's `inputs` that do not stand, each named by kind and key: an
/// input stands when it is a row the repository's last settle `listed` in
/// `installation`, whose watch row holds the same content, confirmed
/// within the shorter of the row's bound and the input's. An unwatched
/// input (a zero bound) or a failed read never stands, with one exception:
/// a forge ref is answered from its forge's tag catalog, whose own input
/// carries the bound, so it stands on the same content alone.
pub(crate) fn not_standing(
    inputs: &[Input],
    listed: &[Listed],
    installation: u64,
    now: i64,
) -> Vec<String> {
    let forge = Source::ForgeTags.as_str();
    inputs
        .iter()
        .filter(|input| {
            let scope = scope_column(installation, input.scope.as_deref());
            !(input.content.is_some()
                && listed.iter().any(|row| {
                    row.kind == input.kind
                        && row.scope == scope
                        && row.key == input.key
                        && row.row.content == input.content
                        && (input.kind == Kind::Ref && input.source == forge
                            || row.row.fresh(now, input.max_age_ms.min(row.max_age_ms)))
                }))
        })
        .map(|input| {
            let scope = scope_column(installation, input.scope.as_deref());
            let row = listed
                .iter()
                .find(|row| row.kind == input.kind && row.scope == scope && row.key == input.key);
            let why = match row {
                None => "not listed".to_owned(),
                Some(row) if row.row.content != input.content => {
                    format!(
                        "content {:?} observed {:?} ms ago / row {:?} observed {:?} ms ago",
                        input.content,
                        input.observed_at.map(|at| now - at),
                        row.row.content,
                        row.row.observed_at.map(|at| now - at)
                    )
                }
                Some(row) => format!(
                    "confirmed {:?} ms ago, bounds input {} / settled {} / row {}",
                    row.row.observed_at.map(|at| now - at),
                    input.max_age_ms,
                    row.max_age_ms,
                    row.row.max_age_ms
                ),
            };
            format!("{} {} ({why})", input.kind.name(), input.key)
        })
        .collect()
}

/// What [`Engine::stored_advisories`] gives: the records, the listing they
/// came from, and when OSV answered each query.
type StoredAdvisories = (
    BTreeMap<AdvisoryQuery, Vec<Arc<patchula_datasource::Advisory>>>,
    patchula_datasource::AdvisoryListing,
    patchula_datasource::Observed,
);

impl Engine {
    /// The OSV listings of `plain` stored inside their window and the
    /// records they name already stored, for a replay. A query not stored,
    /// one a retry wants fresh (`fresh`), and one whose listing names a
    /// record not stored are misses, left out of the listing.
    pub(crate) async fn stored_advisories(
        &self,
        replay: &Replay,
        plain: &BTreeSet<AdvisoryQuery>,
        fresh: &BTreeSet<AdvisoryQuery>,
        osv: &patchula_datasource::OsvAccess<'_>,
    ) -> std::result::Result<StoredAdvisories, patchula_datasource::Error> {
        let (mut listing, observed, missing) = self.sources.stored_listings(plain, osv).await?;
        replay.miss(|misses| {
            misses
                .reads
                .advisories
                .extend(missing.into_iter().chain(fresh).cloned());
        });
        let (records, unread) = self.sources.stored_records(&listing, osv, |_| true).await?;
        if !unread.is_empty() {
            listing.retain(|query, ids| {
                let whole = !ids.iter().any(|(id, _)| unread.contains(id));
                if !whole {
                    replay.miss(|misses| {
                        misses.reads.advisories.insert(query.clone());
                    });
                }
                whole
            });
        }
        let records = records
            .into_iter()
            .filter(|(query, _)| listing.contains_key(query))
            .collect();
        Ok((records, listing, observed))
    }
}

#[cfg(feature = "testing")]
impl Engine {
    /// Requests this engine's GitHub client and HTTP client have sent so
    /// far, conditional ones included. Test builds only: the replay check
    /// asserts a replay sends none.
    pub async fn request_count(&self) -> u64 {
        self.github.stats().await.requests + self.http.stats().requests
    }
    /// The engine's cache. Test builds only: tests settle a run's inputs
    /// and drive the poller's reads through it.
    pub fn cache(&self) -> &Cache {
        &self.cache
    }
}
