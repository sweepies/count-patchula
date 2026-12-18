//! Helm chart dependencies from HTTP and OCI chart repositories, in
//! `Chart.yaml` and in the deprecated `requirements.yaml` beside it, where
//! a chart of `apiVersion: v1` lists them. `file://` charts and repository
//! aliases (`@name`, `alias:`) are local.
use crate::*;
use patchula_config::join_package;

pub(super) fn extract(path: &str, text: &Lines<'_>) -> Result<Vec<Dependency>, String> {
    let locations = text.yaml_locations()?;
    let Some(document) = text.yaml_documents()?.first() else {
        return Ok(Vec::new());
    };
    let Some(dependencies) = document.get("dependencies").and_then(|d| d.as_sequence()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (index, chart) in dependencies.iter().enumerate() {
        let field = |key: &str| chart.get(key).and_then(|v| v.as_str()).map(str::trim);
        let (Some(name), Some(version), Some(repository)) =
            (field("name"), field("version"), field("repository"))
        else {
            continue;
        };
        let Some((package, source)) = package(repository, name) else {
            continue;
        };
        let pointer = format!("/0/dependencies/{index}/version");
        let location = locations
            .get(&pointer)
            .cloned()
            .ok_or_else(|| format!("cannot locate chart version {pointer}"))?;
        out.push(Dependency {
            cooldown: None,
            manager: Manager::Helm,
            file: path.into(),
            location,
            form: EditForm::Scalar(Syntax::Yaml),
            name: name.into(),
            package,
            kind: DependencyKind::Chart,
            current: version.into(),
            resolved: None,
            digest: None,
            source,
            scheme: Scheme::Semver,
            extract: None,
            lockfiles: Vec::new(),
            subpath: None,
            registry: None,
        });
    }
    Ok(out)
}

/// The package a chart `name` from `repository` is looked up as, and its
/// source: none for a `file://` chart or a repository alias.
fn package(repository: &str, name: &str) -> Option<(String, Source)> {
    if let Some(oci) = repository.strip_prefix("oci://") {
        Some((format!("{}/{name}", oci.trim_end_matches('/')), Source::Oci))
    } else if repository.starts_with("https://") || repository.starts_with("http://") {
        Some((
            join_package(repository.trim_end_matches('/'), name),
            Source::Helm,
        ))
    } else {
        None
    }
}

/// What a chart's lock (`Chart.lock` or `requirements.lock`) records: each
/// locked chart's package, as a dependency is looked up, and its version. `None` when the
/// text is not a lock Helm wrote.
pub fn locked(text: &str) -> Option<Vec<(String, String)>> {
    #[derive(serde::Deserialize)]
    struct Lock {
        dependencies: Option<Vec<Locked>>,
    }
    #[derive(serde::Deserialize)]
    struct Locked {
        name: String,
        #[serde(default)]
        repository: String,
        version: String,
    }
    let lock: Lock = serde_yaml_ng::from_str(text).ok()?;
    Some(
        lock.dependencies
            .unwrap_or_default()
            .into_iter()
            .filter_map(|chart| Some((package(&chart.repository, &chart.name)?.0, chart.version)))
            .collect(),
    )
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        Proposing {
            pin: Pin {
                needs_digest: matches!(dep.source, Source::Docker | Source::Oci)
                    && dep.kind == DependencyKind::Chart,
                ..Proposing::BASE.pin
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        matches!(
            crate::roles::leaf(path),
            crate::roles::CHART_YAML | crate::roles::REQUIREMENTS_YAML
        )
    }
    fn prepare<'a>(
        &self,
        _scanner: &'a Scanner,
        files: &'a Files,
        _shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        // A `requirements.yaml` is a chart's only beside its `Chart.yaml`;
        // anywhere else the name is another tool's.
        Ok(Prepared::each(move |path, text, _| {
            match path.strip_suffix("requirements.yaml") {
                Some(dir) if !files.contains_key(&format!("{dir}Chart.yaml")) => Ok(Vec::new()),
                _ => extract(path, text),
            }
        }))
    }
}
