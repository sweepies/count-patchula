use crate::*;
use regex::Regex;
use serde_yaml_ng::Value;

pub(crate) fn version_comment(value: &str) -> bool {
    static VERSION: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^v?[0-9]+(?:\.[0-9]+){0,2}(?:[-+][0-9A-Za-z.-]+)?$").expect("version comment")
    });
    VERSION.is_match(value)
}

/// A version comment on an action pin: a version, or a monorepo tag that
/// prefixes one with its component's name (`deploy/v1.2.3`), as
/// release-please and changesets tag each package of a repository.
pub(crate) fn tag_comment(value: &str) -> bool {
    let version = match value.rsplit_once('/') {
        Some((prefix, version)) => {
            if prefix.is_empty()
                || !prefix.split('/').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                })
            {
                return false;
            }
            version
        }
        None => value,
    };
    version_comment(version)
}

/// Forgejo's documented default `DEFAULT_ACTIONS_URL`. Gitea defaults to
/// GitHub, so only files under `.forgejo/` resolve bare refs here.
const FORGEJO_ACTIONS: &str = "data.forgejo.org";

/// A `with:` key that names a version: `version`, or one ending in
/// `-version` or `_version`, such as `node-version`.
fn version_input(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key == "version" || key.ends_with("-version") || key.ends_with("_version")
}

/// A workflow or action file's dependencies, and the version inputs its
/// steps write that the Count does not track.
fn extract(path: &str, text: &Lines<'_>) -> Result<(Vec<Dependency>, Vec<Skipped>), String> {
    let bare = path.starts_with(".forgejo/").then_some(FORGEJO_ACTIONS);
    let forge = path.starts_with(".forgejo/") || path.starts_with(".gitea/");
    let root = text.yaml_document()?;
    let (locations, aliases) = text.yaml_aliased()?;
    // Every scalar is located through the file's YAML structure, parsed
    // once: a matching line inside a `run: |` script is text, never a step.
    let mut file = Workflow {
        path,
        text,
        bare,
        locations,
        aliases,
        out: Vec::new(),
        inputs: Vec::new(),
        matrix_seen: std::collections::BTreeSet::new(),
        seen: BTreeMap::new(),
        conflicts: std::collections::BTreeSet::new(),
    };
    if let Some(jobs) = root.get("jobs").and_then(Value::as_mapping) {
        for (job, value) in jobs {
            let job = job.as_str().unwrap_or("?");
            let at = format!("/jobs/{}", pointer_token(job));
            // Forgejo and Gitea runner labels name the instance's own runners.
            if let Some(runs_on) = value.get("runs-on").filter(|_| !forge) {
                file.runners(
                    runs_on,
                    &format!("/jobs/{job}/runs-on"),
                    &format!("{at}/runs-on"),
                );
            }
            if let Some(reference) = value.get("uses").and_then(Value::as_str) {
                file.add(
                    reference,
                    &format!("{at}/uses"),
                    &format!("{at}/uses"),
                    DependencyKind::ReusableWorkflow,
                )?;
                file.version_inputs(reference, value, &at, Some((value, &at)));
            }
            if let Some(steps) = value.get("steps").and_then(Value::as_sequence) {
                file.steps(steps, &format!("{at}/steps"), Some((value, &at)))?;
            }
            if let Some(container) = value.get("container")
                && let Some(image) = container
                    .as_str()
                    .or_else(|| container.get("image").and_then(Value::as_str))
            {
                file.add(
                    image,
                    &format!("{at}/container"),
                    &if container.is_string() {
                        format!("{at}/container")
                    } else {
                        format!("{at}/container/image")
                    },
                    DependencyKind::ContainerImage,
                )?;
            }
            if let Some(services) = value.get("services").and_then(Value::as_mapping) {
                for (name, service) in services {
                    if let Some(image) = service.get("image").and_then(Value::as_str) {
                        let pointer = format!(
                            "{at}/services/{}/image",
                            pointer_token(name.as_str().unwrap_or("?"))
                        );
                        file.add(image, &pointer, &pointer, DependencyKind::ContainerImage)?;
                    }
                }
            }
        }
    }
    if let Some(steps) = root
        .get("runs")
        .filter(|runs| runs.get("using").and_then(Value::as_str) == Some("composite"))
        .and_then(|runs| runs.get("steps"))
        .and_then(Value::as_sequence)
    {
        file.steps(steps, "/runs/steps", None)?;
    }
    let Workflow {
        mut out,
        mut inputs,
        conflicts,
        ..
    } = file;
    // An anchor whose aliases give it different meanings, such as an action
    // and a container image, has no one update that suits every use.
    out.retain(|dep| {
        if !conflicts.contains(&dep.location.start) {
            return true;
        }
        inputs.push(Skipped {
            manager: Manager::GithubActions,
            file: path.into(),
            line: Some(dep.location.line),
            value: text[dep.location.start..dep.location.end]
                .split(" #")
                .next()
                .unwrap_or_default()
                .trim()
                .into(),
            reason: SHARED.into(),
        });
        false
    });
    Ok((out, inputs))
}

