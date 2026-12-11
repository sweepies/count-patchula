//! NuGet: `PackageReference`/`PackageVersion` items in MSBuild files
//! (projects, `Directory.Packages.props`, `Directory.Build.props`), local
//! tools in `.config/dotnet-tools.json` and the SDK in `global.json`.
//!
//! NuGet's lockfile does not record which source a package came from. A
//! restore takes a version from any enabled package source that has it, or,
//! with `packageSourceMapping`, from any source the most specific pattern
//! matching the package maps it to. So a package's versions are those every
//! such source lists together, read from the `nuget.config` files that apply
//! the way NuGet merges them: nuget.org from NuGet's default user config,
//! then each config from the repository root down, `<clear />` dropping the
//! sources (or disabled sources) before it.
use crate::origins::{Named, Origin, Origins, Public};
use crate::*;
use jsonc_parser::common::Ranged;
use regex::Regex;
use std::collections::BTreeSet;
use std::sync::LazyLock;

fn package(
    path: &str,
    text: &Lines<'_>,
    name: &str,
    located: (usize, &str, Syntax),
    pointer: String,
    kind: DependencyKind,
) -> Dependency {
    let (start, version, syntax) = located;
    Dependency {
        cooldown: None,
        manager: Manager::Nuget,
        file: path.into(),
        location: Location::new(text, start, start + version.len(), pointer),
        form: EditForm::Scalar(syntax),
        name: name.into(),
        package: name.into(),
        kind,
        current: version.into(),
        resolved: (!version.starts_with(['[', '('])).then(|| version.into()),
        digest: None,
        source: Source::Nuget,
        scheme: Scheme::Nuget,
        extract: None,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
    }
}
/// MSBuild properties, floating versions and empty values are not pins.
fn pinned(version: &str) -> bool {
    !version.is_empty() && !version.contains(['$', '*', ' '])
}

/// The `PackageVersion` entries of one `Directory.Packages.props`: what a
/// project's versionless `PackageReference` inherits under central package
/// management.
struct Central {
    file: String,
    /// Each entry by its lowercased name, NuGet names being
    /// case-insensitive: the entry's pointer and version.
    versions: BTreeMap<String, (String, String)>,
}
/// Each readable `Directory.Packages.props` in `files`, by the folder it
/// sits in. An unread one is `None`: its projects inherit nothing the
/// Count can name.
fn centrals(files: &Files) -> BTreeMap<&str, Option<Central>> {
    files
        .iter()
        .filter(|(path, _)| {
            crate::roles::leaf(path).eq_ignore_ascii_case("directory.packages.props")
        })
        .map(|(path, text)| {
            let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
            let central = text.read().ok().map(|text| Central {
                file: path.clone(),
                versions: msbuild(path, &Lines::new(text), None)
                    .into_iter()
                    .filter(|dep| dep.location.pointer.starts_with("/PackageVersion/"))
                    .map(|dep| {
                        (
                            dep.package.to_ascii_lowercase(),
                            (dep.location.pointer, dep.current),
                        )
                    })
                    .collect(),
            });
            (dir, central)
        })
        .collect()
}
/// The `Directory.Packages.props` MSBuild imports for the file at `path`:
/// the nearest in its folder or one above.
fn nearest<'a>(centrals: &'a BTreeMap<&str, Option<Central>>, path: &str) -> Option<&'a Central> {
    let mut dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    loop {
        if let Some(central) = centrals.get(dir) {
            return central.as_ref();
        }
        if dir.is_empty() {
            return None;
        }
        dir = dir.rsplit_once('/').map_or("", |(dir, _)| dir);
    }
}

