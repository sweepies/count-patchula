//! A Git work tree of a run's own, for an ecosystem whose tool writes files
//! no role can name (`Tree::Own`). It holds every regular file under the
//! directories the ecosystem runs in, as a checkout of the base commit the
//! tool can ask Git about: what is tracked, what is ignored, what the
//! commit holds. Once the tool has run, Git says what it changed: the
//! files a `git add` of the whole tree would stage, so an ignored file
//! stays out and a deleted one is deleted.
use super::checkout::tree_entries;
use super::*;

/// One path of the base commit's tree.
pub(super) struct Entry {
    pub mode: String,
    pub kind: String,
}

/// The base commit's tree by path, links and submodules included.
pub(super) type Listing = BTreeMap<String, Entry>;

/// The files Git reads above a directory to decide what it ignores and
/// how it treats a path there.
const GIT_FILES: [&str; 2] = [".gitignore", ".gitattributes"];

/// A run's own work tree, checked out and ready for its tools.
pub(super) struct Worktree {
    root: PathBuf,
    /// The driver's index of the tree, apart from the one the tool reads.
    index: PathBuf,
    listing: Listing,
    /// The directories the tree was built for.
    roots: BTreeSet<String>,
    /// The paths of the base commit the tree holds.
    materialized: BTreeSet<String>,
    scratch: BTreeSet<&'static str>,
}

impl Worktree {
    pub(super) fn root(&self) -> &Path {
        &self.root
    }
}

/// Whether `path` passes through a directory named in `scratch`.
fn scratched(scratch: &BTreeSet<&'static str>, path: &str) -> bool {
    path.split('/').any(|part| scratch.contains(part))
}

/// Whether a tree built for `roots` holds `path`: one of them (a local
/// package can be a single file), a path under one, or a file Git reads
/// above one.
fn holds(roots: &BTreeSet<String>, path: &str) -> bool {
    roots.iter().any(|root| {
        within(path, root)
            || (GIT_FILES.contains(&roles::leaf(path)) && within(root, directory(path)))
    })
}

/// The directories every own-tree ecosystem's tool leaves behind.
fn scratch() -> BTreeSet<&'static str> {
    descriptors()
        .flat_map(|tool| match tool.tree {
            Tree::Shared => &[][..],
            Tree::Own { scratch } => scratch,
        })
        .copied()
        .collect()
}

impl Runner {
    /// The base commit's whole tree, from the clone the checkout fetched.
    pub(super) async fn listing(&self, work: &Work<'_>, driver: &Path) -> Result<Listing, Failure> {
        let (clone, _lock) = self.locked_clone(work).await?;
        let tree = self
            .git(
                driver,
                &clone,
                vec![
                    "ls-tree".into(),
                    "-rz".into(),
                    "--full-tree".into(),
                    work.base_commit.to_owned(),
                ],
            )
            .await?;
        let mut listing = Listing::new();
        for entry in tree_entries(&tree) {
            let entry = entry?;
            listing.insert(
                entry.path.to_owned(),
                Entry {
                    mode: entry.mode.to_owned(),
                    kind: entry.kind.to_owned(),
                },
            );
        }
        Ok(listing)
    }

    /// Check a work tree out at `root` for the directories `roots`: every
    /// regular file under one, and the ignore and attribute files Git
    /// reads above it. Links and submodules stay out, so no tool follows
    /// one; what a tool leaves behind is never checked out, tracked or
    /// not. The plan's edits are written over the files the tree holds.
    ///
    /// The tree is a Git work tree of the base commit for the tool: a
    /// `.git` whose index lists the whole commit and whose objects are the
    /// clone's. It names no remote, and the driver never reads it back.
    pub(super) async fn worktree(
        &self,
        work: &Work<'_>,
        driver: &Path,
        root: PathBuf,
        listing: Listing,
        roots: &BTreeSet<String>,
    ) -> Result<Worktree, Failure> {
        let scratch = scratch();
        let materialized: BTreeSet<String> = listing
            .iter()
            .filter(|(path, entry)| {
                Mode::of(&entry.mode).is_some()
                    && entry.kind == "blob"
                    && !scratched(&scratch, path)
                    && holds(roots, path)
            })
            .map(|(path, _)| path.clone())
            .collect();
        if materialized.iter().any(|path| !safe_path(path)) {
            return Err("unsafe checkout path".into());
        }
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let index = driver.join("own-index");
        let base = work.base_commit;
        let (clone, _lock) = self.locked_clone(work).await?;
        self.git_at(
            driver,
            &clone,
            &index,
            vec!["read-tree".into(), base.to_owned()],
        )
        .await?;
        self.checkout_paths_at(driver, &clone, base, &root, &index, materialized.iter())
            .await?;
        for (path, content) in work.edits {
            if materialized.contains(path) {
                write(&root, path, content)?;
            }
        }
        // The tool's view of the checkout: the same index, a detached HEAD
        // at the base commit and the clone's objects.
        let git = root.join(".git");
        let io = |e: std::io::Error| format!("cannot prepare the work tree: {e}");
        std::fs::create_dir_all(git.join("objects/info")).map_err(io)?;
        std::fs::create_dir_all(git.join("refs/heads")).map_err(io)?;
        std::fs::write(git.join("HEAD"), format!("{base}\n")).map_err(io)?;
        std::fs::write(
            git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n",
        )
        .map_err(io)?;
        let objects = clone.join("objects");
        let objects = objects.to_str().ok_or("non UTF-8 cache path")?;
        std::fs::write(git.join("objects/info/alternates"), format!("{objects}\n")).map_err(io)?;
        std::fs::copy(&index, git.join("index")).map_err(io)?;
        // The clone holds the base commit without its history.
        if let Ok(shallow) = std::fs::read(clone.join("shallow")) {
            std::fs::write(git.join("shallow"), shallow).map_err(io)?;
        }
        Ok(Worktree {
            root,
            index,
            listing,
            roots: roots.clone(),
            materialized,
            scratch,
        })
    }

