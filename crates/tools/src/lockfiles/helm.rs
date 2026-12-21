//! A chart's lock through `helm dependency update`, which resolves each
//! dependency of the chart in its chart repository, downloads the chart
//! archives into `charts/` and records what it resolved: `Chart.lock`, or
//! `requirements.lock` for a chart of `apiVersion: v1`. Helm runs nothing
//! it downloads to do it: a chart's templates and hooks run only when it is
//! installed, and the run gets an empty plugin directory, so no downloader
//! plugin handles a repository either. Only the lock is kept.
use super::*;
use yaml_rust2::parser::{Event, EventReceiver, Parser};

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[Manager::Helm],
    tools: &["helm"],
    install: Install::Plain,
    proof: Proof::Declared,
    run: Run::Direct,
    output: Output::Default,
    tree: Tree::Shared,
};

const LOCK: &str = "Chart.lock";
/// The deprecated dependency list Helm reads for a chart of any
/// `apiVersion`: its keys are decoded over the ones `Chart.yaml` set.
const REQUIREMENTS: &str = "requirements.yaml";
/// The lock Helm writes for a chart of `apiVersion: v1`. It reads either
/// lock, for a chart of any `apiVersion`, to decide whether the lock it
/// resolved is new.
const REQUIREMENTS_LOCK: &str = "requirements.lock";

/// A YAML node of a chart's metadata, read only as far as the Count's
/// reader and Helm's agree on it.
enum Node {
    /// A scalar's text, and whether it was written plain, which a null
    /// needs.
    Scalar(String, bool),
    Sequence(Vec<Node>),
    Mapping(Vec<(String, Node)>),
}

impl Node {
    fn null(&self) -> bool {
        matches!(self, Self::Scalar(text, true) if matches!(text.as_str(), "" | "~" | "null" | "Null" | "NULL"))
    }
}

/// Builds the one document of a chart metadata file from parser events,
/// and stops at the first construct the Count does not read the way Helm
/// does.
#[derive(Default)]
struct Reader {
    documents: usize,
    /// Open sequences and mappings, each mapping with the key whose value
    /// comes next.
    open: Vec<(Node, Option<String>)>,
    root: Option<Node>,
    refused: Option<&'static str>,
}

impl Reader {
    fn refuse(&mut self, why: &'static str) {
        self.refused.get_or_insert(why);
    }
    fn close(&mut self, node: Node) {
        let Some((parent, key)) = self.open.last_mut() else {
            self.root = Some(node);
            return;
        };
        match parent {
            Node::Sequence(items) => items.push(node),
            Node::Mapping(entries) => match key.take() {
                Some(key) => entries.push((key, node)),
                None => {
                    let Node::Scalar(text, _) = node else {
                        return self.refuse("a key that is not a scalar");
                    };
                    // Helm's YAML reader merges a `<<` key into its mapping.
                    if text == "<<" {
                        return self.refuse("a merge key (<<)");
                    }
                    if entries.iter().any(|(seen, _)| *seen == text) {
                        return self.refuse("a duplicate key");
                    }
                    *key = Some(text);
                }
            },
            Node::Scalar(..) => unreachable!("a scalar is never open"),
        }
    }
}

impl EventReceiver for Reader {
    fn on_event(&mut self, event: Event) {
        if self.refused.is_some() {
            return;
        }
        match event {
            // Helm reads the first document and ignores the rest.
            Event::DocumentStart => {
                self.documents += 1;
                if self.documents > 1 {
                    self.refuse("more than one YAML document");
                }
            }
            Event::Alias(_) => self.refuse("an alias"),
            Event::Scalar(_, _, anchor, _)
            | Event::SequenceStart(anchor, _)
            | Event::MappingStart(anchor, _)
                if anchor > 0 =>
            {
                self.refuse("an anchor")
            }
            Event::Scalar(_, _, _, Some(_))
            | Event::SequenceStart(_, Some(_))
            | Event::MappingStart(_, Some(_)) => self.refuse("a tag"),
            Event::Scalar(text, style, ..) => self.close(Node::Scalar(
                text,
                style == yaml_rust2::scanner::TScalarStyle::Plain,
            )),
            Event::SequenceStart(..) => self.open.push((Node::Sequence(Vec::new()), None)),
            Event::MappingStart(..) => self.open.push((Node::Mapping(Vec::new()), None)),
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some((node, _)) = self.open.pop() {
                    self.close(node);
                }
            }
            Event::Nothing | Event::StreamStart | Event::StreamEnd | Event::DocumentEnd => {}
        }
    }
}