/// The dependencies the MSBuild file at `path` declares. Under central
/// package management (`central`, the props file MSBuild imports for it),
/// a versionless `PackageReference` inherits its version from that file's
/// `PackageVersion`; one the file does not list declares nothing, as NuGet
/// refuses it.
fn msbuild(path: &str, text: &Lines<'_>, central: Option<&Central>) -> Vec<Dependency> {
    static ITEM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)<(PackageReference|PackageVersion|GlobalPackageReference)\b([^>]*?)(/?)>")
            .expect("item pattern")
    });
    static ATTRIBUTE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"([A-Za-z]+)\s*=\s*"([^"]*)""#).expect("attribute pattern"));
    static CHILD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)<Version>\s*([^<]*?)\s*</Version>").expect("child pattern")
    });
    // Items inside comments are not part of the build.
    let mut comments = Vec::new();
    let mut offset = 0;
    while let Some(start) = text[offset..].find("<!--") {
        let start = offset + start;
        let end = text[start..]
            .find("-->")
            .map_or(text.len(), |e| start + e + 3);
        comments.push(start..end);
        offset = end;
    }
    let commented = |at: usize| comments.iter().any(|r| r.contains(&at));
    let mut out = Vec::new();
    for item in ITEM.captures_iter(text) {
        let whole = item.get(0).unwrap();
        if commented(whole.start()) {
            continue;
        }
        let attributes = item.get(2).unwrap();
        let mut name = None;
        let mut include = None;
        let mut version = None;
        for a in ATTRIBUTE.captures_iter(attributes.as_str()) {
            let value = a.get(2).unwrap();
            match &a[1] {
                "Include" | "Update" => {
                    name = Some(value.as_str().to_string());
                    include = (&a[1] == "Include").then(|| {
                        attributes.start() + value.start()..attributes.start() + value.end()
                    });
                }
                "Version" | "VersionOverride" => {
                    version = Some((
                        attributes.start() + value.start(),
                        value.as_str().to_string(),
                        Syntax::InnerToken,
                    ))
                }
                _ => {}
            }
        }
        let Some(name) = name.filter(|n| !n.contains(['$', ';', '*'])) else {
            continue;
        };
        if version.is_none() && item[3].is_empty() {
            // <PackageReference Include="X"><Version>1.0</Version></PackageReference>
            let close = format!("</{}>", &item[1]);
            if let Some(end) = text[whole.end()..].find(&close) {
                let body = &text[whole.end()..whole.end() + end];
                if let Some(c) = CHILD.captures(body) {
                    let v = c.get(1).unwrap();
                    version = Some((
                        whole.end() + v.start(),
                        v.as_str().to_string(),
                        Syntax::Bare,
                    ));
                }
            }
        }
        if version.is_none()
            && &item[1] == "PackageReference"
            && let Some(span) = include
            && let Some(central) = central
            && let Some((pointer, current)) = central.versions.get(&name.to_ascii_lowercase())
        {
            out.push(Dependency {
                location: Location::new(
                    text,
                    span.start,
                    span.end,
                    format!("/PackageReference/{name}"),
                ),
                form: EditForm::Inherited {
                    file: central.file.clone(),
                    pointer: pointer.clone(),
                },
                ..package(
                    path,
                    text,
                    &name,
                    (span.start, current, Syntax::InnerToken),
                    String::new(),
                    DependencyKind::Production,
                )
            });
            continue;
        }
        let Some((start, version, syntax)) = version.filter(|(_, v, _)| pinned(v)) else {
            continue;
        };
        let kind = if &item[1] == "GlobalPackageReference" {
            DependencyKind::Development
        } else {
            DependencyKind::Production
        };
        out.push(package(
            path,
            text,
            &name,
            (start, &version, syntax),
            format!("/{}/{name}", &item[1]),
            kind,
        ));
    }
    out
}

fn jsonc(text: &str) -> Result<jsonc_parser::ast::Value<'_>, String> {
    crate::jsonc_ast_lenient(text)
}
/// The inner span of a JSON string without escapes.
fn inner(text: &str, value: &jsonc_parser::ast::StringLit) -> Option<usize> {
    let (start, end) = (value.start(), value.end());
    (end - start == value.value.len() + 2 && !text[start..end].contains('\\')).then_some(start + 1)
}

fn tools(path: &str, text: &Lines<'_>) -> Result<Vec<Dependency>, String> {
    let root = jsonc(text)?;
    let mut out = Vec::new();
    if let Some(tools) = root.as_object().and_then(|o| o.get_object("tools")) {
        for prop in &tools.properties {
            let name = prop.name.as_str();
            if let Some(version) = prop.value.as_object().and_then(|o| o.get_string("version"))
                && let Some(start) = inner(text, version)
                && pinned(&version.value)
            {
                out.push(package(
                    path,
                    text,
                    name,
                    (start, &version.value, Syntax::InnerToken),
                    format!("/tools/{name}/version"),
                    DependencyKind::Tool,
                ));
            }
        }
    }
    Ok(out)
}