/// Why an anchored scalar its aliases use with different meanings is not
/// updated.
const SHARED: &str = "the value is shared through a YAML anchor whose aliases use it with different meanings (such as an action and a container image), so no one update suits every use; give each use its own value";

/// One workflow or action file being extracted.
struct Workflow<'a, 'b> {
    path: &'a str,
    text: &'a Lines<'b>,
    bare: Option<&'a str>,
    /// Every scalar's span, by its pointer under the document (`/0`).
    locations: &'a BTreeMap<String, Location>,
    /// The file's YAML aliases, so a value reached through one is located at
    /// its anchor.
    aliases: &'a crate::yaml_locations::Aliases,
    out: Vec<Dependency>,
    /// Version inputs written into steps, which the Count does not track.
    inputs: Vec<Skipped>,
    /// The matrix entries already recorded, by their anchor's pointer.
    matrix_seen: std::collections::BTreeSet<String>,
    /// Each located scalar a dependency was recorded at, by its start, with
    /// the dependency's kind: a scalar several aliases reach is recorded
    /// once, at its anchor, and one used with different meanings not at all.
    seen: BTreeMap<usize, DependencyKind>,
    /// Anchored scalars used with different meanings, by their start.
    conflicts: std::collections::BTreeSet<usize>,
}

impl Workflow<'_, '_> {
    /// `job` is the job holding the steps and its pointer, for the build
    /// matrix their inputs may read; a composite action has none.
    fn steps(
        &mut self,
        steps: &[Value],
        pointer: &str,
        job: Option<(&Value, &str)>,
    ) -> Result<(), String> {
        for (i, step) in steps.iter().enumerate() {
            if let Some(reference) = step.get("uses").and_then(Value::as_str) {
                let uses = format!("{pointer}/{i}/uses");
                self.add(reference, &uses, &uses, DependencyKind::Action)?;
                self.version_inputs(reference, step, &format!("{pointer}/{i}"), job);
            }
        }
        Ok(())
    }

    /// The scalar at `pointer` (without the document's `/0`) as written, and
    /// its line: YAML would read `3.10` as the number 3.1. A value reached
    /// through an alias is read at its anchor. Only strings and numbers name
    /// versions.
    fn written(&self, pointer: &str, value: &Value) -> Option<(String, Option<usize>)> {
        if !matches!(value, Value::String(_) | Value::Number(_)) {
            return None;
        }
        let location = self
            .locations
            .get(&self.aliases.resolve(&format!("/0{pointer}")));
        let text: &str = self.text;
        let written = location
            .and_then(|l| text.get(l.start..l.end))
            .map(|raw| raw.trim_matches(['\'', '"']).to_owned())
            .or_else(|| match value {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })?;
        (!written.is_empty()).then(|| (written, location.map(|l| l.line)))
    }