    /// What the tools changed in `tree`, as Git stages it: every path
    /// whose content or mode differs from the base commit, new files
    /// Git does not ignore, and deleted ones. A path the checkout left out
    /// is not a deletion, and a file written over one is refused.
    pub(super) async fn worktree_changes(
        &self,
        work: &Work<'_>,
        driver: &Path,
        tree: Worktree,
    ) -> Result<BTreeMap<String, GeneratedFile>, Failure> {
        let Worktree {
            root,
            index,
            listing,
            roots,
            materialized,
            scratch,
        } = tree;
        // The tool's `.git` and what it left behind are not the tree's.
        let mut leftovers = vec![root.join(".git")];
        for directory in &roots {
            leftovers.extend(scratch.iter().map(|name| root.join(directory).join(name)));
        }
        for path in leftovers {
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(&path),
                Ok(_) => std::fs::remove_file(&path),
                Err(_) => Ok(()),
            }
            .map_err(|e| e.to_string())?;
        }
        let (clone, _lock) = self.locked_clone(work).await?;
        // Only the repository's own files decide what is ignored and how a
        // path is treated: nothing under the run's home does.
        let own = |args: &[&str]| {
            let mut all = vec![
                "-c".to_owned(),
                "core.excludesFile=/dev/null".to_owned(),
                "-c".to_owned(),
                "core.attributesFile=/dev/null".to_owned(),
                format!("--work-tree={}", root.display()),
            ];
            all.extend(args.iter().map(|arg| (*arg).to_owned()));
            all
        };
        self.git_at(driver, &clone, &index, own(&["add", "--all"]))
            .await?;
        let staged = self
            .git_at(
                driver,
                &clone,
                &index,
                own(&[
                    "diff-index",
                    "--cached",
                    "--raw",
                    "-z",
                    "--no-renames",
                    work.base_commit,
                ]),
            )
            .await?;
        let mut files = BTreeMap::new();
        let mut fields = staged.split(|b| *b == 0).filter(|field| !field.is_empty());
        while let (Some(change), Some(path)) = (fields.next(), fields.next()) {
            let change = std::str::from_utf8(change).map_err(|_| "invalid Git diff entry")?;
            let path = std::str::from_utf8(path).map_err(|_| "non UTF-8 path")?;
            let mut parts = change.trim_start_matches(':').split(' ');
            let mut part = || parts.next().ok_or("invalid Git diff entry");
            let (_, mode, before, after, status) = (part()?, part()?, part()?, part()?, part()?);
            if scratched(&scratch, path) {
                continue;
            }
            if !safe_path(path) {
                return Err("unsafe repository path".into());
            }
            let deleted = status == "D";
            let base = listing.get(path);
            if !holds(&roots, path) || (base.is_some() && !materialized.contains(path)) {
                // Never checked out, so never there to delete.
                if deleted {
                    continue;
                }
                return Err(match base {
                    Some(base) if Mode::of(&base.mode).is_none() => format!(
                        "tool wrote {path}, which the repository holds as a link or submodule"
                    ),
                    _ => format!("tool wrote {path}, which is outside its directories"),
                }
                .into());
            }
            let base = match base {
                Some(base) => {
                    let blob = self
                        .git(
                            driver,
                            &clone,
                            vec!["cat-file".into(), "blob".into(), before.to_owned()],
                        )
                        .await?;
                    Some(BaseBlob {
                        sha: before.to_owned(),
                        mode: base.mode.clone(),
                        text: String::from_utf8(blob).ok().map(Into::into),
                    })
                }
                None => None,
            };
            let written = if deleted {
                None
            } else {
                let mode = Mode::of(mode).ok_or_else(|| match mode {
                    "120000" => format!("tool produced a symbolic link: {path}"),
                    _ => format!("tool produced a nested repository: {path}"),
                })?;
                let mut blob = read_blob(&root.join(path)).map_err(|e| format!("{path}: {e}"))?;
                // Git may store other bytes than the file holds, as a
                // line-ending attribute tells it to.
                if patchula_github::blob_sha(&blob.bytes) != after {
                    blob.bytes = self
                        .git(
                            driver,
                            &clone,
                            vec!["cat-file".into(), "blob".into(), after.to_owned()],
                        )
                        .await?;
                }
                Some(Blob {
                    bytes: blob.bytes,
                    mode,
                })
            };
            files.insert(path.to_owned(), GeneratedFile { base, written });
        }
        Ok(files)
    }
}
