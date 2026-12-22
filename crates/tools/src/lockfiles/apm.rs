//! `apm.lock.yaml` and the files APM deploys, through `apm install`.
//!
//! APM commits what it deploys: agent files under the project's harness
//! folders, merged MCP and hook configurations, and blocks in `.gitignore`
//! and `.gitattributes`. A lock refreshed alone fails `apm install --frozen`
//! and `apm audit --ci`, so the Count runs the install and commits what it
//! changed. It runs in a tree of its own, which holds what APM reads and
//! writes and nothing other tools of the run should see: the project's own
//! files, its dot-directories, the `.gitignore` files above it, any compiled
//! `AGENTS.md`, `CLAUDE.md` or `GEMINI.md` below it, and its local packages.
//! Lifecycle scripts stay off, and APM runs nothing a package ships.
use super::*;
use serde_yaml_ng::Value;

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[],
    tools: &["apm"],
    install: Install::Plain,
    proof: Proof::None,
    run: Run::Direct,
    output: Output::Default,
};

/// Directories APM fills for itself, never the repository's.
const SCRATCH: &[&str] = &["apm_modules", ".apm-local"];

/// The root files APM compiles from instructions: `apm install` leaves them
/// as they were, so a run that changes what they are built from holds.
const COMPILED: &[&str] = &["AGENTS.md", "CLAUDE.md", "GEMINI.md"];

/// A path of the base commit: its mode and blob.
struct Entry {
    mode: String,
    oid: String,
}

impl Entry {
    fn regular(&self) -> bool {
        matches!(self.mode.as_str(), "100644" | "100755")
    }
}

/// Whether `path` is the project's to deploy into: a file in `directory`
/// itself, or one under a dot-directory of it.
fn deployable(directory: &str, path: &str) -> bool {
    let rest = if directory.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(directory)
            .and_then(|rest| rest.strip_prefix('/'))
    };
    rest.is_some_and(|rest| match rest.split_once('/') {
        None => true,
        Some((first, _)) => first.starts_with('.') && first != ".git",
    })
}

/// Whether the tree for `directory` holds `path`: what the project may
/// deploy into, a `.gitignore` that decides what it ignores, a compiled
/// file below it, or a file of one of its local `packages`.
fn held(directory: &str, packages: &BTreeSet<String>, path: &str) -> bool {
    deployable(directory, path)
        || (roles::leaf(path) == ".gitignore" && within(directory, super::directory(path)))
        || (COMPILED.contains(&roles::leaf(path)) && within(path, directory))
        || packages.iter().any(|package| within(path, package))
}

/// Whether a manager other than APM reads or writes `path`: such a file is
/// never APM's to change.
fn foreign(path: &str) -> Option<Manager> {
    Manager::ALL.iter().copied().find(|manager| {
        *manager != Manager::Apm && {
            let roles = roles::eco_roles(*manager, path);
            roles.writable || roles.read || roles.settings || roles.registry || roles.steers
        }
    })
}

/// Whether a source APM reads names a path on the machine rather than a
/// remote: it starts like a path or a home directory, or uses `file:`.
fn local_source(source: &str) -> bool {
    source.starts_with(['.', '/', '~', '\\']) || source.starts_with("file:")
}