/// The value of the field `name` of a mapping Helm decodes into a Go
/// struct, which matches a key to a field in any case: refused when a key
/// is not ASCII, whose case folding the Count does not follow, or two keys
/// name one field.
fn field<'a>(entries: &'a [(String, Node)], name: &str) -> Result<Option<&'a Node>, String> {
    let mut found = None;
    for (n, (key, value)) in entries.iter().enumerate() {
        if !key.is_ascii() {
            return Err(format!("the key {} is not ASCII", key.escape_debug()));
        }
        if entries[..n]
            .iter()
            .any(|(seen, _)| seen.eq_ignore_ascii_case(key))
        {
            return Err(format!(
                "the keys {} name one field",
                key.to_ascii_lowercase()
            ));
        }
        if key.eq_ignore_ascii_case(name) {
            found = Some(value);
        }
    }
    Ok(found.filter(|value| !value.null()))
}

/// What the Count reads of a chart metadata file.
#[derive(Debug, Default, PartialEq)]
struct Metadata {
    /// The `apiVersion`, when the file sets one.
    api_version: Option<String>,
    /// The `repository` of every dependency, as written: Helm trims
    /// nothing, so neither does the Count.
    repositories: Vec<String>,
}

/// The `repository` of every dependency in `text`, a chart's `Chart.yaml`
/// or `requirements.yaml` or the lock Helm wrote.
fn repositories(text: &str) -> Result<Vec<String>, String> {
    metadata(text).map(|metadata| metadata.repositories)
}

/// What `text`, a chart's `Chart.yaml` or `requirements.yaml` or the lock
/// Helm wrote, sets. A file the Count cannot read exactly as Helm reads it
/// is refused, never taken as setting nothing: Helm's reader takes the
/// first of several documents, the last of duplicate keys, merges `<<`
/// keys and follows aliases, where the Count's would differ or fail.
fn metadata(text: &str) -> Result<Metadata, String> {
    let mut reader = Reader::default();
    Parser::new_from_str(text)
        .load(&mut reader, true)
        .map_err(|e| e.to_string())?;
    if let Some(why) = reader.refused {
        return Err(format!("it holds {why}"));
    }
    let entries = match reader.root {
        None => return Ok(Metadata::default()),
        Some(node) if node.null() => return Ok(Metadata::default()),
        Some(Node::Mapping(entries)) => entries,
        Some(_) => return Err("it is not a mapping".into()),
    };
    let api_version = match field(&entries, "apiVersion")? {
        None => None,
        Some(Node::Scalar(text, _)) => Some(text.clone()),
        Some(_) => return Err("its apiVersion is not a string".into()),
    };
    let dependencies = match field(&entries, "dependencies")? {
        None => {
            return Ok(Metadata {
                api_version,
                repositories: Vec::new(),
            });
        }
        Some(Node::Sequence(items)) => items,
        Some(_) => return Err("its dependencies are not a list".into()),
    };
    let mut repositories = Vec::new();
    for dependency in dependencies {
        let Node::Mapping(entries) = dependency else {
            return Err("a dependency is not a mapping".into());
        };
        match field(entries, "repository")? {
            None => {}
            Some(Node::Scalar(text, _)) => repositories.push(text.clone()),
            Some(_) => return Err("a dependency's repository is not a string".into()),
        }
    }
    Ok(Metadata {
        api_version,
        repositories,
    })
}

/// The chart in `cwd` as Helm reads it for `helm dependency update`.
struct Chart {
    /// The lock Helm writes: `requirements.lock` for a chart of
    /// `apiVersion: v1`, `Chart.lock` for any other.
    lock: &'static str,
    /// The repositories Helm may resolve the chart's dependencies in.
    repositories: Vec<String>,
}