fn sdk(path: &str, text: &Lines<'_>) -> Result<Vec<Dependency>, String> {
    let root = jsonc(text)?;
    let Some(version) = root
        .as_object()
        .and_then(|o| o.get_object("sdk"))
        .and_then(|s| s.get_string("version"))
    else {
        return Ok(Vec::new());
    };
    let Some(start) = inner(text, version).filter(|_| {
        version.value.split('.').count() == 3
            && version
                .value
                .split('.')
                .all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    }) else {
        return Ok(Vec::new());
    };
    // Published SDK releases only: tags can precede a release, and SDK
    // versions use feature bands (patch 100 and up), unlike runtime tags.
    let (source, package, extract) = (
        Source::GithubReleases,
        "dotnet/sdk".to_string(),
        Some(r"^v(?<version>\d+\.\d+\.[1-9]\d{2}(?:-.+)?)$".to_string()),
    );
    Ok(vec![Dependency {
        cooldown: None,
        manager: Manager::Nuget,
        file: path.into(),
        location: Location::new(
            text,
            start,
            start + version.value.len(),
            "/sdk/version".into(),
        ),
        form: EditForm::Scalar(Syntax::InnerToken),
        name: "dotnet-sdk".into(),
        package,
        kind: DependencyKind::Toolchain,
        current: version.value.to_string(),
        resolved: Some(version.value.to_string()),
        digest: None,
        source,
        scheme: Scheme::Loose,
        extract,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
    }])
}

/// Whether `path` is a project file by extension: any ending in `proj`,
/// compared case-insensitively — `.csproj`, `.CSPROJ`, `.vcxproj`,
/// `.sqlproj`, `.proj`.
fn project_file(path: &str) -> bool {
    crate::roles::leaf(path)
        .rsplit_once('.')
        .is_some_and(|(_, ext)| crate::ends_with_lowercase(ext, "proj"))
}

pub(super) fn selected(path: &str) -> bool {
    let leaf = crate::roles::leaf(path);
    project_file(path)
        || [".sln", ".slnx", ".slnf"]
            .iter()
            .any(|suffix| crate::ends_with_lowercase(leaf, suffix))
        || leaf.eq_ignore_ascii_case("directory.packages.props")
        || matches!(
            leaf,
            "Directory.Build.props" | "global.json" | "packages.lock.json"
        )
        || path.ends_with(".config/dotnet-tools.json")
}

fn extract(
    path: &str,
    text: &Lines<'_>,
    centrals: &BTreeMap<&str, Option<Central>>,
) -> Result<Vec<Dependency>, String> {
    if path.ends_with("dotnet-tools.json") {
        tools(path, text)
    } else if path.ends_with("global.json") {
        sdk(path, text)
    } else {
        Ok(msbuild(path, text, nearest(centrals, path)))
    }
}

/// nuget.org, for `crate::origins`.
pub(crate) const NUGET_ORG: Public = Public {
    source: Source::Nuget,
    label: "https://api.nuget.org/v3/index.json",
    hosts: &["api.nuget.org", "www.nuget.org", "nuget.org"],
};

/// The names NuGet reads a config file under, in each folder.
const CONFIG_NAMES: [&str; 3] = ["nuget.config", "NuGet.config", "NuGet.Config"];

/// Whether `path` could be a NuGet config file, under any spelling.
pub(crate) fn config_file(path: &str) -> bool {
    crate::roles::leaf(path).eq_ignore_ascii_case("nuget.config")
}

/// The start of MSBuild property names that set restore sources, fallback
/// folders, another config file or another folder to read configs from,
/// which override what the repository's `nuget.config` files say.
pub(crate) const RESTORE_OVERRIDES: [&str; 6] = [
    "restoresources",
    "restoreadditionalproject",
    "restoreconfigfile",
    "restorefallbackfolders",
    "restorerootconfigdirectory",
    "restoresolutiondirectory",
];

/// Whether `path` is an MSBuild file or response file that could set a
/// restore property.
pub(crate) fn msbuild_file(path: &str) -> bool {
    let leaf = crate::roles::leaf(path);
    [
        ".props",
        ".targets",
        ".rsp",
        "proj",
        ".projitems",
        ".user",
        ".msbuild",
        ".pubxml",
    ]
    .iter()
    .any(|suffix| crate::ends_with_lowercase(leaf, suffix))
}