    /// Records each literal version a step or reusable workflow call passes
    /// in `with:`, and each build matrix entry such an input reads. The
    /// Count reads no action's inputs: what an input means is the action's
    /// own business, so a tool version kept there is never updated.
    fn version_inputs(
        &mut self,
        reference: &str,
        step: &Value,
        pointer: &str,
        job: Option<(&Value, &str)>,
    ) {
        let Some(with) = step.get("with").and_then(Value::as_mapping) else {
            return;
        };
        let action = reference.split('@').next().unwrap_or(reference);
        for (key, value) in with {
            let Some(key) = key.as_str().filter(|key| version_input(key)) else {
                continue;
            };
            let Some((written, line)) =
                self.written(&format!("{pointer}/with/{}", pointer_token(key)), value)
            else {
                continue;
            };
            let file_input = format!("{key}{}file", if key.contains('_') { '_' } else { '-' });
            if written.contains("${{") {
                if let Some(job) = job {
                    self.matrix_versions(action, key, &file_input, &written, job);
                }
                continue;
            }
            self.inputs.push(Skipped {
                manager: Manager::GithubActions,
                file: self.path.into(),
                line,
                value: format!("{action} {key}: {written}"),
                reason: format!(
                    "the Count does not track versions in action inputs. Keep the version in `.tool-versions` (or the tool's own version file) and pass that file to the action's `{file_input}` input, if it has one, so the Count updates the file. If the action cannot read a version file, ask its maintainers to support `.tool-versions`"
                ),
            });
        }
    }

