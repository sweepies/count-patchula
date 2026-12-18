use crate::*;
use patchula_config::join_package;
use serde_yaml_ng::Value;

/// A string field: kinds, names, URLs. Versions and tags are read with
/// [`Scan::version`], which keeps a plain number's text.
fn get(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}
pub(super) fn docs(text: &str) -> Result<Vec<Value>, String> {
    serde_yaml_ng::Deserializer::from_str(text)
        .map(|doc| Value::deserialize(doc).map_err(|e| e.to_string()))
        .collect()
}
/// The node at `pointer`, whose first token is the document's index.
pub(super) fn at<'v>(docs: &'v [Value], pointer: &str) -> Option<&'v Value> {
    let mut tokens = pointer
        .split('/')
        .skip(1)
        .map(|token| token.replace("~1", "/").replace("~0", "~"));
    let mut node = docs.get(tokens.next()?.parse::<usize>().ok()?)?;
    for token in tokens {
        node = match node {
            Value::Mapping(map) => map.get(token.as_str())?,
            Value::Sequence(items) => items.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(node)
}

/// Flux references use namespace/name, not globally ambiguous repository names.
pub(super) fn repositories<'v>(
    docs: impl IntoIterator<Item = &'v Value>,
) -> BTreeMap<(String, String), (String, bool)> {
    let mut out = BTreeMap::new();
    for doc in docs {
        if get(doc, "kind").as_deref() == Some("HelmRepository")
            && let Some(spec) = doc.get("spec")
            && let Some(url) = get(spec, "url")
        {
            let metadata = &doc["metadata"];
            if let Some(name) = get(metadata, "name") {
                out.insert(
                    (get(metadata, "namespace").unwrap_or_default(), name),
                    (url, get(spec, "type").as_deref() == Some("oci")),
                );
            }
        }
    }
    out
}
pub(super) struct Scan<'a, 'b> {
    path: &'a str,
    text: &'a Lines<'b>,
    manager: Manager,
    out: Vec<Dependency>,
    /// The index in `out` of the dependency recorded at each located
    /// scalar, by its start: a scalar several aliases reach is one
    /// dependency, at its anchor.
    seen: BTreeMap<usize, usize>,
    /// Anchored scalars whose aliases cannot share one update, by start,
    /// with the reason.
    conflicts: BTreeMap<usize, &'static str>,
    /// Scalars left alone for a reason of their own, such as the image of a
    /// Compose service that builds it.
    skipped: Vec<Skipped>,
}
/// Why an anchored version that aliases use for different packages is not
/// updated.
const SHARED: &str = "the value is shared through a YAML anchor whose aliases use it for different packages, so no one update suits every use; give each package its own value";
/// Why an anchored tag that images with digests of their own share is not
/// updated: moving it would leave every digest but one behind.
const SHARED_DIGEST: &str = "the tag is shared through a YAML anchor by images whose digests are kept apart, so moving it would leave a digest behind that no longer matches it; give each image its own tag";
/// Why the image of a Compose service with `build` is not looked up: Compose
/// builds it and tags it with that name, so the name usually names nothing
/// on a registry.
const BUILT_LOCALLY: &str = "the service builds this image locally (`build`), so its name is the tag Compose gives the build, not an image to pull";
/// Whether a Compose service builds its image: `build` is a context path or
/// a build definition (the Compose specification's two forms). An empty or
/// null `build` builds nothing, as Renovate reads it.
fn built_locally(service: &Value) -> bool {
    match service.get("build") {
        Some(Value::String(context)) => !context.is_empty(),
        Some(Value::Mapping(_)) => true,
        _ => false,
    }
}
/// Why a Helm values image is not updated when its tag holds a digest and
/// so does a `digest` key beside it.
const TWO_DIGESTS: &str = "the image has a digest after its tag and another in the `digest` key beside it, so it is unclear which one the chart reads; keep one of them";
impl Scan<'_, '_> {
    /// The span of the scalar at `pointer`, at its anchor when an alias
    /// reaches it. The file's locations are parsed the first time any
    /// manager asks for one.
    fn location(&self, pointer: &str) -> Result<Location, String> {
        let (locations, aliases) = self.text.yaml_aliased()?;
        locations
            .get(&aliases.resolve(pointer))
            .cloned()
            .ok_or_else(|| {
                format!(
                    "cannot locate YAML scalar {pointer}; template scalars need a concrete value"
                )
            })
    }
    /// The pointer a value at `pointer` is written at, through any alias.
    fn resolved(&self, pointer: &str) -> Result<String, String> {
        Ok(self.text.yaml_aliased()?.1.resolve(pointer))
    }
    /// Records `dep` once per located scalar: again through another alias
    /// for the same package, pinned the same way, it is the same
    /// dependency; otherwise the anchor has no one update and neither is
    /// recorded.
    fn push(&mut self, dep: Dependency) {
        let start = dep.location.start;
        let Some(&index) = self.seen.get(&start) else {
            self.seen.insert(start, self.out.len());
            self.out.push(dep);
            return;
        };
        let kept = &self.out[index];
        // Where each use keeps its digest: one written apart from the tag
        // would move for one use and stay behind for the other.
        let field = |dep: &Dependency| match &dep.form {
            EditForm::Image { digest, .. } => Some(digest.clone()),
            _ => None,
        };
        if (kept.source, &kept.package, &kept.current) != (dep.source, &dep.package, &dep.current) {
            self.conflicts.insert(start, SHARED);
        } else if kept.digest != dep.digest || field(kept) != field(&dep) {
            // Moving the tag would move one digest and leave the other.
            self.conflicts.entry(start).or_insert(SHARED_DIGEST);
        }
    }
    /// Records `value`, the scalar at `pointer`, as left alone for `reason`.
    fn skip(&mut self, value: &str, pointer: &str, reason: &str) {
        self.skipped.push(Skipped {
            manager: self.manager,
            file: self.path.into(),
            line: self.location(pointer).ok().map(|location| location.line),
            value: value.into(),
            reason: reason.into(),
        });
    }
    /// The start of the scalar at `pointer` when a dependency was recorded
    /// there.
    fn seen_at(&self, pointer: &str) -> Option<usize> {
        let start = self.location(pointer).ok()?.start;
        self.seen.contains_key(&start).then_some(start)
    }
    /// The dependencies found, and the scalars left alone with the reason,
    /// such as an anchor whose aliases name different packages.
    fn finish(mut self) -> (Vec<Dependency>, Vec<Skipped>) {
        let mut skipped = std::mem::take(&mut self.skipped);
        let (path, text, manager) = (self.path, self.text, self.manager);
        let conflicts = std::mem::take(&mut self.conflicts);
        self.out.retain(|dep| {
            let Some(reason) = conflicts.get(&dep.location.start) else {
                return true;
            };
            skipped.push(Skipped {
                manager,
                file: path.into(),
                line: Some(dep.location.line),
                value: text[dep.location.start..dep.location.end].into(),
                reason: (*reason).into(),
            });
            false
        });
        (self.out, skipped)
    }
    /// A version or tag at `pointer`, as the tool reading it sees it. These
    /// fields are strings to kustomize, Flux and Helm's image templates, so a
    /// plain number is its text as written: `1.10`, not the float 1.1.
    fn version(&self, value: &Value, pointer: &str) -> Result<Option<String>, String> {
        if value.is_number() {
            let location = self.location(pointer)?;
            return Ok(Some(self.text[location.start..location.end].to_owned()));
        }
        Ok(value.as_str().map(str::to_owned))
    }
    /// The image `image` at `pointer`, whose digest is written as `digest`
    /// says.
    fn image(&mut self, image: &str, pointer: &str, digest: DigestField) -> Result<(), String> {
        if image.contains(['$', '{']) {
            return Ok(());
        }
        let location = self.location(pointer)?;
        let digest = self.resolve_field(digest)?;
        if let Some(dep) = images::dependency(
            self.manager,
            self.path,
            self.text,
            image,
            location,
            Syntax::Yaml,
            digest,
        ) {
            self.push(dep);
        }
        Ok(())
    }
    /// `field` with its sibling field's pointer at the place it is written,
    /// through any alias.
    fn resolve_field(&self, field: DigestField) -> Result<DigestField, String> {
        Ok(match field {
            DigestField::Existing(pointer) => DigestField::Existing(self.resolved(&pointer)?),
            DigestField::Insert(pointer) => DigestField::Insert(self.resolved(&pointer)?),
            field => field,
        })
    }
    fn chart(
        &mut self,
        name: &str,
        package: String,
        source: Source,
        version: &Value,
        pointer: &str,
    ) -> Result<(), String> {
        self.chart_with(
            name,
            package,
            source,
            version,
            pointer,
            EditForm::Scalar(Syntax::Yaml),
            None,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn chart_with(
        &mut self,
        name: &str,
        package: String,
        source: Source,
        version: &Value,
        pointer: &str,
        form: EditForm,
        digest: Option<String>,
    ) -> Result<(), String> {
        let Some(current) = self.version(version, pointer)? else {
            return Ok(());
        };
        let location = self.location(pointer)?;
        let form = match form {
            EditForm::Image {
                syntax,
                digest,
                comment,
            } => EditForm::Image {
                syntax,
                digest: self.resolve_field(digest)?,
                comment,
            },
            form => form,
        };
        self.push(Dependency {
            cooldown: None,
            manager: self.manager,
            file: self.path.into(),
            location,
            form,
            name: name.into(),
            package,
            kind: DependencyKind::Chart,
            current,
            resolved: None,
            digest,
            source,
            scheme: Scheme::Semver,
            extract: None,
            lockfiles: Vec::new(),
            subpath: None,
            registry: None,
        });
        Ok(())
    }
    /// The images under `value` at `pointer`: `image` strings, and, in Helm
    /// values (`values`), `repository`/`tag` maps.
    fn images(&mut self, value: &Value, pointer: &str, values: bool) -> Result<(), String> {
        match value {
            Value::Mapping(map) => {
                let tag_pointer = format!("{pointer}/tag");
                let repo = get(value, "repository").filter(|_| values);
                let tag = match value.get("tag").filter(|_| repo.is_some()) {
                    Some(tag) => self.version(tag, &tag_pointer)?,
                    None => None,
                };
                if let (Some(repo), Some(tag)) = (repo, tag) {
                    let repo = get(value, "registry")
                        .filter(|r| !r.is_empty())
                        .map_or(repo.clone(), |r| format!("{r}/{repo}"));
                    let digest = get(value, "digest").filter(|d| !d.is_empty());
                    if tag.contains('@') && digest.is_some() {
                        // Two digests: the image is skipped with the reason.
                        self.image(&format!("{repo}:{tag}"), &tag_pointer, DigestField::Tag)?;
                        if let Some(start) = self.seen_at(&tag_pointer) {
                            self.conflicts.insert(start, TWO_DIGESTS);
                        }
                    } else if value.get("digest").is_some() && !tag.contains('@') {
                        // A digest key the map has is filled or replaced,
                        // empty or not.
                        let image = format!(
                            "{repo}:{tag}{}",
                            digest.map_or(String::new(), |d| format!("@{d}"))
                        );
                        let field = DigestField::Existing(format!("{pointer}/digest"));
                        self.image(&image, &tag_pointer, field)?;
                    } else {
                        // Without one, the digest goes after the tag, where
                        // a pinned tag already holds it.
                        self.image(&format!("{repo}:{tag}"), &tag_pointer, DigestField::Tag)?;
                    }
                }
                for (key, v) in map {
                    let Some(key) = key.as_str() else {
                        continue;
                    };
                    let p = format!("{pointer}/{}", pointer_token(key));
                    if key == "image"
                        && let Some(image) = v.as_str()
                    {
                        self.image(image, &p, DigestField::Reference)?;
                    } else {
                        self.images(v, &p, values)?;
                    }
                }
            }
            Value::Sequence(items) => {
                for (i, v) in items.iter().enumerate() {
                    self.images(v, &format!("{pointer}/{i}"), values)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
pub(super) fn extract(
    member: Member,
    path: &str,
    text: &Lines<'_>,
    documents: &[Value],
    repos: &BTreeMap<(String, String), (String, bool)>,
    regenerated: bool,
) -> Result<(Vec<Dependency>, Vec<Skipped>), String> {
    let manager = member.manager();
    let mut scan = Scan {
        path,
        text,
        manager,
        out: Vec::new(),
        seen: BTreeMap::new(),
        conflicts: BTreeMap::new(),
        skipped: Vec::new(),
    };
    let bundle = flux_bundle::generated(text);
    if member == Member::Flux
        && bundle
        && let Some(version) = flux_bundle::version_span(text)
    {
        // The release a generated bundle is regenerated from, whole.
        scan.out.push(Dependency {
            cooldown: None,
            manager,
            file: path.into(),
            location: Location::new(text, version.start, version.end, FLUX_VERSION.into()),
            form: EditForm::Scalar(Syntax::Yaml),
            name: flux_bundle::PACKAGE.into(),
            package: flux_bundle::PACKAGE.into(),
            kind: DependencyKind::Toolchain,
            current: text[version.clone()].into(),
            resolved: Some(text[version].into()),
            digest: None,
            source: Source::GithubReleases,
            scheme: Scheme::Loose,
            extract: None,
            lockfiles: Vec::new(),
            subpath: None,
            registry: None,
        });
    }
    for (index, doc) in documents.iter().enumerate() {
        let pointer = format!("/{index}");
        let kind = get(doc, "kind").unwrap_or_default();
        match member {
            Member::Compose => {
                if let Some(services) = doc.get("services").and_then(Value::as_mapping) {
                    for (name, service) in services {
                        if let Some(image) = get(service, "image") {
                            let image_pointer = format!(
                                "{pointer}/services/{}/image",
                                name.as_str().unwrap_or("?")
                            );
                            if built_locally(service) {
                                scan.skip(&image, &image_pointer, BUILT_LOCALLY);
                            } else {
                                scan.image(&image, &image_pointer, DigestField::Reference)?;
                            }
                        }
                    }
                }
            }
            Member::Kubernetes => {
                if !kind.is_empty()
                    && !matches!(
                        kind.as_str(),
                        "ConfigMap"
                            | "Secret"
                            | "HelmRelease"
                            | "HelmRepository"
                            | "OCIRepository"
                            | "Kustomization"
                    )
                {
                    if let Some(spec) = doc.get("spec") {
                        scan.images(spec, &format!("{pointer}/spec"), false)?;
                    }
                    if let Some(items) = doc.get("items") {
                        scan.images(items, &format!("{pointer}/items"), false)?;
                    }
                }
            }
            Member::HelmValues => {
                if kind.is_empty() && doc.get("services").is_none() && doc.get("jobs").is_none() {
                    scan.images(doc, &pointer, true)?;
                }
                // Environment-backed controller images are concrete config
                // values, even though they are not pod container nodes.
                if kind == "ConfigMap"
                    && let Some(data) = doc.get("data").and_then(Value::as_mapping)
                {
                    for (key, value) in data {
                        if let (Some(key), Some(image)) = (key.as_str(), value.as_str())
                            && key.ends_with("_IMAGE")
                            && image.contains([':', '@'])
                        {
                            scan.image(
                                image,
                                &format!("{pointer}/data/{key}"),
                                DigestField::Reference,
                            )?;
                        }
                    }
                }
            }
            Member::Kustomize => {
                if let Some(items) = doc.get("images").and_then(Value::as_sequence) {
                    for (i, image) in items.iter().enumerate() {
                        let name = get(image, "newName").or_else(|| get(image, "name"));
                        let tag_pointer = format!("{pointer}/images/{i}/newTag");
                        let tag = match image.get("newTag").filter(|_| name.is_some()) {
                            Some(tag) => scan.version(tag, &tag_pointer)?,
                            None => None,
                        };
                        if let (Some(name), Some(tag)) = (name, tag) {
                            let full = format!(
                                "{name}:{tag}{}",
                                get(image, "digest").map_or(String::new(), |d| format!("@{d}"))
                            );
                            // `digest` is kustomize's own field, which it
                            // always reads.
                            let digest = format!("{pointer}/images/{i}/digest");
                            scan.image(
                                &full,
                                &tag_pointer,
                                if image.get("digest").is_some() {
                                    DigestField::Existing(digest)
                                } else {
                                    DigestField::Insert(digest)
                                },
                            )?;
                        } else if let Some(image) = image.as_str() {
                            scan.image(
                                image,
                                &format!("{pointer}/images/{i}"),
                                DigestField::Reference,
                            )?;
                        }
                    }
                }
                if let Some(charts) = doc.get("helmCharts").and_then(Value::as_sequence) {
                    for (i, chart) in charts.iter().enumerate() {
                        if let (Some(name), Some(repo), Some(version)) =
                            (get(chart, "name"), get(chart, "repo"), chart.get("version"))
                        {
                            scan.chart(
                                &name,
                                if repo.starts_with("oci://") {
                                    format!(
                                        "{}/{name}",
                                        repo.trim_start_matches("oci://").trim_end_matches('/')
                                    )
                                } else {
                                    join_package(&repo, &name)
                                },
                                if repo.starts_with("oci://") {
                                    Source::Oci
                                } else {
                                    Source::Helm
                                },
                                version,
                                &format!("{pointer}/helmCharts/{i}/version"),
                            )?;
                        }
                    }
                }
            }
            Member::Flux => {
                if kind == "OCIRepository" {
                    if let Some(url) = doc.get("spec").and_then(|v| get(v, "url"))
                        && let Some(reference) = doc.get("spec").and_then(|v| v.get("ref"))
                        && let Some(tag) = reference.get("tag").or_else(|| reference.get("semver"))
                    {
                        let is_tag = reference.get("tag").is_some();
                        let key = if is_tag { "tag" } else { "semver" };
                        let name = get(&doc["metadata"], "name").unwrap_or_else(|| url.clone());
                        let digest = get(reference, "digest").filter(|d| !d.is_empty());
                        let form = if is_tag || digest.is_some() {
                            let field = format!("{pointer}/spec/ref/digest");
                            EditForm::Image {
                                syntax: Syntax::Yaml,
                                digest: if is_tag {
                                    DigestField::Insert(field)
                                } else {
                                    DigestField::Existing(field)
                                },
                                comment: false,
                            }
                        } else {
                            EditForm::Scalar(Syntax::Yaml)
                        };
                        scan.chart_with(
                            &name,
                            url.trim_start_matches("oci://").into(),
                            Source::Oci,
                            tag,
                            &format!("{pointer}/spec/ref/{key}"),
                            form,
                            digest,
                        )?;
                    }
                } else if kind == "HelmRelease"
                    && let Some(spec) = doc
                        .get("spec")
                        .and_then(|v| v.get("chart"))
                        .and_then(|v| v.get("spec"))
                    && let (Some(name), Some(version), Some(source)) = (
                        get(spec, "chart"),
                        spec.get("version"),
                        spec.get("sourceRef"),
                    )
                {
                    let namespace = get(source, "namespace")
                        .or_else(|| get(&doc["metadata"], "namespace"))
                        .unwrap_or_default();
                    let repository = get(source, "name").and_then(|n| repos.get(&(namespace, n)));
                    if let Some((url, oci)) = repository {
                        let package = if *oci {
                            format!(
                                "{}/{}",
                                url.trim_start_matches("oci://").trim_end_matches('/'),
                                name
                            )
                        } else {
                            join_package(url, &name)
                        };
                        scan.chart(
                            &name,
                            package,
                            if *oci { Source::Oci } else { Source::Helm },
                            version,
                            &format!("{pointer}/spec/chart/spec/version"),
                        )?;
                    }
                }
                // chartRef releases keep the chart version in OCIRepository,
                // but still own image values here.
                if kind == "HelmRelease"
                    && let Some(values) = doc.get("spec").and_then(|v| v.get("values"))
                {
                    scan.images(values, &format!("{pointer}/spec/values"), true)?;
                }
            }
        }
    }
    // Only a bundle whose release `flux` extracts above is regenerated.
    let regenerated = regenerated && flux_bundle::version_span(text).is_some();
    if bundle {
        // Everything else in a bundle belongs to its Flux release, whichever
        // manager reads it: the controller images move only with the bundle,
        // and never on their own even when `flux` doesn't regenerate it.
        for dep in &mut scan.out {
            if !is_flux_version(dep)
                && let Some(syntax) = dep.form.syntax()
            {
                dep.form = EditForm::Generated {
                    syntax,
                    regenerated,
                };
            }
        }
    }
    Ok(scan.finish())
}

/// The pointer of a generated bundle's `# Flux Version:` header.
const FLUX_VERSION: &str = "/flux-version";

/// Whether `dep` is a generated bundle's Flux release, which the bundle's
/// regeneration moves.
fn is_flux_version(dep: &Dependency) -> bool {
    dep.manager == Manager::Flux && dep.location.pointer == FLUX_VERSION
}

/// Whether `path`, which the family cannot read, may have held a Flux
/// `HelmRepository` that a `HelmRelease` anywhere in the tree resolves its
/// chart through (`releases`): without it the release's chart silently
/// drops out of extraction, so every release is uncertain, not just the
/// file's own.
pub(crate) fn shares_repositories(scanner: &Scanner, path: &str, releases: bool) -> bool {
    releases
        && !LOCKFILES.contains(&crate::roles::leaf(path))
        && scanner.selected(Manager::Flux, path)
}

/// YAML lockfiles, which Kubernetes and Flux select by extension but which
/// are never manifests: often megabytes, and read by their own ecosystems.
const LOCKFILES: &[&str] = &["pnpm-lock.yaml", "aube-lock.yaml"];

/// What the family shares across files: the Flux repositories a
/// `HelmRelease` anywhere in the tree resolves its chart through. Each
/// file's documents are parsed by its [`Lines`] in the extraction loop,
/// shared by every manager reading it as YAML and dropped with it, so only
/// one file's documents are held at a time.
pub(crate) struct Family {
    pub repos: BTreeMap<(String, String), (String, bool)>,
    /// Whether a parsed `HelmRelease` resolves its chart through a
    /// `HelmRepository`, which any YAML file in the tree may hold.
    pub releases: bool,
    /// Files skipped for every manager of the family, already warned
    /// about: they did not parse, or their scalar locations did not.
    skipped: std::cell::RefCell<std::collections::BTreeSet<String>>,
}

/// Whether the family reads `path`: a YAML manager selects it and it is
/// no lockfile.
fn family(scanner: &Scanner, path: &str) -> bool {
    !LOCKFILES.contains(&crate::roles::leaf(path))
        && Member::ALL
            .iter()
            .any(|member| scanner.selected(member.manager(), path))
}

/// Whether `text` may declare a `HelmRepository`, or a `HelmRelease` while
/// `releases` is unsettled. A document of either kind spells the kind out,
/// unless a double-quoted scalar writes it with an escape, which takes a
/// backslash.
fn may_declare(text: &str, releases: bool) -> bool {
    text.contains("HelmRepository")
        || (!releases && text.contains("HelmRelease"))
        || text.contains('\\')
}

/// Gather the Flux repositories and whether any release resolves through
/// one, parsing only the files that may declare either; each file's
/// documents are dropped once read. A file that does not parse (a template
/// such as ERB-rendered YAML) is skipped with a warning scoped to it, so
/// its open updates are never closed as obsolete; to the whole repository
/// when it may have held the `HelmRepository` a release elsewhere resolves
/// through (see [`shares_repositories`]). The extraction loop warns about
/// the other files the same way when their own parse fails, and about an
/// unread file, as every manager's is.
///
/// Scalar locations, a second parse, are read only for a file the family
/// takes something from (see [`Descriptor::prepare`]), and for one that
/// names a Flux `HelmRepository`, which counts only when it locates. Most
/// YAML files in a repository are no manifest at all.
pub(crate) fn prepare(scanner: &Scanner, files: &Files, warnings: &mut Vec<Warning>) -> Family {
    let mut repos = BTreeMap::new();
    let mut releases = false;
    let mut failed = Vec::new();
    for (path, text) in files.iter().filter(|(path, _)| family(scanner, path)) {
        let Ok(text) = text.read() else {
            continue;
        };
        if !may_declare(text, releases) {
            continue;
        }
        let parsed = docs(text).and_then(|d| {
            let found = repositories(&d);
            if !found.is_empty() {
                yaml_locations::parse(&Lines::new(text))?;
            }
            Ok((found, d.iter().any(resolves_through_repository)))
        });
        match parsed {
            Ok((found, resolves)) => {
                repos.extend(found);
                releases |= resolves;
            }
            Err(e) => failed.push((path.clone(), e)),
        }
    }
    let mut skipped = std::collections::BTreeSet::new();
    for (path, e) in failed {
        warnings.push(skip_warning(scanner, &path, e, releases));
        skipped.insert(path);
    }
    Family {
        repos,
        releases,
        skipped: skipped.into(),
    }
}

/// The warning that skips `path` for the family because it does not
/// parse: scoped to the repository when it may have held a
/// `HelmRepository` a release resolves through.
fn skip_warning(scanner: &Scanner, path: &str, why: String, releases: bool) -> Warning {
    let mut warning = crate::skipped(path, why);
    if shares_repositories(scanner, path, releases) {
        warning.scope = Scope::Repository;
    }
    warning
}

/// Whether `doc` is a `HelmRelease` whose chart comes through a
/// `sourceRef`, which [`repositories`] resolves.
fn resolves_through_repository(doc: &Value) -> bool {
    get(doc, "kind").as_deref() == Some("HelmRelease")
        && doc
            .get("spec")
            .and_then(|v| v.get("chart"))
            .and_then(|v| v.get("spec"))
            .and_then(|v| v.get("sourceRef"))
            .is_some()
}

/// One of the YAML family: compose files, Kubernetes manifests, kustomize,
/// Flux and Helm values share the parsed documents.
pub(crate) struct Descriptor {
    pub(crate) member: Member,
}

/// The managers that read Kubernetes-style YAML documents, parsed once for
/// all of them. A match over the family is exhaustive over these alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Member {
    Compose,
    Kubernetes,
    Kustomize,
    Flux,
    HelmValues,
}

impl Member {
    pub(crate) const ALL: [Self; 5] = [
        Self::Compose,
        Self::Kubernetes,
        Self::Kustomize,
        Self::Flux,
        Self::HelmValues,
    ];

    pub(crate) const fn manager(self) -> Manager {
        match self {
            Self::Compose => Manager::Compose,
            Self::Kubernetes => Manager::Kubernetes,
            Self::Kustomize => Manager::Kustomize,
            Self::Flux => Manager::Flux,
            Self::HelmValues => Manager::HelmValues,
        }
    }
}

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        Proposing {
            pin: Pin {
                needs_digest: matches!(dep.source, Source::Docker | Source::Oci)
                    && matches!(
                        dep.kind,
                        DependencyKind::ContainerImage | DependencyKind::Chart
                    ),
                ..Proposing::BASE.pin
            },
            edits: if let EditForm::Generated { regenerated, .. } = dep.form {
                Edits::ReportOnly(if regenerated {
                    flux_bundle::BUNDLED
                } else {
                    flux_bundle::UNREGENERATED
                })
            } else if is_flux_version(dep) {
                // `flux install --export` rewrites the whole bundle.
                Edits::Regenerate
            } else {
                Edits::Manifest
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        let leaf = crate::roles::leaf(path);
        match self.member {
            Member::Compose => {
                (leaf.starts_with("docker-compose") || leaf.starts_with("compose"))
                    && (leaf.ends_with(".yml") || leaf.ends_with(".yaml"))
            }
            Member::Kubernetes | Member::Flux => leaf.ends_with(".yaml") || leaf.ends_with(".yml"),
            Member::Kustomize => matches!(
                leaf,
                "kustomization.yaml" | "kustomization.yml" | "Kustomization"
            ),
            Member::HelmValues => {
                (leaf.starts_with("values")
                    || leaf.ends_with("values.yaml")
                    || leaf.ends_with("values.yml"))
                    && (leaf.ends_with(".yaml") || leaf.ends_with(".yml"))
            }
        }
    }
    fn prepare<'a>(
        &self,
        scanner: &'a Scanner,
        _files: &'a Files,
        shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        let yaml = shared.yaml.as_ref().expect("YAML family prepared");
        let member = self.member;
        Ok(Prepared {
            also: None,
            extract: Some(Box::new(move |path, text, out| {
                if LOCKFILES.contains(&crate::roles::leaf(path))
                    || yaml.skipped.borrow().contains(path)
                {
                    return Ok(());
                }
                let documents = match text.yaml_documents() {
                    Ok(documents) => documents,
                    Err(e) => {
                        yaml.skipped.borrow_mut().insert(path.to_owned());
                        out.warnings
                            .push(skip_warning(scanner, path, e, yaml.releases));
                        return Ok(());
                    }
                };
                let regenerated = scanner.selected(Manager::Flux, path);
                let result = extract(member, path, text, documents, &yaml.repos, regenerated).map(
                    |(dependencies, skipped)| {
                        out.skipped.extend(skipped);
                        dependencies
                    },
                );
                // A file the family takes nothing from is never located. One
                // it takes from, or fails on, must locate, or the whole file
                // is skipped for every manager of the family, warned once.
                if !matches!(&result, Ok(dependencies) if dependencies.is_empty())
                    && let Err(e) = text.yaml_locations()
                {
                    yaml.skipped.borrow_mut().insert(path.to_owned());
                    out.warnings.push(crate::skipped(path, e));
                    return Ok(());
                }
                file_result(out, path, result);
                Ok(())
            })),
            finish: None,
        })
    }
}