/// The chart in `cwd`, from `Chart.yaml` and `requirements.yaml`. Helm
/// decodes the second over the first: its `apiVersion` replaces
/// `Chart.yaml`'s, which is `v1` when unset, and its dependency list
/// replaces the first but keeps any field of a dependency at the same
/// position that the second leaves out, so a repository either file names
/// counts. A chart that also holds the other lock is refused: Helm reads
/// either lock to decide whether the one it resolved is new, so the lock
/// the chart publishes could stay stale.
fn chart(context: &context::Context<'_>, cwd: &Path) -> Result<Chart, Failure> {
    let refused = |file: &str, why: String| {
        Failure::Refused(format!(
            "the chart lock in {} is not regenerated: the Count cannot read {file} exactly as Helm does, as {why}",
            context::describe_dir(context.directory)
        ))
    };
    let mut api_version = String::new();
    let mut all = BTreeSet::new();
    for file in ["Chart.yaml", REQUIREMENTS] {
        let text = match std::fs::read_to_string(cwd.join(file)) {
            Ok(text) => text,
            Err(e) if file == REQUIREMENTS && e.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(e) => return Err(format!("{file}: {e}").into()),
        };
        let metadata = metadata(&text).map_err(|why| refused(file, why))?;
        if file == "Chart.yaml" {
            api_version = metadata.api_version.unwrap_or_default();
            if api_version.is_empty() {
                api_version = "v1".into();
            }
        } else if let Some(set) = metadata.api_version {
            api_version = set;
        }
        all.extend(metadata.repositories);
    }
    let (lock, other) = if api_version == "v1" {
        (REQUIREMENTS_LOCK, LOCK)
    } else {
        (LOCK, REQUIREMENTS_LOCK)
    };
    if cwd.join(other).exists() {
        return Err(Failure::Refused(format!(
            "{lock} in {} is not regenerated: Helm reads {other} in place of {lock}",
            context::describe_dir(context.directory)
        )));
    }
    Ok(Chart {
        lock,
        repositories: all.into_iter().collect(),
    })
}

/// The repository-relative directory of a `file://` dependency's chart in
/// `directory`'s chart, resolved as Helm resolves it: the path joined to the
/// chart directory and cleaned lexically. `None` for any other repository.
/// `Some(None)` when the path is absolute, climbs above the repository
/// root, or holds anything but printable ASCII, so it names no directory
/// of the checkout the Count can vouch for.
fn local_chart(directory: &str, repository: &str) -> Option<Option<String>> {
    // Helm turns whitespace into a space and drops non-printable characters
    // before it matches `file://` exactly and joins the path, so a
    // repository is taken as `file://`, in any case, with every character
    // but printable ASCII dropped; one that has such a character at all is
    // refused, so the path checked is the path Helm reads.
    let visible: String = repository.chars().filter(char::is_ascii_graphic).collect();
    visible
        .get(..7)
        .filter(|scheme| scheme.eq_ignore_ascii_case("file://"))?;
    if visible != repository {
        return Some(None);
    }
    let path = &repository[7..];
    if path.starts_with('/') {
        return Some(None);
    }
    let mut parts: Vec<&str> = directory.split('/').filter(|p| !p.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Some(None);
                }
            }
            part => parts.push(part),
        }
    }
    Some(Some(parts.join("/")))
}

/// Whether `dir` is a real directory below `root`, reached through no
/// symlink, with no symlink inside it: `helm dependency update` loads a
/// `file://` chart by following links, which would read outside the
/// checkout.
fn unlinked(root: &Path, dir: &str) -> bool {
    fn tree(dir: &Path) -> bool {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().all(|entry| {
                entry
                    .file_type()
                    .is_ok_and(|kind| !kind.is_symlink() && (!kind.is_dir() || tree(&entry.path())))
            })
        })
    }
    let mut path = root.to_owned();
    for part in dir.split('/').filter(|p| !p.is_empty()) {
        path.push(part);
        if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            return false;
        }
    }
    tree(&path)
}

/// The first `file://` repository in `repositories` that is not a chart
/// directory inside the checkout: Helm reads such a chart's files, and
/// records its name and version in `Chart.lock`, from wherever the path
/// points on the server.
fn outside<'a>(
    directory: &str,
    baseline: &BTreeMap<String, BaseFile>,
    root: &Path,
    repositories: &'a [String],
) -> Option<&'a str> {
    repositories.iter().map(String::as_str).find(|repository| {
        local_chart(directory, repository).is_some_and(|chart| {
            !chart.is_some_and(|chart| {
                baseline.contains_key(&join(&chart, "Chart.yaml")) && unlinked(root, &chart)
            })
        })
    })
}