    /// Records the literal entries of each `strategy.matrix` key that
    /// `expression`, a version input's value, reads: `matrix.<key>` or
    /// `matrix['<key>']` anywhere in it, such as `matrix.node || '22'`, in
    /// any case, as GitHub reads property names. That is the key's own list
    /// and the `include` entries that set it. A matrix built by an
    /// expression has no literal entries. Each entry is recorded once,
    /// however many inputs read it.
    fn matrix_versions(
        &mut self,
        action: &str,
        input: &str,
        file_input: &str,
        expression: &str,
        (job, at): (&Value, &str),
    ) {
        static MATRIX: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
            Regex::new(
                r#"(?i)\bmatrix\s*(?:\.\s*([A-Za-z0-9_-]+)|\[\s*'([^']*)'\s*\]|\[\s*"([^"]*)"\s*\])"#,
            )
            .expect("matrix expression")
        });
        /// The entry of mapping `map` whose key is `name` in any case.
        fn field<'v>(map: &'v Value, name: &str) -> Option<(&'v str, &'v Value)> {
            map.as_mapping()?.iter().find_map(|(key, value)| {
                key.as_str()
                    .filter(|key| key.eq_ignore_ascii_case(name))
                    .map(|key| (key, value))
            })
        }
        let Some(matrix) = job
            .get("strategy")
            .and_then(|s| s.get("matrix"))
            .filter(|m| m.is_mapping())
        else {
            return;
        };
        let names = MATRIX.captures_iter(expression).filter_map(|c| {
            (1..=3)
                .find_map(|i| c.get(i))
                .map(|m| m.as_str().to_owned())
        });
        for name in names.collect::<Vec<_>>() {
            let base = format!("{at}/strategy/matrix");
            let mut entries = Vec::new();
            match field(matrix, &name) {
                Some((key, Value::Sequence(items))) => {
                    let token = pointer_token(key);
                    entries.extend(
                        items
                            .iter()
                            .enumerate()
                            .map(|(i, item)| (format!("{base}/{token}/{i}"), item)),
                    );
                }
                Some((key, value)) => {
                    entries.push((format!("{base}/{}", pointer_token(key)), value))
                }
                None => {}
            }
            if let Some((_, Value::Sequence(include))) = field(matrix, "include") {
                entries.extend(include.iter().enumerate().filter_map(|(i, entry)| {
                    field(entry, &name).map(|(key, value)| {
                        (format!("{base}/include/{i}/{}", pointer_token(key)), value)
                    })
                }));
            }
            for (pointer, value) in entries {
                let Some((written, line)) = self.written(&pointer, value) else {
                    continue;
                };
                // Jobs that share a list through an anchor share its entries.
                let anchor = self.aliases.resolve(&format!("/0{pointer}"));
                if written.contains("${{") || !self.matrix_seen.insert(anchor) {
                    continue;
                }
                self.inputs.push(Skipped {
                    manager: Manager::GithubActions,
                    file: self.path.into(),
                    line,
                    value: format!("{action} {input}: {written}"),
                    reason: format!(
                        "the Count does not track versions in a build matrix; this entry reaches the action's `{input}` input through `matrix.{name}`. A custom extractor can track the matrix entries. If the matrix holds only one version, keep it in `.tool-versions` (or the tool's own version file) and pass that file to the action's `{file_input}` input instead"
                    ),
                });
            }
        }
    }

    /// The span of the scalar at `at` (a pointer without the document's
    /// `/0`), read at its anchor when an alias reaches it. A block-style
    /// scalar runs on to the end of its line so its version comment is
    /// edited with it: nothing but whitespace and a comment may follow it,
    /// and no flow collection may open before it. A scalar inside a flow
    /// collection is its own text alone, with no version comment, since a
    /// comment added on pinning would swallow the collection's closing
    /// bracket.
    fn located(&self, at: &str) -> Result<(usize, usize), String> {
        let location = self
            .locations
            .get(&self.aliases.resolve(&format!("/0{at}")))
            .ok_or_else(|| format!("cannot locate {at}: it is not a plain or quoted scalar"))?;
        let text: &str = self.text;
        let line_start = text[..location.start].rfind('\n').map_or(0, |n| n + 1);
        let line_end = text[location.end..]
            .find('\n')
            .map_or(text.len(), |n| location.end + n);
        let rest = &text[location.end..line_end];
        let tail = rest.trim_start_matches([' ', '\t']);
        let block = !text[line_start..location.start].contains(['{', '['])
            && (tail.trim_end_matches('\r').is_empty()
                || (tail.starts_with('#') && tail.len() < rest.len()));
        Ok(if block {
            (location.start, line_end)
        } else {
            (location.start, location.end)
        })
    }

    /// `pointer` is the one the dependency records; `at` the one its
    /// scalar sits at.
    fn add(
        &mut self,
        reference: &str,
        pointer: &str,
        at: &str,
        kind: DependencyKind,
    ) -> Result<(), String> {
        let (path, text, bare) = (self.path, self.text, self.bare);
        if reference.starts_with("./") || reference.contains("${{") {
            return Ok(());
        }
        let (start, end) = self.located(at)?;
        let raw = &text[start..end];
        let image = kind == DependencyKind::ContainerImage || reference.starts_with("docker://");
        let mut subpath = None;
        let (name, package, source, current, digest, resolved) = if image {
            let value = reference.strip_prefix("docker://").unwrap_or(reference);
            let (value, digest) = value
                .split_once('@')
                .map_or((value, None), |(v, d)| (v, Some(d.to_owned())));
            let (package, current) = value
                .rsplit_once(':')
                .filter(|(_, tag)| !tag.contains('/'))
                .unwrap_or((value, "latest"));
            (
                package.into(),
                package.into(),
                Source::Docker,
                current.into(),
                digest,
                None,
            )
        } else {
            // The first `@` ends the name, as the runner and gh-actions-lock
            // read it: a ref such as `release@2024` keeps its own `@`.
            let Some((name, reference)) = reference.split_once('@') else {
                return Ok(());
            };
            let Some((name, package, source, path)) = repository(name, bare) else {
                return Ok(());
            };
            // Only an action's directory names a component whose own tags
            // it may release under; a reusable workflow's path is a file.
            subpath = path.filter(|_| kind == DependencyKind::Action);
            let digest = commit_hash(reference).then(|| reference.to_owned());
            let comment = raw
                .split_once(" #")
                .map(|(_, c)| c.trim())
                .and_then(|c| c.split_whitespace().next());
            let version = if digest.is_some() {
                comment.filter(|v| tag_comment(v))
            } else {
                Some(reference)
            };
            (
                name,
                package,
                source,
                version.unwrap_or(reference).into(),
                digest,
                version.map(str::to_owned),
            )
        };
        let kind = if image {
            DependencyKind::ContainerImage
        } else {
            kind
        };
        // A scalar several aliases reach is one dependency, at its anchor.
        match self.seen.get(&start) {
            Some(seen) if *seen == kind => return Ok(()),
            Some(_) => {
                self.conflicts.insert(start);
                return Ok(());
            }
            None => {
                self.seen.insert(start, kind);
            }
        }
        self.out.push(Dependency {
            cooldown: None,
            manager: Manager::GithubActions,
            file: path.into(),
            location: Location::new(text, start, end, pointer.into()),
            form: if image {
                EditForm::Image {
                    syntax: Syntax::Yaml,
                    digest: DigestField::Reference,
                    comment: true,
                }
            } else {
                EditForm::Scalar(Syntax::Yaml)
            },
            name,
            package,
            kind,
            current,
            resolved,
            digest,
            source,
            scheme: if image { Scheme::Docker } else { Scheme::Loose },
            extract: None,
            lockfiles: Vec::new(),
            subpath,
            registry: None,
        });
        Ok(())
    }
}