/// `text` with XML character references (`&#83;`, `&#x53;`) decoded, so a
/// property name written with them is still found.
pub(crate) fn decoded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("&#") {
        out.push_str(&rest[..at]);
        let reference = &rest[at + 2..];
        // Only the digits after `&#` are read, however many leading zeros
        // they have; a run of `&#` without them stays linear.
        let bytes = reference.as_bytes();
        let hex = matches!(bytes.first(), Some(b'x' | b'X'));
        let start = usize::from(hex);
        let digits = bytes[start..]
            .iter()
            .take_while(|b| {
                if hex {
                    b.is_ascii_hexdigit()
                } else {
                    b.is_ascii_digit()
                }
            })
            .count();
        let end = start + digits;
        let decoded = (digits > 0 && bytes.get(end) == Some(&b';'))
            .then(|| {
                let digits = reference[start..end].trim_start_matches('0');
                let digits = if digits.is_empty() { "0" } else { digits };
                u32::from_str_radix(digits, if hex { 16 } else { 10 }).ok()
            })
            .flatten()
            .and_then(char::from_u32)
            .map(|c| (c, end + 1));
        match decoded {
            Some((c, width)) => {
                out.push(c);
                rest = &reference[width..];
            }
            None => {
                out.push_str("&#");
                rest = reference;
            }
        }
    }
    out.push_str(rest);
    out
}

/// What one `nuget.config` says about package sources.
#[derive(Clone, Debug, Default)]
struct Config {
    /// Whether its `packageSources` starts with `<clear />`.
    clear_sources: bool,
    /// Every source it adds, as `(key, source)`.
    sources: Vec<(String, Named)>,
    /// Whether its `disabledPackageSources` starts with `<clear />`.
    clear_disabled: bool,
    /// The sources it disables (`true`) or enables again, by key.
    disabled: Vec<(String, bool)>,
    /// Its `packageSourceMapping`, as `(source key, pattern)`, when it has one.
    mapping: Option<Mapping>,
}

/// One config's `packageSourceMapping`, as `(source key, pattern)`.
type Mapping = Vec<(String, String)>;

/// A package source as NuGet reads its value: a v3 feed by its service
/// index (`protocolVersion="3"`, or a value ending in `.json`), nuget.org,
/// or something the Count does not read (a v2 feed, a local folder).
fn package_source(value: &str, protocol: Option<&str>) -> Named {
    let named = Named::parse(value, &NUGET_ORG);
    let v3 = protocol == Some("3") || value.to_ascii_lowercase().ends_with(".json");
    match named {
        Named::Url(_) if !v3 => Named::Unusable(format!(
            "the NuGet v2 feed {}, which the Count does not read",
            patchula_mise::redacted(value)
        )),
        Named::Unusable(value) => Named::Unusable(format!(
            "the package source {value}, which the Count cannot read"
        )),
        named => named,
    }
}

/// Sections of a `nuget.config` that do not say where packages come from.
/// `fallbackPackageFolders`, which can supply packages, is not among them.
const OTHER_SECTIONS: [&str; 10] = [
    "packageSourceCredentials",
    "apikeys",
    "packageRestore",
    "trustedSigners",
    "auditSources",
    "solution",
    "bindingRedirects",
    "packageManagement",
    "activePackageSource",
    "clientCertificates",
];
/// `config` keys, none of which change where packages come from.
const CONFIG_KEYS: [&str; 10] = [
    "dependencyVersion",
    "globalPackagesFolder",
    "repositoryPath",
    "defaultPushSource",
    "http_proxy",
    "http_proxy.user",
    "http_proxy.password",
    "no_proxy",
    "maxHttpRequestsPerSource",
    "signatureValidationMode",
];

/// An element's child elements, ignoring comments and blank text; an error
/// for any other content.
fn elements<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
) -> Result<Vec<roxmltree::Node<'a, 'input>>, ()> {
    node.children()
        .filter(|child| {
            !child.is_comment()
                && !(child.is_text() && child.text().is_some_and(|t| t.trim().is_empty()))
        })
        .map(|child| child.is_element().then_some(child).ok_or(()))
        .collect()
}

fn attribute(node: roxmltree::Node<'_, '_>, name: &str) -> Result<String, ()> {
    node.attribute(name).map(str::to_owned).ok_or(())
}

/// A pattern NuGet and the Count read alike: a package ID, or a prefix
/// ending in its only `*`, in plain ASCII without spaces.
fn plain_pattern(pattern: &str) -> bool {
    !pattern.is_empty()
        && pattern
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\'' | b'<' | b'>'))
        && pattern.find('*').is_none_or(|at| at == pattern.len() - 1)
}