/// Refuse a chart with a `file://` dependency that is not a chart directory
/// inside the checkout, before Helm reads it.
fn local_charts(context: &context::Context<'_>, chart: &Chart) -> Result<(), Failure> {
    match outside(
        context.directory,
        context.baseline,
        context.root,
        &chart.repositories,
    ) {
        None => Ok(()),
        Some(repository) => Err(Failure::Refused(format!(
            "{} in {} is not regenerated: the dependency repository {} is not a chart directory inside the repository",
            chart.lock,
            context::describe_dir(context.directory),
            repository.escape_debug()
        ))),
    }
}

/// Discard the `lock` Helm wrote as `leaf` for `directory`'s chart when it records a
/// `file://` dependency outside the checkout, or cannot be read as Helm
/// wrote it. Helm has read that chart by then: `local_charts` is what keeps
/// it from reading, and this keeps any read the Count's reading of the
/// chart missed out of a commit.
pub(super) fn recorded_outside(
    directory: &str,
    baseline: &BTreeMap<String, BaseFile>,
    root: &Path,
    leaf: &str,
    lock: &str,
) -> Result<(), Failure> {
    let refused = |why: String| {
        Failure::Refused(format!(
            "{leaf} in {} is not published: {why}",
            context::describe_dir(directory)
        ))
    };
    let recorded = repositories(lock).map_err(|why| {
        refused(format!(
            "the Count cannot read the lock Helm wrote, as {why}"
        ))
    })?;
    match outside(directory, baseline, root, &recorded) {
        None => Ok(()),
        Some(repository) => Err(refused(format!(
            "Helm recorded the dependency repository {}, which is not a chart directory inside the repository",
            repository.escape_debug()
        ))),
    }
}

/// A chart lock with its `generated` timestamp left out, which Helm
/// rewrites on every run.
fn without_timestamp(text: &str) -> Option<serde_yaml_ng::Value> {
    let mut value: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).ok()?;
    value.as_mapping_mut()?.remove("generated");
    Some(value)
}

/// Every file under `dir`, by path relative to it, as bytes: Helm writes
/// chart archives beside the text the rest of the run reads.
fn files(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
        for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_dir() {
                walk(root, &path, out)?;
                continue;
            }
            if !kind.is_file() {
                return Err("helm produced a link or special file".into());
            }
            let relative = path
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_str()
                .ok_or("non UTF-8 path")?
                .to_owned();
            out.insert(relative, std::fs::read(&path).map_err(|e| e.to_string())?);
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out)?;
    Ok(out)
}

/// The name Helm caches a repository's index under: a digest of its URL,
/// so two runs sharing a cache never read each other's index for a name.
fn repository_name(url: &str) -> String {
    format!("patchula-{}", &hash(url.as_bytes())[..16])
}

