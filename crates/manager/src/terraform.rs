//! Terraform: `required_version`, `required_providers` and registry module
//! versions, with providers resolved from `.terraform.lock.hcl`.
//!
//! A provider source or module address that names a host other than the
//! public registry (`app.terraform.io/acme/aws`) is looked up in that host's
//! registry, as Terraform finds it through the host's service discovery.
use crate::*;
use hcl_edit::{
    Span,
    expr::{Expression, Object},
    structure::Body,
};

pub(super) fn documents(files: &Files) -> Result<BTreeMap<&str, Body>, String> {
    files
        .iter()
        .filter(|(p, _)| p.ends_with(".tf") || p.ends_with(".terraform.lock.hcl"))
        .map(|(p, t)| {
            Ok((
                p.as_str(),
                t.read()
                    .map_err(|_| format!("{p}: the Count could not read it"))?
                    .parse()
                    .map_err(|e: hcl_edit::parser::Error| format!("{p}: {e}"))?,
            ))
        })
        .collect()
}
pub(super) fn extract(
    path: &str,
    text: &Lines<'_>,
    files: &BTreeMap<&str, Body>,
) -> Result<Vec<Dependency>, String> {
    let body = files.get(path).expect("selected HCL parsed once");
    let mut out = Vec::new();
    if path.ends_with(".terraform.lock.hcl") {
        return Ok(out);
    }
    for terraform in body.get_blocks("terraform") {
        if let Some(version) = terraform.body.get_attribute("required_version")
            && let Some(dep) = add(
                path,
                text,
                "hashicorp/terraform",
                "hashicorp/terraform",
                &version.value,
                DependencyKind::Toolchain,
                &mut out,
            )
        {
            dep.source = Source::GithubReleases;
            dep.extract = Some("^v?(?<version>.*)$".into());
        }
        for providers in terraform.body.get_blocks("required_providers") {
            for attribute in providers.body.attributes() {
                let name = attribute.key.as_str();
                if let Some(object) = attribute.value.as_object() {
                    let package = field(object, "source")
                        .and_then(Expression::as_str)
                        .map_or_else(|| format!("hashicorp/{name}"), str::to_owned);
                    if let Some(version) = field(object, "version")
                        && let Some(dep) = add(
                            path,
                            text,
                            name,
                            &package,
                            version,
                            DependencyKind::Provider,
                            &mut out,
                        )
                    {
                        let (registry, package) = provider_address(&package);
                        dep.registry = registry;
                        dep.package = package;
                    }
                } else if attribute.value.as_str().is_some() {
                    add(
                        path,
                        text,
                        name,
                        &format!("hashicorp/{name}"),
                        &attribute.value,
                        DependencyKind::Provider,
                        &mut out,
                    );
                }
            }
        }
    }
    for module in body.get_blocks("module") {
        let source = module
            .body
            .get_attribute("source")
            .and_then(|a| a.value.as_str());
        let version = module.body.get_attribute("version");
        if let (Some(source), Some(version)) = (source, version)
            && let Some((registry, package)) = module_address(source)
        {
            let name = module.labels.first().map(|v| v.as_str()).unwrap_or(source);
            if let Some(dep) = add(
                path,
                text,
                name,
                source,
                &version.value,
                DependencyKind::Module,
                &mut out,
            ) {
                dep.registry = registry;
                dep.package = package;
            }
        }
    }
    let base = path.rsplit_once('/').map_or("", |(p, _)| p);
    let lock_path = if base.is_empty() {
        ".terraform.lock.hcl".into()
    } else {
        format!("{base}/.terraform.lock.hcl")
    };
    if let Some(lock) = files.get(lock_path.as_str()) {
        for provider in lock.get_blocks("provider") {
            let Some(address) = provider
                .labels
                .first()
                .map(|v| provider_address(v.as_str()))
            else {
                continue;
            };
            let Some(version) = provider
                .body
                .get_attribute("version")
                .and_then(|a| a.value.as_str())
            else {
                continue;
            };
            for dep in &mut out {
                if dep.kind == DependencyKind::Provider
                    && (&dep.registry, &dep.package) == (&address.0, &address.1)
                {
                    dep.resolved = Some(version.into());
                }
            }
        }
    }
    Ok(out)
}
fn field<'a>(object: &'a Object, name: &str) -> Option<&'a Expression> {
    object.iter().find_map(|(key, value)| {
        let key = key
            .as_ident()
            .map(|v| v.as_str())
            .or_else(|| key.as_expr().and_then(Expression::as_str));
        (key == Some(name)).then_some(value.expr())
    })
}
fn add<'a>(
    path: &str,
    text: &Lines<'_>,
    name: &str,
    package: &str,
    version: &Expression,
    kind: DependencyKind,
    out: &'a mut Vec<Dependency>,
) -> Option<&'a mut Dependency> {
    let (Some(current), Some(span)) = (version.as_str(), version.span()) else {
        return None;
    };
    out.push(Dependency {
        cooldown: None,
        manager: Manager::Terraform,
        file: path.into(),
        location: Location::new(
            text,
            span.start,
            span.end,
            format!("/{}/{name}/version", kind.as_str()),
        ),
        form: EditForm::Scalar(Syntax::Json),
        name: name.into(),
        package: package.into(),
        kind,
        current: current.into(),
        resolved: None,
        digest: None,
        source: Source::Terraform,
        scheme: Scheme::Hashicorp,
        extract: None,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
    });
    out.last_mut()
}