/// A source or mapping key NuGet and the Count compare alike: NuGet trims
/// mapping keys but not source keys, and folds case beyond ASCII.
fn plain_key(key: &str) -> bool {
    !key.is_empty() && key.trim() == key && key.is_ascii()
}

/// Read a `nuget.config` strictly: any element the Count does not know, and
/// anything NuGet would read differently from the Count, is an error, so
/// the lookups it could affect fail.
fn config(text: &str) -> Result<Config, ()> {
    let document = roxmltree::Document::parse(text).map_err(|_| ())?;
    let root = document.root_element();
    if root.tag_name().name() != "configuration" {
        return Err(());
    }
    let mut out = Config::default();
    let mut seen = BTreeSet::new();
    for section in elements(root)? {
        match section.tag_name().name() {
            // NuGet drops a repeated section or source key in one file, and
            // reads a `clear` anywhere but first in ways the Count does not
            // follow; none is read here.
            "packageSources" => {
                if !seen.insert("packageSources") {
                    return Err(());
                }
                let mut keys = BTreeSet::new();
                for (index, child) in elements(section)?.into_iter().enumerate() {
                    match child.tag_name().name() {
                        "clear" if index == 0 => out.clear_sources = true,
                        "add" => {
                            let key = attribute(child, "key")?;
                            if !plain_key(&key) || !keys.insert(key.to_ascii_lowercase()) {
                                return Err(());
                            }
                            // NuGet keeps quotes the Count would trim.
                            let value = attribute(child, "value")?;
                            if value.trim() != value || value.contains(['"', '\'']) {
                                return Err(());
                            }
                            let source = package_source(&value, child.attribute("protocolVersion"));
                            out.sources.push((key, source));
                        }
                        _ => return Err(()),
                    }
                }
            }
            "disabledPackageSources" => {
                if !seen.insert("disabledPackageSources") {
                    return Err(());
                }
                let mut keys = BTreeSet::new();
                for (index, child) in elements(section)?.into_iter().enumerate() {
                    match child.tag_name().name() {
                        "clear" if index == 0 => out.clear_disabled = true,
                        "add" => {
                            let key = attribute(child, "key")?;
                            if !plain_key(&key) || !keys.insert(key.to_ascii_lowercase()) {
                                return Err(());
                            }
                            let value = attribute(child, "value")?;
                            out.disabled
                                .push((key, value.trim().eq_ignore_ascii_case("true")));
                        }
                        _ => return Err(()),
                    }
                }
            }
            "packageSourceMapping" => {
                if out.mapping.is_some() {
                    return Err(());
                }
                let mut mapping = Mapping::default();
                let mut keys = BTreeSet::new();
                for (index, child) in elements(section)?.into_iter().enumerate() {
                    match child.tag_name().name() {
                        // Only a mapping one config alone holds is read, so
                        // a leading `clear` drops nothing.
                        "clear" if index == 0 => {}
                        "packageSource" => {
                            let key = attribute(child, "key")?;
                            if !plain_key(&key) || !keys.insert(key.to_ascii_lowercase()) {
                                return Err(());
                            }
                            // A source with no patterns, which NuGet may
                            // read as one that serves nothing, is not read.
                            let packages = elements(child)?;
                            if packages.is_empty() {
                                return Err(());
                            }
                            for package in packages {
                                let pattern = attribute(package, "pattern")?;
                                if package.tag_name().name() != "package"
                                    || !plain_pattern(&pattern)
                                {
                                    return Err(());
                                }
                                mapping.push((key.clone(), pattern));
                            }
                        }
                        _ => return Err(()),
                    }
                }
                out.mapping = Some(mapping);
            }
            "config" => {
                for child in elements(section)? {
                    let key = attribute(child, "key")?;
                    if child.tag_name().name() != "add" || !CONFIG_KEYS.contains(&key.as_str()) {
                        return Err(());
                    }
                }
            }
            name if OTHER_SECTIONS.contains(&name) => {}
            _ => return Err(()),
        }
    }
    Ok(out)
}

/// The package source configuration of a repository, read once: what a
/// restore in each folder with a config sees, and whether an MSBuild file
/// overrides the configs.
pub(crate) struct Feeds {
    /// For each folder with a config, as a path prefix (`""` for the root),
    /// the configs from the root down to it, or why the Count cannot read
    /// one of them.
    chains: BTreeMap<String, Result<Chain, String>>,
    /// An MSBuild file that sets restore sources itself, or cannot be read.
    overridden: Option<String>,
}