/// Every path on the machine a manifest has APM read: local packages under
/// `dependencies.apm` and `devDependencies.apm`, written as a path or as an
/// object's `path` (a registry or marketplace entry's `path` is a subpath
/// of what it fetches), `git` sources that are paths, `replace` targets,
/// and `marketplaces` sources that are paths. Each is trimmed, as APM
/// trims it before deciding what it names.
fn local_paths(text: &str) -> Result<Vec<String>, String> {
    let document: Value = serde_yaml_ng::from_str(text).map_err(|e| e.to_string())?;
    let string = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
    };
    fn list(value: Option<&Value>) -> impl Iterator<Item = &Value> {
        value.and_then(Value::as_sequence).into_iter().flatten()
    }
    let mut paths = Vec::new();
    for section in ["dependencies", "devDependencies"] {
        for entry in list(document.get(section).and_then(|s| s.get("apm"))) {
            match entry {
                Value::String(entry) if local_source(entry.trim()) => {
                    paths.push(entry.trim().to_owned());
                }
                Value::Mapping(_) => {
                    if let Some(git) = string(entry, "git") {
                        if local_source(&git) {
                            paths.push(git);
                        }
                    } else if ["id", "registry", "marketplace"]
                        .iter()
                        .all(|key| entry.get(key).is_none())
                    {
                        paths.extend(string(entry, "path"));
                    }
                }
                _ => {}
            }
        }
    }
    for entry in list(document.get("replace")) {
        // A `with` that names a `git` source reads `path` from that remote.
        paths.extend(
            entry
                .get("with")
                .filter(|with| with.get("git").is_none())
                .and_then(|with| string(with, "path")),
        );
    }
    for entry in list(document.get("marketplaces")) {
        paths.extend(string(entry, "source").filter(|source| local_source(source)));
    }
    Ok(paths)
}

/// The local package paths a lock records, which APM reads to clean up
/// after a package the manifest no longer names.
fn locked_paths(text: &str) -> Result<Vec<String>, String> {
    let document: Value = serde_yaml_ng::from_str(text).map_err(|e| e.to_string())?;
    Ok(document
        .get("dependencies")
        .and_then(Value::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("local_path").and_then(Value::as_str))
        .map(str::to_owned)
        .collect())
}

/// The repository path `path` names from `directory`, cleaned lexically as
/// APM resolves it. `None` when it is absolute, starts at a home directory,
/// uses a Windows separator or climbs above the repository root.
fn resolve(directory: &str, path: &str) -> Option<String> {
    if path.starts_with(['/', '~']) || path.contains('\\') || path.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = directory.split('/').filter(|p| !p.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// Whether an APM-compiled file holds `text`: one APM generated, or one
/// with a section APM manages.
fn compiled(text: &str) -> bool {
    text.lines()
        .take(5)
        .any(|line| line.trim().starts_with("<!-- Generated by APM CLI"))
        || text.contains("<!-- apm:start -->")
}

/// The first directory of `path`, or `path` itself, that the base commit
/// holds as a link or submodule: anything there is not the repository's
/// to read or write as files.
fn linked<'a>(listing: &BTreeMap<String, Entry>, path: &'a str) -> Option<&'a str> {
    path.match_indices('/')
        .map(|(end, _)| &path[..end])
        .chain([path])
        .find(|prefix| listing.get(*prefix).is_some_and(|entry| !entry.regular()))
}