/// The name, lookup package, source and path inside the repository of an
/// action. A URL names its host; a bare `owner/repo` resolves on GitHub, or
/// on `bare` where the runner's documented default action host is another
/// forge. Hosts without a supported tag API are skipped.
fn repository(name: &str, bare: Option<&str>) -> Option<(String, String, Source, Option<String>)> {
    let (host, path) = match name
        .strip_prefix("https://")
        .or_else(|| name.strip_prefix("http://"))
    {
        Some(rest) => {
            let (host, path) = rest.split_once('/')?;
            (Some(host.to_ascii_lowercase()), path)
        }
        None => (None, name),
    };
    let mut parts = path.split('/');
    let repo = format!(
        "{}/{}",
        parts.next().filter(|p| !p.is_empty())?,
        parts.next().filter(|p| !p.is_empty())?
    );
    let path = parts
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let path = (!path.is_empty()).then_some(path);
    match (host.as_deref(), bare) {
        (Some("github.com"), _) | (None, None) => {
            Some((repo.clone(), repo, Source::GithubTags, path))
        }
        (None, Some(bare)) => Some((
            repo.clone(),
            format!("{bare}/{repo}"),
            Source::ForgeTags,
            path,
        )),
        (Some(host), _) => crate::gitea_host(host).then(|| {
            let package = format!("{host}/{repo}");
            (package.clone(), package, Source::ForgeTags, path)
        }),
    }
}