impl Runner {
    /// Regenerate the chart's lock.
    pub(super) async fn helm_lock(&self, context: context::Context<'_>) -> Result<(), Failure> {
        let cwd = context.cwd();
        let chart = chart(&context, &cwd)?;
        let lock = chart.lock;
        // The `file://` semantics `local_charts` follows are Helm's own,
        // checked on one version.
        let version = context.version("helm")?;
        if version != default_version("helm")? {
            return Err(Failure::Refused(format!(
                "{lock} in {} is not regenerated: the repository pins Helm {version}, and the Count checks file:// dependencies as Helm {} reads them",
                context::describe_dir(context.directory),
                default_version("helm")?
            )));
        }
        local_charts(&context, &chart)?;
        let credentials = self.helm_credentials(&chart.repositories);
        let helm = context.driver.join("home/helm");
        let plugins = helm.join("plugins");
        std::fs::create_dir_all(&plugins).map_err(|e| e.to_string())?;
        // Helm finds an https repository's credentials by its URL in
        // `repositories.yaml`; the file always exists, so none is read
        // from anywhere else.
        let repositories = credentials
            .repositories
            .iter()
            .map(|repository| {
                serde_json::json!({
                    "name": repository_name(&repository.url),
                    "url": repository.url,
                    "username": repository.username,
                    "password": repository.password,
                })
            })
            .collect::<Vec<_>>();
        let mut private = context::Private::default();
        let repository_config = helm.join("repositories.yaml");
        private.write(
            &repository_config,
            &serde_json::json!({ "apiVersion": "", "repositories": repositories }).to_string(),
        )?;
        let registry_config = helm.join("registry.json");
        private.write(
            &registry_config,
            credentials.registry.as_deref().unwrap_or("{}"),
        )?;
        let path = |dir: &Path| dir.to_string_lossy().into_owned();
        let env = vec![
            ("HELM_CONFIG_HOME".into(), path(&helm.join("config"))),
            ("HELM_DATA_HOME".into(), path(&helm.join("data"))),
            ("HELM_CACHE_HOME".into(), path(&helm.join("cache"))),
            ("HELM_PLUGINS".into(), path(&plugins)),
            ("HELM_REPOSITORY_CONFIG".into(), path(&repository_config)),
            ("HELM_REGISTRY_CONFIG".into(), path(&registry_config)),
            ("HELM_NO_PLUGINS".into(), "1".into()),
        ];
        let before = files(&cwd)?;
        self.tool(
            context.driver,
            Invocation {
                descriptor: &DESCRIPTOR,
                tools: vec![("helm".into(), version)],
                bin: caches::Bin::Helm,
                cwd: None,
                env,
                held: credentials::Held::of(credentials.entries.iter().copied()),
                refused: None,
                public: context.public,
                args: vec!["dependency".into(), "update".into(), path(&cwd)],
            },
        )
        .await?;
        drop(private);
        // The archives Helm downloaded are not kept, and nothing else it
        // may have touched in the chart is either.
        let charts = cwd.join("charts");
        let after = files(&cwd)?;
        for (path, text) in &after {
            if path == lock || before.get(path) == Some(text) {
                continue;
            }
            let archive = contract::directory(path) == "charts"
                && path.ends_with(".tgz")
                && !before.contains_key(path);
            if !archive {
                return Err(format!(
                    "helm changed {} in the chart, which the run does not keep",
                    join(context.directory, path)
                )
                .into());
            }
            std::fs::remove_file(cwd.join(path)).map_err(|e| e.to_string())?;
        }
        if let Some(path) = before.keys().find(|path| !after.contains_key(*path)) {
            return Err(format!(
                "helm removed {} from the chart",
                join(context.directory, path)
            )
            .into());
        }
        if std::fs::read_dir(&charts).is_ok_and(|mut dir| dir.next().is_none()) {
            std::fs::remove_dir(&charts).map_err(|e| e.to_string())?;
        }
        let Some(written) = after
            .get(lock)
            .and_then(|written| std::str::from_utf8(written).ok())
        else {
            return Err(format!("tool did not produce {lock}").into());
        };
        recorded_outside(
            context.directory,
            context.baseline,
            context.root,
            lock,
            written,
        )?;
        // A run that resolved what the lock already records changes only
        // its timestamp, which is not a change to publish.
        let base = context
            .baseline
            .get(&join(context.directory, lock))
            .map(|file| file.content.as_ref());
        if let Some(base) = base
            && without_timestamp(base).is_some_and(|base| Some(base) == without_timestamp(written))
        {
            std::fs::write(cwd.join(lock), base).map_err(|e| e.to_string())?;
        }
        // The update edits whichever file lists the dependency.
        let manifest = [REQUIREMENTS, "Chart.yaml"]
            .into_iter()
            .find(|manifest| context.file_changed(manifest))
            .unwrap_or("Chart.yaml");
        context.ensure_lock_moved(lock, manifest, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The repositories of a chart's dependencies are read with the field
    /// names Helm matches in any case, and an empty file lists none.
    #[test]
    fn dependency_repositories_are_read_as_helm_reads_them() {
        assert_eq!(
            repositories(
                "apiVersion: v2\nname: app\nDependencies:\n  - name: a\n    REPOSITORY: file://../a\n  - name: b\n    repository: https://charts.example.test\n  - name: c\n"
            ),
            Ok(vec![
                "file://../a".to_string(),
                "https://charts.example.test".to_string()
            ])
        );
        for empty in ["", "# nothing\n", "~\n", "name: app\ndependencies:\n"] {
            assert_eq!(repositories(empty), Ok(Vec::new()), "{empty:?}");
        }
    }

    /// A chart file's `apiVersion` is read as Helm reads it: the field in
    /// any case, and unset when it is null or missing.
    #[test]
    fn the_api_version_is_read_as_helm_reads_it() {
        let api_version = |text: &str| metadata(text).unwrap().api_version;
        assert_eq!(
            api_version("apiVersion: v1\nname: app\n"),
            Some("v1".into())
        );
        assert_eq!(api_version("APIVERSION: \"v2\"\n"), Some("v2".into()));
        assert_eq!(api_version("apiVersion: \"null\"\n"), Some("null".into()));
        for unset in ["name: app\n", "apiVersion:\n", "apiVersion: ~\n", ""] {
            assert_eq!(api_version(unset), None, "{unset:?}");
        }
        assert!(metadata("apiVersion: [v1]\n").is_err());
        assert!(metadata("apiVersion: v1\napiversion: v2\n").is_err());
    }

    /// A chart file the Count would read differently from Helm, or not at
    /// all, is refused rather than taken as listing no dependency.
    #[test]
    fn a_chart_file_read_differently_from_helm_is_refused() {
        for text in [
            // Helm takes the last of duplicate keys.
            "dependencies: []\ndependencies:\n  - repository: file://../../outside\n",
            "dependencies:\n  - repository: https://a.test\n    repository: file://../../outside\n",
            "dependencies:\n  - repository: https://a.test\n    Repository: file://../../outside\n",
            "annotations:\n  a: 1\n  a: 2\n",
            // Helm takes the first of several documents.
            "dependencies:\n  - repository: file://../../outside\n---\nname: app\n",
            "---\n---\n",
            // Helm merges `<<` keys and follows aliases.
            "dependencies:\n  - <<: {repository: file://../../outside}\n",
            "x: &d {repository: file://../../outside}\ndependencies:\n  - *d\n",
            "dependencies: &d []\n",
            "dependencies:\n  - repository: !!str file://../../outside\n",
            // Keys Go would fold into a field the Count does not see.
            "dependencieſ:\n  - repository: file://../../outside\n",
            "dependencies:\n  - repoſitory: file://../../outside\n",
            // Not a chart file at all.
            "dependencies: [\n",
            "- a\n",
            "dependencies: file://../../outside\n",
            "dependencies:\n  - file://../../outside\n",
            "dependencies:\n  - repository: [file://../../outside]\n",
            "? [a]\n: b\n",
        ] {
            assert!(repositories(text).is_err(), "{text:?}");
        }
    }

    /// A `file://` repository is checked as the path Helm reads, and one
    /// Helm would read differently from how it is written is refused.
    #[test]
    fn a_file_repository_is_the_path_helm_reads() {
        assert_eq!(
            local_chart("app", "file://../common"),
            Some(Some("common".into()))
        );
        assert_eq!(
            local_chart("app", "FILE://sub/../common"),
            Some(Some("app/common".into()))
        );
        assert_eq!(local_chart("app", "https://charts.example.test"), None);
        assert_eq!(local_chart("app", "oci://registry.example.test/c"), None);
        for repository in [
            "\u{7}file://../../outside",
            " file://../common",
            "file:/\u{200b}/../common",
            "file://../common\u{7}",
            "file://../common ",
            "file://../com\tmon",
            "file://../common\u{a0}",
            "file:///etc",
            "file://../..",
        ] {
            assert_eq!(local_chart("app", repository), Some(None), "{repository:?}");
        }
    }

    /// A chart directory is inside the checkout only when no link leads to
    /// it or sits in it.
    #[test]
    fn a_linked_chart_directory_is_outside() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("charts/real/templates")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("charts/linked")).unwrap();
        assert!(unlinked(root.path(), "charts/real"));
        assert!(!unlinked(root.path(), "charts/linked"));
        assert!(!unlinked(root.path(), "charts/missing"));
        std::os::unix::fs::symlink(
            outside.path(),
            root.path().join("charts/real/templates/escape"),
        )
        .unwrap();
        assert!(!unlinked(root.path(), "charts/real"));
        assert!(!unlinked(root.path(), "charts"));
    }
}