/// What the configs from the root down to a folder say, merged as NuGet
/// merges them over its default user config, which adds nuget.org.
#[derive(Clone, Debug)]
struct Chain {
    /// The sources, in order, each key once.
    sources: Vec<(String, Named)>,
    /// The keys of disabled sources, lowercased.
    disabled: BTreeSet<String>,
    mappings: Vec<Mapping>,
}

impl Default for Chain {
    fn default() -> Self {
        Self {
            sources: vec![("nuget.org".into(), Named::Public)],
            disabled: BTreeSet::new(),
            mappings: Vec::new(),
        }
    }
}

impl Chain {
    /// This chain with a closer `config` applied: a `clear` drops what came
    /// before, and a key added again takes the closer value in its place.
    fn with(&self, config: &Config) -> Self {
        let mut chain = self.clone();
        if config.clear_sources {
            chain.sources.clear();
        }
        for (key, named) in &config.sources {
            match chain
                .sources
                .iter_mut()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
            {
                Some(entry) => entry.1 = named.clone(),
                None => chain.sources.push((key.clone(), named.clone())),
            }
        }
        if config.clear_disabled {
            chain.disabled.clear();
        }
        for (key, disabled) in &config.disabled {
            let key = key.to_ascii_lowercase();
            if *disabled {
                chain.disabled.insert(key);
            } else {
                chain.disabled.remove(&key);
            }
        }
        chain.mappings.extend(config.mapping.clone());
        chain
    }
}

impl Feeds {
    pub(crate) fn new(files: &Files) -> Self {
        let mut configs = BTreeMap::<String, Result<Config, String>>::new();
        for (path, text) in files.iter().filter(|(path, _)| config_file(path)) {
            let whole = path.as_str();
            let (dir, leaf) = whole.rsplit_once('/').unwrap_or(("", whole));
            let dir = if dir.is_empty() {
                String::new()
            } else {
                format!("{dir}/")
            };
            let read = if !CONFIG_NAMES.contains(&leaf) {
                Err(format!("{path}, a name NuGet reads on some systems only"))
            } else if configs.contains_key(&dir) {
                Err(format!("several NuGet config files beside {path}"))
            } else {
                text.read()
                    .map_err(|_| ())
                    .and_then(config)
                    .map_err(|()| Unread::Failed.reason(path))
            };
            if !matches!(configs.get(&dir), Some(Err(_))) {
                configs.insert(dir, read);
            }
        }
        // Folders sort after the folders above them, so each chain extends
        // the nearest one above.
        let mut chains = BTreeMap::<String, Result<Chain, String>>::new();
        for (dir, config) in &configs {
            let above = Self::nearest(&chains, dir.trim_end_matches('/'));
            let chain = match (above, config) {
                (Err(reason), _) => Err(reason),
                (_, Err(reason)) => Err(reason.clone()),
                (Ok(above), Ok(config)) => Ok(above.with(config)),
            };
            chains.insert(dir.clone(), chain);
        }
        let overridden = files
            .iter()
            .find(|(path, text)| {
                msbuild_file(path)
                    && text.read().map_or(true, |text| {
                        let text = decoded(text).to_ascii_lowercase();
                        RESTORE_OVERRIDES
                            .iter()
                            .any(|property| text.contains(property))
                    })
            })
            .map(|(path, _)| format!("restore sources {path} may set"));
        Self { chains, overridden }
    }

    /// The chain of the nearest folder at or above `dir` (a path prefix, or
    /// a path without its last `/`) with a config; the default one when none
    /// has.
    fn nearest(
        chains: &BTreeMap<String, Result<Chain, String>>,
        dir: &str,
    ) -> Result<Chain, String> {
        let mut prefix = dir;
        loop {
            let key = if prefix.is_empty() {
                String::new()
            } else {
                format!("{}/", prefix.trim_end_matches('/'))
            };
            if let Some(chain) = chains.get(&key) {
                return chain.clone();
            }
            match prefix.trim_end_matches('/').rsplit_once('/') {
                Some((parent, _)) => prefix = parent,
                None if !prefix.is_empty() => prefix = "",
                None => return Ok(Chain::default()),
            }
        }
    }

