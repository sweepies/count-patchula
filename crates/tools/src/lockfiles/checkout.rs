use super::contract::{BaseFile, Ecosystem, Failure, Work};
use super::{
    Runner, collect_off_thread, directory_of_cargo_config, hash, materialized, open_or_create,
    safe_path, within,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use patchula_github::blob_sha;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// The output a git run may write, such as an `ls-tree` of a whole
/// repository.
const GIT_OUTPUT_LIMIT: usize = 16 << 20;
/// The blobs one fetch names, 41 bytes each, so the arguments stay well
/// inside what a command line may hold.
const BLOBS_PER_FETCH: usize = 10_000;
/// The Git tree mode of a symlink.
const SYMLINK_MODE: &str = "120000";

/// Each Cargo configuration a Cargo job reads: its text, or why it cannot
/// be used.
pub(super) type CargoConfigs = BTreeMap<String, Result<String, String>>;

/// The repository tree and already checked-out configuration texts the
/// mise layout resolver reads during checkout.
struct CheckoutTree<'a> {
    paths: patchula_mise::resolve::Paths,
    texts: BTreeMap<&'a str, String>,
}

impl patchula_mise::resolve::Tree for CheckoutTree<'_> {
    fn paths(&self) -> &patchula_mise::resolve::Paths {
        &self.paths
    }
    fn text(&self, path: &str) -> Option<&str> {
        self.texts.get(path).map(String::as_str)
    }
}

/// A work's base tree as the checkout left it.
pub(super) struct Checkout {
    /// The files checked out, as the base commit holds them.
    pub baseline: BTreeMap<String, BaseFile>,
    /// The Cargo configurations read for their registries.
    pub cargo_configs: CargoConfigs,
    /// The workflows and action files only the Actions tool reads that
    /// were left out for not being regular files.
    pub unread: BTreeSet<String>,
    /// Every other file the run may need that was left out for not being
    /// a regular file, with its Git tree mode.
    pub linked: BTreeMap<String, String>,
}

/// `path`, of Git tree mode `mode`, as something the Count does not follow.
pub(super) fn unfollowed(path: &str, mode: &str) -> String {
    let what = match mode {
        SYMLINK_MODE => "a symbolic link",
        "160000" => "a submodule",
        _ => "not a regular file",
    };
    format!("{path} is {what}, which the Count does not follow")
}

/// The values `git config --list -z` printed for each key. Git prints the
/// section and variable names in lower case and keeps a subsection's case;
/// the keys the checkout sets have lower-case subsections, so the key
/// lowered is what git printed. A key set more than once keeps every value.
fn local_config(listed: &[u8]) -> BTreeMap<String, Vec<String>> {
    let mut config = BTreeMap::<String, Vec<String>>::new();
    for entry in listed.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let entry = String::from_utf8_lossy(entry);
        let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
        config
            .entry(key.to_ascii_lowercase())
            .or_default()
            .push(value.to_owned());
    }
    config
}