/// The registry hosts whose providers and modules are the public ones.
const PUBLIC_HOSTS: [&str; 2] = ["registry.terraform.io", "registry.opentofu.org"];

/// The registry a provider or module address's host names, and its address
/// on that registry: none for the public registry. A host Terraform would
/// read differently from the Count (anything but a plain lowercase-able
/// ASCII name with an optional port) is kept as written, so its lookup
/// fails.
fn hosted(host: &str, rest: &str) -> (Option<Registry>, String) {
    let host = host.to_ascii_lowercase();
    if PUBLIC_HOSTS.contains(&host.as_str()) {
        return (None, rest.to_owned());
    }
    let (name, port) = host.split_once(':').unwrap_or((&host, ""));
    let plain = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        && !name.starts_with(['-', '.'])
        && port.bytes().all(|b| b.is_ascii_digit());
    let registry = if plain {
        format!("https://{host}")
    } else {
        patchula_mise::redacted(&host)
    };
    (Some(Registry::Named(registry)), rest.to_owned())
}

/// A provider source address, `[host/]namespace/type`, as its registry and
/// its address there.
fn provider_address(source: &str) -> (Option<Registry>, String) {
    match source.splitn(3, '/').collect::<Vec<_>>().as_slice() {
        [host, namespace, kind] => hosted(host, &format!("{namespace}/{kind}")),
        _ => (None, source.to_owned()),
    }
}

/// A module source that is a registry address, `[host/]namespace/name/
/// system[//subdirectory]`, as its registry and its address there.
/// Anything else (a local path, a URL, a forge or `::` getter address) is
/// no registry module. github.com and bitbucket.org are never registry
/// hosts: Terraform reads such addresses as Git repositories.
fn module_address(source: &str) -> Option<(Option<Registry>, String)> {
    if source.starts_with(['.', '/']) || source.contains("::") {
        return None;
    }
    let address = source.split("//").next().unwrap_or(source);
    let part = |part: &&str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    match address.split('/').collect::<Vec<_>>().as_slice() {
        parts @ [_, _, _] if parts.iter().all(part) => Some((None, address.to_owned())),
        [host, parts @ ..] if parts.len() == 3 && parts.iter().all(part) => {
            let lower = host.to_ascii_lowercase();
            if matches!(lower.as_str(), "github.com" | "bitbucket.org") {
                return None;
            }
            Some(hosted(host, &parts.join("/")))
        }
        _ => None,
    }
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        Proposing {
            range: if dep.kind == DependencyKind::Toolchain
                && patchula_versioning::Ecosystem::of(dep.scheme, dep.source).supports_ranges()
            {
                Range::Support
            } else {
                Range::Installed
            },
            runtime_toolchain: dep.kind == DependencyKind::Toolchain,
            keeps_satisfied: dep.kind == DependencyKind::Provider,
            lock: Lock {
                lock_resolved: true,
                ..Proposing::BASE.lock
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        let leaf = crate::roles::leaf(path);
        use crate::roles::{TERRAFORM_LOCK, TERRAFORM_VERSION};
        leaf.ends_with(".tf") || matches!(leaf, TERRAFORM_LOCK | TERRAFORM_VERSION)
    }
    fn prepare<'a>(
        &self,
        _scanner: &'a Scanner,
        files: &'a Files,
        _shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        let documents = documents(files)?;
        Ok(Prepared::each(move |path, text, _| {
            if crate::roles::leaf(path) == crate::roles::TERRAFORM_VERSION {
                Ok(toolchains::terraform(path, text))
            } else {
                extract(path, text, &documents)
            }
        }))
    }
}