    /// Where `package` comes from for a dependency declared in `file`: for
    /// a restore there, and in any folder below it with a config of its own,
    /// since `dotnet tool restore` reads its manifest from any folder below.
    /// A shared MSBuild file such as `Directory.Packages.props` can be
    /// imported from anywhere, so it counts every folder with a config.
    pub(crate) fn origin(&self, file: &str, package: &str) -> Origin {
        if let Some(reason) = &self.overridden {
            return Origin::Index(Named::Unusable(reason.clone()));
        }
        let leaf = crate::roles::leaf(file).to_ascii_lowercase();
        let shared = leaf.ends_with(".props") || leaf.ends_with(".targets");
        let folder = &file[..file.rfind('/').map_or(0, |i| i + 1)];
        // A tool manifest sits in the `.config` folder of the project it
        // serves.
        let manifest = (folder == ".config/" || folder.ends_with("/.config/"))
            .then(|| &folder[..folder.len() - ".config/".len()]);
        let dir = match manifest {
            _ if shared => "",
            Some(project) => project,
            None => folder,
        };
        let here = Self::nearest(&self.chains, dir);
        // A project restores in its own folder alone; the others count every
        // folder below too.
        let below = self
            .chains
            .iter()
            .filter(|(config, _)| {
                (shared || manifest.is_some())
                    && config.starts_with(dir)
                    && config.len() > dir.len()
            })
            .map(|(_, chain)| chain.clone());
        let origins = std::iter::once(here).chain(below).map(|chain| match chain {
            Ok(chain) => Self::origin_in(&chain, package),
            Err(reason) => Origin::Index(Named::Unusable(reason)),
        });
        Origin::of(origins).expect("one folder at least")
    }

    /// Where `package` comes from for a restore that sees `chain`: every
    /// enabled source, or with `packageSourceMapping`, the enabled sources
    /// its most specific matching pattern maps it to.
    fn origin_in(chain: &Chain, package: &str) -> Origin {
        let unusable = |reason: &str| Origin::Index(Named::Unusable(reason.to_owned()));
        let enabled: Vec<&(String, Named)> = chain
            .sources
            .iter()
            .filter(|(key, _)| !chain.disabled.contains(&key.to_ascii_lowercase()))
            .collect();
        let candidates: Vec<&Named> = match chain.mappings.as_slice() {
            [] => enabled.iter().map(|(_, named)| named).collect(),
            [mapping] => match Self::mapped(mapping, package) {
                Ok(keys) => enabled
                    .iter()
                    .filter(|(key, _)| keys.iter().any(|k| k.eq_ignore_ascii_case(key)))
                    .map(|(_, named)| named)
                    .collect(),
                Err(reason) => return unusable(reason),
            },
            // NuGet merges mappings from several configs, replacing,
            // dropping and clearing in ways the Count does not follow, so
            // only a mapping that one config alone holds is read.
            _ => {
                return unusable(
                    "packageSourceMapping in several nuget.config files, which the Count does not merge",
                );
            }
        };
        if candidates.is_empty() {
            return unusable("no enabled package source in nuget.config serves it");
        }
        if let Some(unread) = candidates
            .iter()
            .find(|named| matches!(named, Named::Unusable(_)))
        {
            return Origin::Index((*unread).clone());
        }
        let mut feeds: Vec<String> = Vec::new();
        for named in &candidates {
            let feed = match named {
                Named::Url(url) => url.clone(),
                _ => NUGET_ORG.label.to_owned(),
            };
            if !feeds.contains(&feed) {
                feeds.push(feed);
            }
        }
        match feeds.as_slice() {
            [one] if one == NUGET_ORG.label => Origin::Index(Named::Public),
            [one] => Origin::Index(Named::Url(one.clone())),
            _ => Origin::Index(Named::Url(format!(
                "{}{}",
                patchula_config::MERGED,
                feeds.join(", ")
            ))),
        }
    }

