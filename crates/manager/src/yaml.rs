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
}
impl Scan<'_, '_> {
    /// The span of the scalar at `pointer`. The file's locations are parsed
    /// the first time any manager asks for one.
    fn location(&self, pointer: &str) -> Result<Location, String> {
        self.text.yaml_locations()?.get(pointer).cloned().ok_or_else(||format!("cannot locate YAML scalar {pointer}; aliased/template scalars need a concrete value"))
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
    /// `digest_pointer` is the pointer of the sibling field holding the image
    /// digest when the located value is the tag alone.
    fn image(
        &mut self,
        image: &str,
        pointer: &str,
        digest_pointer: Option<String>,
    ) -> Result<(), String> {
        if image.contains(['$', '{']) {
            return Ok(());
        }
        let location = self.location(pointer)?;
        if let Some(dep) = images::dependency(
            self.manager,
            self.path,
            self.text,
            image,
            location,
            Syntax::Yaml,
            digest_pointer,
        ) {
            self.out.push(dep);
        }
        Ok(())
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
        self.out.push(Dependency {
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
            included_by: None,
            registry: None,
        });
        Ok(())
    }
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
                    let image = format!(
                        "{repo}:{tag}{}",
                        get(value, "digest")
                            .filter(|d| !d.is_empty())
                            .map_or(String::new(), |d| format!("@{d}"))
                    );
                    self.image(&image, &tag_pointer, Some(format!("{pointer}/digest")))?;
                }
                for (key, v) in map {
                    let Some(key) = key.as_str() else {
                        continue;
                    };
                    let p = format!("{pointer}/{}", pointer_token(key));
                    if key == "image"
                        && let Some(image) = v.as_str()
                    {
                        self.image(image, &p, None)?;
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
    manager: Manager,
    path: &str,
    text: &Lines<'_>,
    documents: &[Value],
    repos: &BTreeMap<(String, String), (String, bool)>,
    regenerated: bool,
) -> Result<Vec<Dependency>, String> {
    let mut scan = Scan {
        path,
        text,
        manager,
        out: Vec::new(),
    };
    let bundle = flux_bundle::generated(text);
    if manager == Manager::Flux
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
            included_by: None,
            registry: None,
        });
    }
    for (index, doc) in documents.iter().enumerate() {
        let pointer = format!("/{index}");
        let kind = get(doc, "kind").unwrap_or_default();
        match manager {
            Manager::Compose => {
                if let Some(services) = doc.get("services").and_then(Value::as_mapping) {
                    for (name, service) in services {
                        if let Some(image) = get(service, "image") {
                            scan.image(
                                &image,
                                &format!(
                                    "{pointer}/services/{}/image",
                                    name.as_str().unwrap_or("?")
                                ),
                                None,
                            )?;
                        }
                    }
                }
            }
            Manager::Kubernetes => {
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
            Manager::HelmValues => {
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
                            scan.image(image, &format!("{pointer}/data/{key}"), None)?;
                        }
                    }
                }
            }
            Manager::Kustomize => {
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
                            scan.image(
                                &full,
                                &tag_pointer,
                                Some(format!("{pointer}/images/{i}/digest")),
                            )?;
                        } else if let Some(image) = image.as_str() {
                            scan.image(image, &format!("{pointer}/images/{i}"), None)?;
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
            Manager::Flux => {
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
                            EditForm::Image {
                                syntax: Syntax::Yaml,
                                digest_pointer: Some(format!("{pointer}/spec/ref/digest")),
                                insert_digest: is_tag,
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
            _ => {}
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
    Ok(scan.out)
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

/// The YAML documents and Flux repositories the family shares, parsed once
/// for every selected file. The extraction loop hands each file's documents
/// to its [`Lines`], so the other managers reading it as YAML share them too.
pub(crate) struct Docs<'a> {
    pub documents: BTreeMap<&'a str, Vec<Value>>,
    pub repos: BTreeMap<(String, String), (String, bool)>,
    /// Whether a parsed `HelmRelease` resolves its chart through a
    /// `HelmRepository`, which any YAML file in the tree may hold.
    pub releases: bool,
    /// Files whose scalar locations did not parse, already warned about.
    unlocated: std::cell::RefCell<std::collections::BTreeSet<String>>,
}

/// Parse each file a YAML manager selects once, so the five managers share
/// one parse. A file that does not parse (a template such as ERB-rendered
/// YAML) is skipped with a warning scoped to it, so its open updates are
/// never closed as obsolete; to the whole repository when it may have held
/// the `HelmRepository` a release elsewhere resolves through (see
/// [`shares_repositories`]). An unread file is warned about by the
/// extraction loop, as every manager's is.
///
/// Scalar locations, a second parse, are read only for a file the family
/// takes something from (see [`Descriptor::prepare`]), and for one that
/// names a Flux `HelmRepository`, which counts only when it locates. Most
/// YAML files in a repository are no manifest at all.
pub(crate) fn prepare<'a>(
    scanner: &Scanner,
    files: &'a Files,
    warnings: &mut Vec<Warning>,
) -> Docs<'a> {
    let mut documents = BTreeMap::new();
    let mut failed = Vec::new();
    for (path, text) in files.iter().filter(|(path, _)| {
        !LOCKFILES.contains(&crate::roles::leaf(path))
            && MANAGERS.iter().any(|m| scanner.selected(*m, path))
    }) {
        let Ok(text) = text.read() else {
            continue;
        };
        let parsed = docs(text).and_then(|d| {
            if !repositories(&d).is_empty() {
                yaml_locations::parse(&Lines::new(text))?;
            }
            Ok(d)
        });
        match parsed {
            Ok(docs) => {
                documents.insert(path.as_str(), docs);
            }
            Err(e) => failed.push(crate::skipped(path, e)),
        }
    }
    let repos = repositories(documents.values().flatten());
    let releases = documents
        .values()
        .flatten()
        .any(resolves_through_repository);
    for mut warning in failed {
        if let Scope::File { path } = &warning.scope
            && shares_repositories(scanner, path, releases)
        {
            warning.scope = Scope::Repository;
        }
        warnings.push(warning);
    }
    Docs {
        documents,
        repos,
        releases,
        unlocated: Default::default(),
    }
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
    pub(crate) manager: Manager,
}