impl Runner {
    pub(super) async fn git(
        &self,
        driver: &Path,
        git_dir: &Path,
        args: Vec<String>,
    ) -> Result<Vec<u8>, Failure> {
        let mut spec = self.git_command(driver);
        spec.args.extend([
            "-c".into(),
            "core.hooksPath=/dev/null".into(),
            "-c".into(),
            "credential.helper=".into(),
            "-c".into(),
            "core.autocrlf=false".into(),
            // Every object lookup searches all the packs the clone ever
            // fetched, so a fetch that leaves many merges them. By default
            // it would do so in the background, which the executor kills once
            // the fetch exits, and recent versions of Git choose a strategy
            // that leaves a partial clone's packs alone. Git before 2.47
            // reads only `gc.autoDetach`.
            "-c".into(),
            "maintenance.strategy=gc".into(),
            "-c".into(),
            "maintenance.autoDetach=false".into(),
            "-c".into(),
            "gc.autoDetach=false".into(),
            format!("--git-dir={}", git_dir.display()),
        ]);
        spec.args.extend(args);
        spec.env.insert(
            "GIT_INDEX_FILE".into(),
            driver.join("index").into_os_string(),
        );
        spec.env.insert("GIT_CONFIG_COUNT".into(), "1".into());
        spec.env.insert(
            "GIT_CONFIG_KEY_0".into(),
            "http.https://github.com/.extraheader".into(),
        );
        let token = self.github_token().await?;
        let encoded = STANDARD.encode(format!("x-access-token:{token}"));
        let header = format!("Authorization: Basic {encoded}");
        spec.env
            .insert("GIT_CONFIG_VALUE_0".into(), header.clone().into());
        spec.secrets = vec![header, encoded, token];
        spec.complete_output = true;
        spec.output_limit = GIT_OUTPUT_LIMIT;
        self.executor
            .run(spec)
            .await
            .map_err(|failure| Failure::Tool {
                context: "git".into(),
                failure,
            })
    }
    /// The repository's persistent partial clone, held against the other
    /// checkouts that share it until the returned lock is dropped.
    pub(super) async fn locked_clone(
        &self,
        work: &Work<'_>,
    ) -> Result<(std::path::PathBuf, std::fs::File), Failure> {
        let clones = self.cache.join("clones");
        std::fs::create_dir_all(&clones).map_err(|e| e.to_string())?;
        let name = hash(work.repository.as_bytes());
        let lock =
            open_or_create(clones.join(format!("{name}.lock"))).map_err(|e| e.to_string())?;
        // Commands in other checkouts share the clone; wait for theirs to finish.
        let lock = tokio::task::spawn_blocking(move || lock.lock().map(|()| lock))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("cannot lock the repository clone: {e}"))?;
        Ok((clones.join(name), lock))
    }
    /// Check `work`'s base tree out into `root`. Every file the run may
    /// need that is not a regular file — a symlink or a submodule — stays
    /// out of the tree, so no tool follows a link anywhere; which jobs it
    /// holds is the run's to decide from [`Checkout::linked`].
    pub(super) async fn checkout(
        &self,
        work: &Work<'_>,
        config: &patchula_config::Config,
        root: &Path,
        driver: &Path,
    ) -> Result<Checkout, Failure> {
        let (clone, _lock) = self.locked_clone(work).await?;
        let created = !clone.join("HEAD").is_file();
        if created {
            self.git(
                driver,
                &clone,
                vec![
                    "init".into(),
                    "--bare".into(),
                    clone.to_string_lossy().into_owned(),
                ],
            )
            .await?;
        }
        let repo = work.repository;
        let (owner, name) = repo.split_once('/').ok_or("invalid repository")?;
        if [owner, name].iter().any(|s| {
            s.is_empty()
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        }) {
            return Err("invalid repository".into());
        }
        let url = format!("https://github.com/{repo}.git");
        // A warm clone keeps what an earlier run configured: read the
        // clone's own configuration once and set only what differs, rather
        // than one git run per key on every regeneration.
        let configured = if created {
            BTreeMap::new()
        } else {
            local_config(
                &self
                    .git(
                        driver,
                        &clone,
                        vec![
                            "config".into(),
                            "--local".into(),
                            "--list".into(),
                            "-z".into(),
                        ],
                    )
                    .await?,
            )
        };
        for (key, value) in [
            ("core.repositoryformatversion", "1"),
            ("remote.origin.url", url.as_str()),
            ("remote.origin.promisor", "true"),
            ("remote.origin.partialclonefilter", "blob:none"),
            ("extensions.partialClone", "origin"),
        ] {
            if configured
                .get(&key.to_ascii_lowercase())
                .is_some_and(|values| values.len() == 1 && values[0] == value)
            {
                continue;
            }
            self.git(
                driver,
                &clone,
                vec!["config".into(), key.into(), value.into()],
            )
            .await?;
        }
        let base = work.base_commit;
        if base.len() != 40 || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid checkout base OID".into());
        }
        // Inspect the ref without dereferencing an object: cat-file can trigger
        // an implicit promisor fetch of an unknown commit and its history.
        let cached = self
            .git(
                driver,
                &clone,
                vec![
                    "rev-parse".into(),
                    "--verify".into(),
                    "refs/patchula/base".into(),
                ],
            )
            .await;
        if !cached
            .as_ref()
            .is_ok_and(|bytes| std::str::from_utf8(bytes).is_ok_and(|oid| oid.trim() == base))
        {
            self.git(
                driver,
                &clone,
                vec![
                    "fetch".into(),
                    "--filter=blob:none".into(),
                    "--depth=1".into(),
                    "--no-tags".into(),
                    "origin".into(),
                    format!("+{base}:refs/patchula/base"),
                ],
            )
            .await?;
        }
        let tree = self
            .git(
                driver,
                &clone,
                vec![
                    "ls-tree".into(),
                    "-rz".into(),
                    "--full-tree".into(),
                    base.to_owned(),
                ],
            )
            .await?;
        let mut entries = BTreeMap::new();
        // Every path the tree lists, with its mode, type and OID, so a Cargo
        // configuration's symlink can be followed through the tree.
        let mut listed = BTreeMap::new();
        let mut cargo_paths = Vec::new();
        // Cargo configurations a Cargo job reads that cannot be used, and why.
        let mut unusable = BTreeMap::new();
        let mut unread = BTreeSet::new();
        let mut linked = BTreeMap::new();
        // The Actions tool reads every workflow the lock may list and every
        // in-repository action definition; nothing checks them out unless
        // the work holds an Actions job.
        let actions = work.jobs.iter().any(|j| j.ecosystem == Ecosystem::Actions);
        // A mise job reads TOML files no file role names: tool lists beside
        // its lock, and task files a configuration includes from anywhere.
        // A maintenance run edits none of them, so the checkout takes them
        // all whenever the work holds a mise job.
        let scanner = patchula_manager::Scanner::new(config)?;
        let mise = work.jobs.iter().any(|j| j.ecosystem == Ecosystem::Mise);
        for entry in tree.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let entry = std::str::from_utf8(entry).map_err(|_| "non UTF-8 repository path")?;
            let (metadata, path) = entry.split_once('\t').ok_or("invalid Git tree entry")?;
            let mut parts = metadata.split(' ');
            let mode = parts.next().ok_or("missing tree mode")?;
            let kind = parts.next().ok_or("missing tree type")?;
            let oid = parts.next().ok_or("missing tree OID")?;
            listed.insert(path, (mode, kind, oid));
            // A linked `.cargo` folder hides the configuration Cargo would
            // read there, as extraction finds it unreadable too.
            if mode == SYMLINK_MODE
                && let Some(config) = patchula_manager::linked_settings(path)
                && config != path
                && self.reads_cargo_config(work, &config)
            {
                unusable.insert(config, format!("{path} is a symlink; the Count could not read the Cargo configuration in it"));
                continue;
            }
            let cargo = self.reads_cargo_config(work, path);
            let actions = actions
                && (patchula_manager::roles::github_workflow(path)
                    || patchula_manager::roles::action_file(path));
            // A Flux bundle job reads and rewrites the one bundle it names.
            let bundle = work
                .jobs
                .iter()
                .any(|j| j.ecosystem == Ecosystem::FluxBundle && j.package() == Some(path));
            let mise_file =
                mise && (super::mise::listed(&scanner, path) || super::mise::idiomatic_file(path));
            let ignores = work.creates && path.rsplit('/').next() == Some(".gitignore");
            let needed = materialized(path)
                || work.edits.contains_key(path)
                || bundle
                || mise_file
                || ignores;
            if !needed && !cargo && !actions {
                continue;
            }
            if !safe_path(path) {
                return Err("unsafe checkout path".into());
            }
            let regular = matches!(mode, "100644" | "100755") && kind == "blob";
            if cargo {
                cargo_paths.push(path.to_owned());
                continue;
            }
            if !regular {
                // A link or submodule only the Actions tool would read stays
                // out of the tree: the tool fails on the missing file as it
                // fails on any, and that holds the Actions job alone.
                if actions && !needed {
                    unread.insert(path.to_owned());
                    continue;
                }
                // The plan's own edit would replace the link with a file.
                if work.edits.contains_key(path) || work.extracted.iter().any(|(p, _)| *p == path) {
                    return Err(Failure::Refused(format!(
                        "{}, so the update to it is not written",
                        unfollowed(path, mode)
                    )));
                }
                linked.insert(path.to_owned(), mode.to_owned());
                continue;
            }
            entries.insert(path.to_owned(), (oid.to_owned(), mode.to_owned()));
        }
        self.checkout_paths(
            driver,
            &clone,
            base,
            root,
            entries
                .iter()
                .map(|(path, (oid, _))| (path.as_str(), oid.as_str())),
        )
        .await?;
        // A mise run reads the task files its configurations include from
        // anywhere, which only their `task_config.includes` name, and the
        // files they name in `include`: those the first checkout left out
        // follow it.
        if mise {
            let mut texts = BTreeMap::new();
            for path in entries
                .keys()
                .filter(|path| path.ends_with(".toml") && patchula_mise::paths::tools_file(path))
            {
                if let Ok(text) = std::fs::read_to_string(root.join(path)) {
                    texts.insert(path.as_str(), text);
                }
            }
            let tree = CheckoutTree {
                paths: patchula_mise::resolve::Paths::new(
                    listed
                        .iter()
                        .map(|(path, (mode, _, _))| (*path, *mode == SYMLINK_MODE)),
                ),
                texts,
            };
            let wanted = patchula_mise::resolve::wanted(&tree);
            let mut included = BTreeMap::new();
            for path in wanted.fragments.iter().chain(&wanted.task_files) {
                if !listed.contains_key(path.as_str())
                    || entries.contains_key(path)
                    || !safe_path(path)
                {
                    continue;
                }
                let (mode, kind, oid) = listed[path.as_str()];
                if matches!(mode, "100644" | "100755") && kind == "blob" {
                    included.insert(path.clone(), (oid.to_owned(), mode.to_owned()));
                } else {
                    linked.insert(path.clone(), mode.to_owned());
                }
            }
            self.checkout_paths(
                driver,
                &clone,
                base,
                root,
                included
                    .iter()
                    .map(|(path, (oid, _))| (path.as_str(), oid.as_str())),
            )
            .await?;
            entries.extend(included);
        }
        let files = collect_off_thread(root).await?;
        let mut baseline = BTreeMap::new();
        for (path, content) in files {
            let (sha, mode) = entries.get(&path).ok_or("unexpected checkout file")?;
            if blob_sha(content.as_bytes()) != *sha {
                return Err(format!("checkout blob SHA mismatch: {path}").into());
            }
            baseline.insert(
                path,
                BaseFile {
                    sha: sha.clone(),
                    mode: mode.clone(),
                    content: content.into(),
                },
            );
        }
        // Manifest edits were extracted through the API; the clone must agree.
        for &(path, sha) in &work.extracted {
            if baseline.get(path).map(|b| b.sha.as_str()) != Some(sha) {
                return Err(format!("checkout disagrees with extracted manifest {path}").into());
            }
        }
        let mut files = BTreeMap::new();
        for path in cargo_paths {
            match self
                .cargo_config_file(driver, &clone, &listed, &path)
                .await?
            {
                Ok(file) => {
                    files.insert(path, file);
                }
                Err(reason) => {
                    unusable.insert(path, reason);
                }
            }
        }
        let mut cargo_configs = self.cargo_configs(&clone, base, driver, files).await?;
        cargo_configs.extend(
            unusable
                .into_iter()
                .map(|(path, reason)| (path, Err(reason))),
        );
        Ok(Checkout {
            baseline,
            cargo_configs,
            unread,
            linked,
        })
    }

    /// Fetch the blobs in `oids` that the partial clone does not hold yet.
    /// `git checkout` of named paths fetches each missing blob on its own,
    /// a connection a file, so the checkouts ask for theirs together first.
    async fn fetch_blobs(
        &self,
        driver: &Path,
        clone: &Path,
        oids: &BTreeSet<&str>,
    ) -> Result<(), Failure> {
        for blobs in oids
            .iter()
            .copied()
            .collect::<Vec<_>>()
            .chunks(BLOBS_PER_FETCH)
        {
            // `--missing=print` lists what the clone lacks, each after a `?`,
            // and fetches none of it. Only these blobs are asked for: Git
            // rereads the pack directory for each one it lacks, and a partial
            // clone lacks most of the tree.
            let mut args: Vec<String> = [
                "rev-list",
                "--objects",
                "--no-object-names",
                "--no-walk",
                "--missing=print",
            ]
            .map(String::from)
            .into();
            args.extend(blobs.iter().map(|oid| (*oid).to_owned()));
            let missing: Vec<String> = match self.git(driver, clone, args).await {
                Ok(listed) => std::str::from_utf8(&listed)
                    .map_err(|_| "invalid Git object list")?
                    .lines()
                    .filter_map(|line| line.strip_prefix('?'))
                    .map(String::from)
                    .collect(),
                // Git before 2.45 fails on a missing object it is given by
                // name: fetch them all.
                Err(_) => blobs.iter().map(|oid| (*oid).to_owned()).collect(),
            };
            if missing.is_empty() {
                continue;
            }
            let mut args: Vec<String> = [
                // The fetch Git itself makes for a missing object: told of
                // the commits the clone has, the server would take their
                // blobs for present too and send none.
                "-c",
                "fetch.negotiationAlgorithm=noop",
                "fetch",
                "--filter=blob:none",
                "--no-tags",
                "--no-write-fetch-head",
                "--recurse-submodules=no",
                "origin",
            ]
            .map(String::from)
            .into();
            args.extend(missing);
            self.git(driver, clone, args).await?;
        }
        Ok(())
    }

    /// Check `files`, each a path and its blob OID, out of `clone` at `base`
    /// into `tree` in one `git` call, once the blobs the partial clone lacks
    /// are fetched together.
    pub(super) async fn checkout_paths<'a>(
        &self,
        driver: &Path,
        clone: &Path,
        base: &str,
        tree: &Path,
        files: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Result<(), Failure> {
        // The paths go to git in a file, each ended by a NUL, so none is
        // ever read as an option or unquoted, and no count of them can
        // outgrow the command line.
        let mut list = Vec::new();
        let mut oids = BTreeSet::new();
        for (path, oid) in files {
            list.extend_from_slice(path.as_bytes());
            list.push(0);
            oids.insert(oid);
        }
        if list.is_empty() {
            return Ok(());
        }
        self.fetch_blobs(driver, clone, &oids).await?;
        let pathspecs = tempfile::Builder::new()
            .prefix("pathspecs")
            .tempfile_in(driver)
            .map_err(|e| format!("cannot write the checkout paths: {e}"))?;
        std::fs::write(pathspecs.path(), &list)
            .map_err(|e| format!("cannot write the checkout paths: {e}"))?;
        // Paths are repository paths, never patterns: a file named
        // `prod[1].toml` is that file.
        let args = vec![
            "--literal-pathspecs".into(),
            format!("--work-tree={}", tree.display()),
            "checkout".into(),
            format!("--pathspec-from-file={}", pathspecs.path().display()),
            "--pathspec-file-nul".into(),
            base.to_owned(),
        ];
        self.git(driver, clone, args).await?;
        Ok(())
    }

    /// Whether `path` is a Cargo configuration at or above a project the
    /// work relocks, read for its registries when a tools entry may cover
    /// them.
    fn reads_cargo_config(&self, work: &Work<'_>, path: &str) -> bool {
        !self.registries.is_empty()
            && patchula_manager::roles::cargo_config(path)
            && work.jobs.iter().any(|job| {
                let owner = directory_of_cargo_config(path);
                job.ecosystem == Ecosystem::Cargo && within(&job.directory, owner)
            })
    }

    /// The file the Cargo configuration at `config` is read from, with its
    /// blob OID: itself when it is a file, else the file its symlink ends
    /// at, followed through the tree `listed` at most
    /// [`LINK_HOPS`](patchula_manager::roles::LINK_HOPS) times, as
    /// extraction follows it. `Err` says why it cannot be used: a link
    /// that leaves the repository or ends at anything but a file.
    async fn cargo_config_file(
        &self,
        driver: &Path,
        clone: &Path,
        listed: &BTreeMap<&str, (&str, &str, &str)>,
        config: &str,
    ) -> Result<Result<(String, String), String>, Failure> {
        let unusable =
            || format!("{config} is a symlink that does not lead to a file in the repository");
        let mut path = config.to_owned();
        // Each link followed is one hop; the file it ends at is examined
        // after the last one, as extraction reads it.
        for _ in 0..=patchula_manager::roles::LINK_HOPS {
            let Some(&(mode, kind, oid)) = listed.get(path.as_str()) else {
                return Ok(Err(unusable()));
            };
            if kind != "blob" {
                return Ok(Err(unusable()));
            }
            if mode != SYMLINK_MODE {
                return Ok(if matches!(mode, "100644" | "100755") {
                    Ok((path, oid.to_owned()))
                } else {
                    Err(unusable())
                });
            }
            let target = self
                .git(
                    driver,
                    clone,
                    vec!["cat-file".into(), "blob".into(), oid.to_owned()],
                )
                .await?;
            let Some(next) = std::str::from_utf8(&target)
                .ok()
                .and_then(|target| patchula_manager::roles::link_target(&path, target))
            else {
                return Ok(Err(unusable()));
            };
            path = next;
        }
        Ok(Err(unusable()))
    }

    /// The text of each Cargo configuration in `files`, read from the file
    /// and blob it names, checked out apart from the tree tools run in, so
    /// no tool reads them and no other file depends on them. One that is
    /// not UTF-8 or does not match its blob is `Err` with the reason, and
    /// fails the Cargo jobs it applies to.
    async fn cargo_configs(
        &self,
        clone: &Path,
        base: &str,
        driver: &Path,
        files: BTreeMap<String, (String, String)>,
    ) -> Result<CargoConfigs, Failure> {
        let mut out = BTreeMap::new();
        if files.is_empty() {
            return Ok(out);
        }
        let work = driver.join("cargo-config");
        std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
        let sources: BTreeMap<&str, &str> = files
            .values()
            .map(|(file, oid)| (file.as_str(), oid.as_str()))
            .collect();
        self.checkout_paths(driver, clone, base, &work, sources.into_iter())
            .await?;
        for (config, (file, oid)) in files {
            let text = std::fs::read(work.join(&file))
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .filter(|text| blob_sha(text.as_bytes()) == oid)
                .ok_or_else(|| format!("{config}: the Count could not read it as text"));
            out.insert(config, text);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_config_keeps_every_value_of_each_lowered_key() {
        let listed = b"core.repositoryformatversion\n1\0remote.origin.url\nhttps://github.com/demo/app.git\0extensions.partialclone\norigin\0remote.origin.fetch\na\0remote.origin.fetch\nb\0core.bare\0";
        let config = local_config(listed);
        assert_eq!(config["core.repositoryformatversion"], ["1"]);
        assert_eq!(
            config["remote.origin.url"],
            ["https://github.com/demo/app.git"]
        );
        assert_eq!(config["extensions.partialclone"], ["origin"]);
        assert_eq!(config["remote.origin.fetch"], ["a", "b"]);
        assert_eq!(config["core.bare"], [""]);
    }
}