    /// The source keys `mapping` sends `package` to: those of the most
    /// specific patterns that match it.
    fn mapped<'a>(mapping: &'a Mapping, package: &str) -> Result<Vec<&'a str>, &'static str> {
        // NuGet applies an exact ID's sources to a prefix of the same text
        // too; the Count does not, so such a pair fails.
        let exact: BTreeSet<String> = mapping
            .iter()
            .filter(|(_, p)| !p.ends_with('*'))
            .map(|(_, p)| p.to_ascii_lowercase())
            .collect();
        if mapping.iter().any(|(_, p)| {
            p.strip_suffix('*')
                .is_some_and(|prefix| exact.contains(&prefix.to_ascii_lowercase()))
        }) {
            return Err("packageSourceMapping patterns NuGet reads differently");
        }
        let specificity = |pattern: &str| match pattern.strip_suffix('*') {
            Some(prefix) => package
                .get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
                .then_some(prefix.len()),
            None => pattern.eq_ignore_ascii_case(package).then_some(usize::MAX),
        };
        let Some(best) = mapping.iter().filter_map(|(_, p)| specificity(p)).max() else {
            return Err("no package source in nuget.config's packageSourceMapping for it");
        };
        Ok(mapping
            .iter()
            .filter(|(_, p)| specificity(p) == Some(best))
            .map(|(key, _)| key.as_str())
            .collect())
    }

    /// Give each NuGet package among `deps` its registry.
    pub(crate) fn assign(&self, deps: &mut Vec<Dependency>) {
        let mut origins = Origins::default();
        for dep in deps.iter().filter(|d| d.source == Source::Nuget) {
            let origin = self.origin(&dep.file, &dep.package);
            origins.declared.insert(dep.package.clone(), origin);
        }
        // Every NuGet package has an index origin, so none is dropped.
        let dropped = origins.assign(deps, &NUGET_ORG);
        debug_assert!(dropped.is_empty());
    }
}

/// Whether `leaf`, already lowercased, is a solution file.
/// Whether `text`, already decoded and lowercased, holds a `<name`
/// element start: the tag followed by whitespace, `/` or `>`, so a
/// property such as `<TargetFramework` does not count as `<Target`.
pub(crate) fn has_element(text: &str, name: &str) -> bool {
    let open = format!("<{name}");
    text.match_indices(&open).any(|(at, _)| {
        text.as_bytes()
            .get(at + open.len())
            .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
    })
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, _dep: &Dependency) -> Proposing {
        Proposing::BASE
    }
    fn selected(&self, _config: &patchula_config::Config, path: &str) -> bool {
        selected(path)
    }
    fn prepare<'a>(
        &self,
        _scanner: &'a Scanner,
        files: &'a Files,
        shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        let feeds = shared.feeds.as_ref().expect("NuGet feeds prepared");
        let centrals = centrals(files);
        Ok(Prepared::each(move |path, text, _| {
            extract(path, text, &centrals).map(|mut deps| {
                feeds.assign(&mut deps);
                deps
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn character_references_are_decoded_and_long_runs_stay_cheap() {
        assert_eq!(decoded("Restore&#83;ources"), "RestoreSources");
        assert_eq!(decoded("Restore&#x53;ources"), "RestoreSources");
        assert_eq!(decoded("a &#; b &#xZZ; c &#"), "a &#; b &#xZZ; c &#");
        assert_eq!(decoded("é&#233;é"), "ééé");
        assert_eq!(decoded("Restore&#0000000083;ources"), "RestoreSources");
        assert_eq!(decoded("Restore&#x000000053;ources"), "RestoreSources");
        assert_eq!(decoded("&#99999999999;"), "&#99999999999;");
        let hostile = "&#".repeat(200_000);
        assert_eq!(decoded(&hostile), hostile);
    }

    #[test]
    fn keys_nuget_would_trim_or_fold_are_not_read() {
        let source = |key: &str| {
            format!(
                "<configuration><packageSources><add key=\"{key}\" value=\"https://nuget.acme.dev/v3/index.json\" /></packageSources></configuration>"
            )
        };
        assert!(config(&source("Acme Feed")).is_ok());
        for key in ["feed ", " feed", "", "fëed"] {
            assert!(config(&source(key)).is_err(), "{key:?}");
        }
        let mapping = "<configuration><packageSourceMapping><packageSource key=\"feed \"><package pattern=\"Acme.*\" /></packageSource></packageSourceMapping></configuration>";
        assert!(config(mapping).is_err());
    }

    #[test]
    fn msbuild_properties_that_move_the_config_override_it() {
        for property in [
            "RestoreSources",
            "RestoreAdditionalProjectFallbackFolders",
            "RestoreRootConfigDirectory",
            "RestoreSolutionDirectory",
            "RESTORECONFIGFILE",
        ] {
            let files = Files::from([(
                "Directory.Build.props".to_owned(),
                format!(
                    "<Project><PropertyGroup><{property}>x</{property}></PropertyGroup></Project>"
                )
                .into(),
            )]);
            assert!(Feeds::new(&files).overridden.is_some(), "{property}");
        }
        let files = Files::from([(
            "build/publish.pubxml".to_owned(),
            crate::Text::Unread(crate::Unread::Failed),
        )]);
        assert!(Feeds::new(&files).overridden.is_some());
    }
}