/// The managers that read Kubernetes-style YAML documents, parsed once for
/// all of them.
pub(crate) const MANAGERS: [Manager; 5] = [
    Manager::Compose,
    Manager::Kubernetes,
    Manager::Kustomize,
    Manager::Flux,
    Manager::HelmValues,
];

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
        match self.manager {
            Manager::Compose => {
                (leaf.starts_with("docker-compose") || leaf.starts_with("compose"))
                    && (leaf.ends_with(".yml") || leaf.ends_with(".yaml"))
            }
            Manager::Kubernetes | Manager::Flux => {
                leaf.ends_with(".yaml") || leaf.ends_with(".yml")
            }
            Manager::Kustomize => matches!(
                leaf,
                "kustomization.yaml" | "kustomization.yml" | "Kustomization"
            ),
            Manager::HelmValues => {
                (leaf.starts_with("values")
                    || leaf.ends_with("values.yaml")
                    || leaf.ends_with("values.yml"))
                    && (leaf.ends_with(".yaml") || leaf.ends_with(".yml"))
            }
            _ => false,
        }
    }
    fn prepare<'a>(
        &self,
        scanner: &'a Scanner,
        _files: &'a Files,
        shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        let yaml = shared.yaml.as_ref().expect("YAML documents prepared");
        let manager = self.manager;
        Ok(Prepared {
            extract: Some(Box::new(move |path, text, out| {
                let Some(documents) = yaml.documents.get(path) else {
                    return Ok(());
                };
                let regenerated = scanner.selected(Manager::Flux, path);
                let result = extract(manager, path, text, documents, &yaml.repos, regenerated);
                // A file the family takes nothing from is never located. One
                // it takes from, or fails on, must locate, or the whole file
                // is skipped for every manager of the family, warned once.
                if !matches!(&result, Ok(dependencies) if dependencies.is_empty())
                    && let Err(e) = text.yaml_locations()
                {
                    if yaml.unlocated.borrow_mut().insert(path.to_owned()) {
                        out.warnings.push(crate::skipped(path, e));
                    }
                    return Ok(());
                }
                file_result(out, path, result);
                Ok(())
            })),
            finish: None,
        })
    }
}