impl Runner {
    /// Run `apm install` for the project in `context.directory` in a tree of
    /// its own, and answer the files it changed that the repository keeps.
    pub(super) async fn apm_lock(
        &self,
        context: context::Context<'_>,
        work: &Work<'_>,
    ) -> Result<BTreeMap<String, GeneratedFile>, Failure> {
        let directory = context.directory;
        let tree = tempfile::Builder::new()
            .prefix("apm-")
            .tempdir_in(context.driver)
            .map_err(|e| e.to_string())?;
        let root = tree.path();
        let (clone, _lock) = self.locked_clone(work).await?;
        let base = work.base_commit;
        let listing = self.listing(context.driver, &clone, base).await?;
        // The project's own files first, then each local package a manifest
        // names, until none is new.
        let mut packages = BTreeSet::new();
        let mut checked_out = BTreeSet::new();
        let mut manifests = vec![directory.to_owned()];
        while let Some(package) = manifests.pop() {
            let wanted: Vec<String> = listing
                .iter()
                .filter(|(path, entry)| {
                    entry.regular()
                        && !checked_out.contains(*path)
                        && held(directory, &packages, path)
                })
                .map(|(path, _)| path.clone())
                .collect();
            self.checkout_paths(
                context.driver,
                &clone,
                base,
                root,
                wanted
                    .iter()
                    .map(|path| (path.as_str(), listing[path].oid.as_str())),
            )
            .await?;
            checked_out.extend(wanted);
            // The manifest edits are in the run's shared tree.
            if package == directory {
                for leaf in [roles::APM_YML, roles::APM_LOCK] {
                    let path = join(directory, leaf);
                    if let Ok(text) = std::fs::read_to_string(context.root.join(&path)) {
                        std::fs::write(root.join(&path), text).map_err(|e| e.to_string())?;
                    }
                }
            }
            let mut paths = Vec::new();
            for (leaf, read) in [
                (
                    roles::APM_YML,
                    local_paths as fn(&str) -> Result<Vec<String>, String>,
                ),
                (roles::APM_LOCK, locked_paths),
            ] {
                let file = join(&package, leaf);
                // A package's own lock is not read: the project's lock
                // records every package APM installs.
                if leaf == roles::APM_LOCK && package != directory {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(root.join(&file)) else {
                    continue;
                };
                let found = read(&text)
                    .map_err(|e| Failure::Refused(format!("{file} cannot be read: {e}")))?;
                paths.extend(found.into_iter().map(|path| (file.clone(), path)));
            }
            for (manifest, path) in paths {
                let resolved = resolve(&package, &path)
                    // Through no link or submodule, the package itself
                    // included.
                    .filter(|resolved| linked(&listing, resolved).is_none())
                    .ok_or_else(|| {
                        Failure::Refused(format!(
                            "{manifest} installs the local package {path}, which is not inside \
                             the repository, so APM's files in {} are not regenerated",
                            context::describe_dir(directory)
                        ))
                    })?;
                if packages.insert(resolved.clone()) {
                    manifests.push(resolved);
                }
            }
        }
        let mut args = vec!["install".to_string()];
        // The sandbox is a CI, where a plain install replays the lock.
        args.push(
            if context.maintenance {
                "--update"
            } else {
                "--no-frozen"
            }
            .into(),
        );
        self.tool(
            context.driver,
            Invocation {
                descriptor: &DESCRIPTOR,
                tools: vec![("apm".into(), context.version("apm")?)],
                bin: caches::Bin::Apm,
                cwd: Some(root.join(directory)),
                env: vec![
                    // APM clones each package from its own local bare cache.
                    ("GIT_ALLOW_PROTOCOL".into(), "https:file".into()),
                    ("APM_NO_SCRIPTS".into(), "1".into()),
                ],
                held: credentials::Held::default(),
                refused: None,
                public: context.public,
                args,
            },
        )
        .await?;
        let files = self
            .apm_changes(context, &clone, &listing, &checked_out, root)
            .await?;
        let lock = join(directory, roles::APM_LOCK);
        if !context.maintenance && !files.contains_key(&lock) {
            return Err(context::unchanged(
                roles::APM_LOCK,
                directory,
                context::Trigger::ManifestEdit,
            ));
        }
        // apm install leaves compiled files as they were; a run that
        // changes more than the lock where APM compiles them would leave
        // them stale, which `apm audit --ci` fails.
        if files.keys().any(|path| *path != lock)
            && let Some(path) = checked_out.iter().find(|path| {
                COMPILED.contains(&roles::leaf(path))
                    && std::fs::read_to_string(root.join(path)).is_ok_and(|text| compiled(&text))
            })
        {
            return Err(Failure::Refused(format!(
                "APM compiled {path}, which the Count does not recompile, so APM's files in {} \
                 are not regenerated",
                context::describe_dir(directory)
            )));
        }
        Ok(files)
    }

    /// The base commit's tree: each path's mode and blob.
    async fn listing(
        &self,
        driver: &Path,
        clone: &Path,
        base: &str,
    ) -> Result<BTreeMap<String, Entry>, Failure> {
        let tree = self
            .git(
                driver,
                clone,
                vec![
                    "ls-tree".into(),
                    "-rz".into(),
                    "--full-tree".into(),
                    base.to_owned(),
                ],
            )
            .await?;
        let mut listing = BTreeMap::new();
        for entry in tree.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let entry = std::str::from_utf8(entry).map_err(|_| "non UTF-8 repository path")?;
            let (metadata, path) = entry.split_once('\t').ok_or("invalid Git tree entry")?;
            let mut parts = metadata.split(' ');
            let (Some(mode), Some(_), Some(oid)) = (parts.next(), parts.next(), parts.next())
            else {
                return Err("invalid Git tree entry".into());
            };
            listing.insert(
                path.to_owned(),
                Entry {
                    mode: mode.to_owned(),
                    oid: oid.to_owned(),
                },
            );
        }
        Ok(listing)
    }