impl Workflow<'_, '_> {
    /// The hosted runner labels `value`, a job's `runs-on`, names. `pointer`
    /// is the one each dependency records, `at` the one its scalars sit at
    /// (without the document's `/0`). A label is found through the file's
    /// YAML structure, at its anchor when an alias reaches it, so a label
    /// several jobs share through an anchor is one dependency.
    fn runners(&mut self, value: &Value, pointer: &str, at: &str) {
        if let Some(labels) = value.as_sequence() {
            // A self-hosted job may use OS-looking custom labels.
            if labels.iter().any(|v| v.as_str() == Some("self-hosted")) {
                return;
            }
            for (i, label) in labels.iter().enumerate() {
                self.runners(label, &format!("{pointer}/{i}"), &format!("{at}/{i}"));
            }
            return;
        }
        if value.is_mapping() {
            // Runner groups select organizational infrastructure, not hosted images.
            if value.get("group").is_none()
                && let Some(labels) = value.get("labels")
            {
                self.runners(
                    labels,
                    &format!("{pointer}/labels"),
                    &format!("{at}/labels"),
                );
            }
            return;
        }
        let Some(label) = value.as_str().filter(|s| !s.contains("${{")) else {
            return;
        };
        let Some((os, tail)) = label
            .split_once('-')
            .filter(|(os, _)| matches!(*os, "ubuntu" | "macos" | "windows"))
        else {
            return;
        };
        let (version, suffix) = tail.split_once('-').unwrap_or((tail, ""));
        if version != "latest" && !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return;
        }
        if version.is_empty() || !matches!(suffix, "" | "arm" | "intel" | "vs2026" | "vs2026-arm") {
            return;
        }
        let package = if suffix.is_empty() {
            os.into()
        } else {
            format!("{os}-{suffix}")
        };
        let Some(location) = self
            .locations
            .get(&self.aliases.resolve(&format!("/0{at}")))
        else {
            return;
        };
        // The label inside its quotes; a label is plain text, so a quoted
        // one holds no escapes.
        let text: &str = self.text;
        let raw = &text[location.start..location.end];
        let quoted = raw.len() >= 2 && (raw.starts_with('"') || raw.starts_with('\''));
        let start = location.start + usize::from(quoted);
        if text.get(start..start + label.len()) != Some(label) {
            return;
        }
        match self.seen.get(&start) {
            Some(DependencyKind::Runner) => return,
            Some(_) => {
                self.conflicts.insert(start);
                return;
            }
            None => {
                self.seen.insert(start, DependencyKind::Runner);
            }
        }
        self.out.push(Dependency {
            cooldown: None,
            manager: Manager::GithubActions,
            file: self.path.into(),
            location: Location::new(self.text, start, start + label.len(), pointer.into()),
            form: EditForm::Scalar(Syntax::Yaml),
            name: package.clone(),
            package,
            kind: DependencyKind::Runner,
            current: version.into(),
            resolved: (version != "latest").then(|| version.into()),
            digest: None,
            source: Source::GithubRunners,
            scheme: Scheme::Loose,
            extract: None,
            lockfiles: Vec::new(),
            subpath: None,
            registry: None,
        });
    }
}

/// Render an action or APM scalar at its extracted location, retaining
/// subpaths, quoting, whitespace, and the rest of an existing version comment.
/// An APM entry separates its ref with `#` rather than `@`.
pub fn replacement(
    dep: &Dependency,
    text: &str,
    value: &str,
    digest: Option<&str>,
) -> Result<String, String> {
    let raw = text
        .get(dep.location.start..dep.location.end)
        .ok_or("invalid action location")?;
    let (scalar, comment) = raw
        .split_once(" #")
        .map_or((raw, None), |(a, b)| (a, Some(b)));
    let separator = if dep.manager == Manager::Apm {
        '#'
    } else {
        '@'
    };
    // An action's ref starts after the first `@`, where extraction split
    // it; an APM ref after the last `#`.
    let at = if dep.manager == Manager::Apm {
        scalar.rfind(separator)
    } else {
        scalar.find(separator)
    }
    .ok_or("action scalar has no ref")?;
    let old_ref = scalar[at + 1..].trim_end_matches(['\'', '"', ' ', '\t', '\r']);
    let end = at + 1 + old_ref.len();
    let mut result = format!(
        "{}{}{}",
        &scalar[..at + 1],
        digest.unwrap_or(value),
        &scalar[end..]
    );
    if let Some(comment) = comment {
        result.push_str(" #");
        let old = comment.split_whitespace().next().unwrap_or("");
        if (version_comment(old) && dep.digest.is_none())
            || (tag_comment(old) && dep.resolved.as_deref() == Some(old))
        {
            let lead = comment.len() - comment.trim_start().len();
            result.push_str(&comment[..lead]);
            result.push_str(value);
            result.push_str(&comment[lead + old.len()..]);
        } else if digest.is_some()
            && (dep.digest.is_none() || (dep.resolved.is_none() && tag_comment(value)))
        {
            let lead = comment.len() - comment.trim_start().len();
            result.push_str(&comment[..lead]);
            result.push_str(value);
            result.push(' ');
            result.push_str(comment.trim_start());
        } else {
            result.push_str(comment);
        }
    } else if digest.is_some()
        && (dep.resolved.is_some() || tag_comment(value))
        && ends_line(text, dep.location.end)
    {
        let suffix = result.split_off(result.trim_end_matches([' ', '\t', '\r']).len());
        result.push_str(" # ");
        result.push_str(value);
        result.push_str(&suffix);
    }
    Ok(result)
}

/// Whether nothing but whitespace and a comment follows `at` on its line, so
/// a comment added there ends nothing else: inside a flow collection it
/// would swallow the closing bracket.
fn ends_line(text: &str, at: usize) -> bool {
    text[at..].split('\n').next().is_some_and(|rest| {
        let rest = rest.trim_start();
        rest.trim_end().is_empty() || rest.starts_with('#')
    })
}

pub fn runner_replacement(dep: &Dependency, text: &str, value: &str) -> Result<String, String> {
    if dep.kind != DependencyKind::Runner {
        return Err("not a runner dependency".into());
    }
    let label = text
        .get(dep.location.start..dep.location.end)
        .ok_or("invalid runner location")?;
    Ok(label.replacen(&dep.current, value, 1))
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        Proposing {
            written: Written::TagAtPrecision,
            unversioned: Unversioned {
                looked_up: matches!(dep.source, Source::GithubTags | Source::ForgeTags),
                opaque: true,
            },
            short_tags: if matches!(dep.source, Source::GithubTags | Source::ForgeTags) {
                ShortTags::Floating
            } else {
                ShortTags::Fixed
            },
            pin: Pin {
                commit: matches!(dep.source, Source::GithubTags | Source::ForgeTags),
                comment: matches!(dep.source, Source::GithubTags | Source::ForgeTags),
                needs_digest: matches!(
                    dep.kind,
                    DependencyKind::Action
                        | DependencyKind::ReusableWorkflow
                        | DependencyKind::ContainerImage
                ),
                from_catalog: true,
                checksum: false,
            },
            advisories: if matches!(
                dep.kind,
                DependencyKind::Action | DependencyKind::ReusableWorkflow
            ) {
                Advisories::GithubAction
            } else {
                Advisories::BySource
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        let leaf = crate::roles::leaf(path);
        ([
            ".github/workflows/",
            ".gitea/workflows/",
            ".forgejo/workflows/",
        ]
        .iter()
        .any(|dir| path.starts_with(dir))
            && matches!(leaf.rsplit('.').next(), Some("yml" | "yaml")))
            || matches!(leaf, "action.yml" | "action.yaml")
    }
    fn prepare<'a>(
        &self,
        _scanner: &'a Scanner,
        _files: &'a Files,
        _shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        let inputs = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Skipped>::new()));
        let found = inputs.clone();
        Ok(Prepared {
            also: None,
            extract: Some(Box::new(move |path, text, out| {
                let result = extract(path, text).map(|(dependencies, inputs)| {
                    found.borrow_mut().extend(inputs);
                    dependencies
                });
                file_result(out, path, result);
                Ok(())
            })),
            // A version input a custom extractor reads is tracked after all.
            finish: Some(Box::new(move |out| {
                let tracked: std::collections::BTreeSet<(&str, usize)> = out
                    .dependencies
                    .iter()
                    .map(|dep| (dep.file.as_str(), dep.location.line))
                    .collect();
                let untracked: Vec<_> = inputs
                    .take()
                    .into_iter()
                    .filter(|input| {
                        input
                            .line
                            .is_none_or(|line| !tracked.contains(&(input.file.as_str(), line)))
                    })
                    .collect();
                out.skipped.extend(untracked);
                Ok(())
            })),
        })
    }
}