    /// What APM changed in `root` that the repository keeps: every file
    /// that differs from base, every checked-out file it removed, and every
    /// new file Git would not ignore. Each must be text, the project's to
    /// deploy into, and no other manager's.
    async fn apm_changes(
        &self,
        context: context::Context<'_>,
        clone: &Path,
        listing: &BTreeMap<String, Entry>,
        checked_out: &BTreeSet<String>,
        root: &Path,
    ) -> Result<BTreeMap<String, GeneratedFile>, Failure> {
        let directory = context.directory;
        // APM's own directories beside the manifest, never the repository's.
        let scratch: Vec<String> = SCRATCH.iter().map(|name| join(directory, name)).collect();
        let mut after = BTreeMap::new();
        let mut walk = vec![root.to_owned()];
        while let Some(dir) = walk.pop() {
            for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let kind = entry.file_type().map_err(|e| e.to_string())?;
                let path = entry
                    .path()
                    .strip_prefix(root)
                    .map_err(|e| e.to_string())?
                    .to_str()
                    .ok_or("non UTF-8 path")?
                    .to_owned();
                if kind.is_dir() {
                    if !scratch.contains(&path) {
                        walk.push(entry.path());
                    }
                    continue;
                }
                if !kind.is_file() {
                    return Err(format!("APM wrote {path}, which is not a regular file").into());
                }
                after.insert(
                    path,
                    std::fs::read(entry.path()).map_err(|e| e.to_string())?,
                );
            }
        }
        // New files Git would add: those no ignore rule of the repository
        // matches, read from the `.gitignore` files the tree holds.
        let created: Vec<&String> = after.keys().filter(|p| !listing.contains_key(*p)).collect();
        let kept: BTreeSet<String> = if created.is_empty() {
            BTreeSet::new()
        } else {
            let mut args = vec![
                "-c".into(),
                "core.excludesFile=/dev/null".into(),
                format!("--work-tree={}", root.display()),
                "--literal-pathspecs".into(),
                "ls-files".into(),
                "-z".into(),
                "--others".into(),
                "--exclude-standard".into(),
                "--".into(),
            ];
            args.extend(created.iter().map(|path| (*path).clone()));
            let output = self.git(context.driver, clone, args).await?;
            output
                .split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect()
        };
        let mut files = BTreeMap::new();
        let removed = checked_out.iter().filter(|path| {
            !after.contains_key(*path) && !scratch.iter().any(|dir| under(path, dir))
        });
        let changed = after
            .iter()
            .filter(|(path, bytes)| match listing.get(*path) {
                Some(entry) => patchula_github::blob_sha(bytes) != entry.oid,
                None => kept.contains(*path),
            });
        for (path, bytes) in changed
            .map(|(path, bytes)| (path, Some(bytes)))
            .chain(removed.map(|path| (path, None)))
        {
            if !safe_path(path) {
                return Err("unsafe repository path".into());
            }
            if let Some(link) = linked(listing, path) {
                return Err(format!(
                    "APM wrote {path}, but the repository holds {link} as a link or submodule"
                )
                .into());
            }
            if bytes.is_some_and(|bytes| bytes.len() as u64 > GENERATED_LIMIT) {
                return Err(format!("APM wrote {path}, which exceeds 16 MiB").into());
            }
            if !deployable(directory, path) {
                return Err(format!(
                    "APM wrote {path}, which is outside {}",
                    context::describe_dir(directory)
                )
                .into());
            }
            if let Some(manager) = foreign(path)
                && ![roles::APM_YML, roles::APM_LOCK].contains(&roles::leaf(path))
            {
                return Err(Failure::Refused(format!(
                    "APM wrote {path}, which is {manager}'s, so APM's files in {} are not \
                     regenerated",
                    context::describe_dir(directory)
                )));
            }
            let text = |bytes: Vec<u8>| {
                String::from_utf8(bytes).map_err(|_| {
                    Failure::Refused(format!(
                        "APM wrote {path}, which is not text, and the Count commits text only, \
                         so APM's files in {} are not regenerated",
                        context::describe_dir(directory)
                    ))
                })
            };
            let base = match listing.get(path) {
                Some(entry) => {
                    let blob = self
                        .git(
                            context.driver,
                            clone,
                            vec!["cat-file".into(), "blob".into(), entry.oid.clone()],
                        )
                        .await?;
                    Some(BaseFile {
                        sha: entry.oid.clone(),
                        mode: entry.mode.clone(),
                        content: text(blob)?.into(),
                    })
                }
                None => None,
            };
            let content = bytes.map(|bytes| text(bytes.clone())).transpose()?;
            files.insert(path.clone(), GeneratedFile { base, content });
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployable_paths_are_the_projects_files_and_dot_directories() {
        assert!(deployable("", "AGENTS.md"));
        assert!(deployable("", ".claude/skills/a/SKILL.md"));
        assert!(!deployable("", "src/AGENTS.md"));
        assert!(!deployable("", ".git/config"));
        assert!(deployable("app", "app/.mcp.json"));
        assert!(!deployable("app", ".claude/x"));
        assert!(!deployable("app", "apps/.claude/x"));
    }

    #[test]
    fn local_paths_resolve_inside_the_repository_only() {
        assert_eq!(resolve("app", "../shared/x").as_deref(), Some("shared/x"));
        assert_eq!(resolve("", "./packages/a").as_deref(), Some("packages/a"));
        assert_eq!(resolve("", "../outside"), None);
        assert_eq!(resolve("", "/etc"), None);
        assert_eq!(resolve("", "~/pack"), None);
    }

    #[test]
    fn local_paths_are_read_from_strings_and_objects() {
        let text = "dependencies:\n  apm:\n    - ./a\n    - owner/repo#v1\n    - path: ../b\n    \
                    - git: https://x/y\n      path: sub\ndevDependencies:\n  apm:\n    - ../c\n";
        assert_eq!(local_paths(text).unwrap(), ["./a", "../b", "../c"]);
    }

    #[test]
    fn local_paths_are_trimmed_as_apm_trims_them() {
        let text = "dependencies:\n  apm:\n    - \" /abs/a\"\n    - path: \"\t/abs/b\"\n    \
                    - git: \" ../c\"\nreplace:\n  - with:\n      path: \" /abs/d\"\n\
                    marketplaces:\n  - name: m\n    source: \" ~/e\"\n";
        let paths = local_paths(text).unwrap();
        assert_eq!(paths, ["/abs/a", "/abs/b", "../c", "/abs/d", "~/e"]);
        assert!(paths.iter().all(|p| resolve("", p).is_none()));
    }

    #[test]
    fn every_local_source_apm_reads_is_vetted() {
        let text = "dependencies:\n  apm:\n    - git: /srv/clones/x\n    - git: file:///x\n    \
                    - id: acme/x\n      path: ../sub\n    - file:///y\nreplace:\n  - with:\n      \
                    path: ../z\n  - with:\n      git: https://x/y\n      path: /sub\nmarketplaces:\n  - name: m\n    source: /abs/catalog\n  - name: r\n    \
                    source: acme/catalog\n";
        let paths = local_paths(text).unwrap();
        assert_eq!(
            paths,
            [
                "/srv/clones/x",
                "file:///x",
                "file:///y",
                "../z",
                "/abs/catalog"
            ]
        );
        assert!(
            paths
                .iter()
                .filter(|p| p.starts_with(['/', 'f']))
                .all(|p| resolve("", p).is_none())
        );
    }
}
