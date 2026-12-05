//! Which of a project's packages come from an index the Count cannot pick
//! for itself. The tools' lockfiles decide where a package comes from; these
//! settings only say whether the project configures any index at all, in
//! which case a package no lockfile records is not assumed to be PyPI's.
//!
//! uv, Poetry, PDM, Rye and Pixi settings are read into types that describe
//! every key the Count knows and reject the rest, so `[[x]]` and `x = [{...}]`
//! read alike. Every key uv 0.13.12 accepts is either one that configures
//! where packages come from or listed as irrelevant; tests with the real uv,
//! Poetry and PDM check the lists against the tools' own. Hatch passes an
//! index to pip or uv through an environment's variables, which are read by
//! name. A section that does not fit its type, a file that does not parse,
//! and an installer variable the Count does not know make every package's
//! lookup fail.
//!
//! Errors are never repeated in reports: serde's messages can quote values.
use crate::origins::{Named, Origin, Origins};
use crate::*;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::str::FromStr;

/// A section read strictly: `None` when present but not understood.
#[derive(Debug)]
struct Strict<T>(Option<T>);

impl<'de, T: DeserializeOwned> Deserialize<'de> for Strict<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Self(serde_json::from_value(value).ok()))
    }
}

/// One item or a list of them, as uv writes sources.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> OneOrMany<T> {
    fn items(&self) -> &[T] {
        match self {
            Self::One(item) => std::slice::from_ref(item),
            Self::Many(items) => items,
        }
    }
}

/// uv settings the Count reads; every other key uv accepts is in
/// [`UV_IRRELEVANT`].
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct UvSettings {
    #[serde(default)]
    index: Vec<UvIndex>,
    index_url: Option<String>,
    #[serde(default)]
    extra_index_url: Vec<String>,
    #[serde(default)]
    find_links: Vec<String>,
    #[serde(default)]
    no_index: bool,
    torch_backend: Option<Value>,
    #[serde(default)]
    sources: BTreeMap<String, OneOrMany<UvSource>>,
    #[serde(default)]
    override_dependencies: Vec<String>,
    #[serde(default)]
    constraint_dependencies: Vec<String>,
    workspace: Option<UvWorkspace>,
    pip: Option<UvPip>,
    #[serde(flatten)]
    rest: BTreeMap<String, Value>,
}

/// Every other setting uv 0.13.12 accepts in `uv.toml` and `[tool.uv]`,
/// none of which moves a package to another index.
pub const UV_IRRELEVANT: &[&str] = &[
    // Only matters where sources exist, which configure the project anyway.
    "no-sources",
    "no-sources-package",
    "required-version",
    "system-certs",
    "native-tls",
    "offline",
    "no-cache",
    "cache-dir",
    "preview",
    "preview-features",
    "python-preference",
    "python-downloads",
    "concurrent-downloads",
    "concurrent-builds",
    "concurrent-installs",
    // Only chooses among several indexes, which are ambiguous anyway.
    "index-strategy",
    "keyring-provider",
    "http-proxy",
    "https-proxy",
    "no-proxy",
    // Fetches a configured index's packages through another host; the
    // packages still belong to that index, and the lockfile records its URLs.
    "proxy-index",
    "allow-insecure-host",
    "resolution",
    "prerelease",
    "prerelease-package",
    "fork-strategy",
    // Static metadata for a package, not where it comes from.
    "dependency-metadata",
    "config-settings",
    "config-settings-package",
    "no-build-isolation",
    "require-build-hashes",
    "no-build-isolation-package",
    "extra-build-dependencies",
    "extra-build-variables",
    "exclude-newer",
    "exclude-newer-package",
    "link-mode",
    "compile-bytecode",
    "upgrade",
    "upgrade-package",
    "reinstall",
    "reinstall-package",
    "no-build",
    "no-build-package",
    "no-binary",
    "no-binary-package",
    "python-install-mirror",
    "pypy-install-mirror",
    "graalpy-install-mirror",
    "pyodide-install-mirror",
    "python-downloads-json-url",
    "publish-url",
    "trusted-publishing",
    "check-url",
    "add-bounds",
    "audit",
    "cache-keys",
    "exclude-dependencies",
    "build-constraint-dependencies",
    "environments",
    "required-environments",
    "minimum-libc-version",
    "conflicts",
    "managed",
    "package",
    "default-groups",
    "dependency-groups",
    "dev-dependencies",
    "build-backend",
];

/// The uv settings the Count reads, for the test against uv's own list.
pub const UV_READ: &[&str] = &[
    "index",
    "index-url",
    "extra-index-url",
    "find-links",
    "no-index",
    "torch-backend",
    "sources",
    "override-dependencies",
    "constraint-dependencies",
    "workspace",
    "pip",
];

/// `uv pip` settings, which `uv pip install .` and `uv pip compile
/// pyproject.toml` read for a project's own dependencies: their indexes are
/// candidates too. Every other key is in [`UV_PIP_IRRELEVANT`].
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct UvPip {
    index_url: Option<String>,
    #[serde(default)]
    extra_index_url: Vec<String>,
    #[serde(default)]
    find_links: Vec<String>,
    #[serde(default)]
    no_index: bool,
    torch_backend: Option<Value>,
    #[serde(flatten)]
    rest: BTreeMap<String, Value>,
}

/// The `[pip]` settings the Count reads, for the test against uv's list.
pub const UV_PIP_READ: &[&str] = &[
    "index-url",
    "extra-index-url",
    "find-links",
    "no-index",
    "torch-backend",
];

/// Every other `[pip]` setting uv 0.13.12 accepts, none of which moves a
/// package to another index.
pub const UV_PIP_IRRELEVANT: &[&str] = &[
    // Only matters where sources exist, which configure the project anyway.
    "no-sources",
    "no-sources-package",
    "python",
    "system",
    "break-system-packages",
    "target",
    "prefix",
    "index-strategy",
    "keyring-provider",
    "no-build",
    "no-binary",
    "only-binary",
    "no-build-isolation",
    "require-build-hashes",
    "no-build-isolation-package",
    "extra-build-dependencies",
    "extra-build-variables",
    "strict",
    "extra",
    "all-extras",
    "no-extra",
    "no-deps",
    "group",
    "allow-empty-requirements",
    "resolution",
    "prerelease",
    "fork-strategy",
    "dependency-metadata",
    "output-file",
    "no-strip-extras",
    "no-strip-markers",
    "no-annotate",
    "no-header",
    "custom-compile-command",
    "generate-hashes",
    "config-settings",
    "config-settings-package",
    "python-version",
    "python-platform",
    "universal",
    "exclude-newer",
    "exclude-newer-package",
    "no-emit-package",
    "emit-index-url",
    "emit-find-links",
    "emit-build-options",
    "emit-marker-expression",
    "emit-index-annotation",
    "annotation-style",
    "link-mode",
    "compile-bytecode",
    "require-hashes",
    "verify-hashes",
    "upgrade",
    "upgrade-package",
    "reinstall",
    "reinstall-package",
];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
struct UvIndex {
    name: Option<String>,
    url: String,
    #[serde(default)]
    default: bool,
    #[serde(default)]
    explicit: bool,
    #[serde(default)]
    format: UvFormat,
    authenticate: Option<Value>,
    ignore_error_codes: Option<Value>,
    cache_control: Option<Value>,
    publish_url: Option<Value>,
    // Where the index's files download from; the packages are still its own.
    artifact_base_url: Option<Value>,
    // Which of the index's versions uv takes, by date or hash; not where
    // its packages come from.
    exclude_newer: Option<Value>,
    exclude_newer_package: Option<Value>,
    hash_algorithm: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum UvFormat {
    #[default]
    Simple,
    Flat,
}

/// A uv source. Its keys are uv 0.13.12's, checked against uv's own list.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
struct UvSource {
    index: Option<String>,
    git: Option<Value>,
    url: Option<Value>,
    path: Option<Value>,
    workspace: Option<Value>,
    subdirectory: Option<Value>,
    rev: Option<Value>,
    tag: Option<Value>,
    branch: Option<Value>,
    lfs: Option<Value>,
    editable: Option<Value>,
    package: Option<Value>,
    marker: Option<Value>,
    extra: Option<Value>,
    group: Option<Value>,
}

/// The keys of a uv source, for the test against uv's own list.
pub const UV_SOURCE_KEYS: &[&str] = &[
    "index",
    "git",
    "url",
    "path",
    "workspace",
    "subdirectory",
    "rev",
    "tag",
    "branch",
    "lfs",
    "editable",
    "package",
    "marker",
    "extra",
    "group",
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UvWorkspace {
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

/// Poetry's table; keys other than these do not name sources.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Poetry {
    #[serde(default)]
    source: Vec<PoetrySource>,
    #[serde(default)]
    dependencies: BTreeMap<String, PoetryDependency>,
    #[serde(default)]
    dev_dependencies: BTreeMap<String, PoetryDependency>,
    #[serde(default)]
    group: BTreeMap<String, PoetryGroup>,
}

/// A Poetry source, with Poetry 2.5.1's keys (checked against its schema).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
struct PoetrySource {
    name: String,
    url: Option<String>,
    priority: Option<PoetryPriority>,
    links: Option<bool>,
    indexed: Option<bool>,
}

/// The keys of a Poetry source, for the test against Poetry's schema.
pub const POETRY_SOURCE_KEYS: &[&str] = &["name", "url", "priority", "links", "indexed"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PoetryPriority {
    Primary,
    Supplemental,
    Explicit,
}

#[derive(Debug, Deserialize)]
struct PoetryGroup {
    #[serde(default)]
    dependencies: BTreeMap<String, PoetryDependency>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
enum PoetryDependency {
    Version(String),
    One(Box<PoetrySpec>),
    Many(Vec<PoetrySpec>),
}

/// A Poetry dependency table, with every key Poetry 2.5.1's schema allows.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
struct PoetrySpec {
    source: Option<String>,
    version: Option<Value>,
    python: Option<Value>,
    platform: Option<Value>,
    markers: Option<Value>,
    optional: Option<Value>,
    extras: Option<Value>,
    allow_prereleases: Option<Value>,
    allows_prereleases: Option<Value>,
    develop: Option<Value>,
    git: Option<Value>,
    branch: Option<Value>,
    rev: Option<Value>,
    tag: Option<Value>,
    subdirectory: Option<Value>,
    path: Option<Value>,
    file: Option<Value>,
    url: Option<Value>,
}

/// The keys of a Poetry dependency table, for the test against its schema.
pub const POETRY_DEPENDENCY_KEYS: &[&str] = &[
    "source",
    "version",
    "python",
    "platform",
    "markers",
    "optional",
    "extras",
    "allow-prereleases",
    "allows-prereleases",
    "develop",
    "git",
    "branch",
    "rev",
    "tag",
    "subdirectory",
    "path",
    "file",
    "url",
];

/// PDM's table. `source` and `resolution` can name an index; every other
/// key PDM 2.29.8 reads (`build`, `workspace`, `dev-dependencies`,
/// `distribution`, `package-type`, `package-dir`, `lock`, `scripts`,
/// `plugins`, `options`, `ignore_package_warnings`, and pdm-backend's) cannot.
#[derive(Debug, Deserialize)]
struct Pdm {
    #[serde(default)]
    source: Vec<PdmSource>,
    resolution: Option<PdmResolution>,
}

/// A PDM source, with PDM 2.29.8's keys (its `RepositoryConfig`, checked
/// against the real PDM).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
struct PdmSource {
    name: String,
    url: Option<String>,
    username: Option<Value>,
    password: Option<Value>,
    verify_ssl: Option<Value>,
    #[serde(rename = "type")]
    kind: Option<PdmSourceType>,
    ca_certs: Option<Value>,
    client_cert: Option<Value>,
    client_key: Option<Value>,
    // Narrow which packages PDM searches the source for; the Count counts
    // the source for every package, which can only make a lookup ambiguous.
    #[serde(default)]
    include_packages: Vec<String>,
    #[serde(default)]
    exclude_packages: Vec<String>,
}

/// The keys of a PDM source, for the test against PDM's own.
pub const PDM_SOURCE_KEYS: &[&str] = &[
    "name",
    "url",
    "username",
    "password",
    "verify_ssl",
    "type",
    "ca_certs",
    "client_cert",
    "client_key",
    "include_packages",
    "exclude_packages",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PdmSourceType {
    Index,
    FindLinks,
}

/// `[tool.pdm.resolution]`: only `overrides` can take a package from
/// somewhere else, when it names a URL or path rather than a version.
#[derive(Debug, Deserialize)]
struct PdmResolution {
    #[serde(default)]
    overrides: BTreeMap<String, String>,
}

/// The `pypi` settings of PDM's project configuration, `pdm.toml`; its other
/// tables configure PDM itself. The keys are PDM 2.29.8's `pypi.*` settings,
/// checked against the real PDM, and every other table under `pypi` is a
/// source by name.
#[derive(Debug, Default, Deserialize)]
struct PdmConfig {
    #[serde(default)]
    pypi: PdmPypi,
}

#[derive(Debug, Default, Deserialize)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
struct PdmPypi {
    url: Option<String>,
    verify_ssl: Option<Value>,
    username: Option<Value>,
    password: Option<Value>,
    ca_certs: Option<Value>,
    client_cert: Option<Value>,
    client_key: Option<Value>,
    json_api: Option<Value>,
    #[serde(default)]
    ignore_stored_index: bool,
    #[serde(flatten)]
    sources: BTreeMap<String, Strict<PdmStored>>,
}

/// The `pypi.*` settings PDM's configuration accepts, for the test against
/// PDM's own list.
pub const PDM_PYPI_KEYS: &[&str] = &[
    "url",
    "verify_ssl",
    "username",
    "password",
    "ca_certs",
    "client_cert",
    "client_key",
    "json_api",
    "ignore_stored_index",
];

/// A source PDM's configuration stores by name: a PDM source without its
/// name.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
struct PdmStored {
    url: Option<String>,
    username: Option<Value>,
    password: Option<Value>,
    verify_ssl: Option<Value>,
    #[serde(rename = "type")]
    kind: Option<PdmSourceType>,
    ca_certs: Option<Value>,
    client_cert: Option<Value>,
    client_key: Option<Value>,
    #[serde(default)]
    include_packages: Vec<String>,
    #[serde(default)]
    exclude_packages: Vec<String>,
}

/// PDM's legacy project configuration, which it still reads over
/// `pdm.toml`; the Count does not, so a project that has one holds.
pub const PDM_LEGACY_CONFIG: &str = ".pdm.toml";

/// One index PDM searches for a project, by the name PDM gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdmIndex {
    pub name: String,
    pub url: String,
    /// A `find_links` source: a page of links, not an index.
    pub find_links: bool,
}

/// The indexes PDM 2.29.8 searches for the project `pyproject` describes,
/// with `pdm_toml` its project configuration, as its `Project.sources`
/// merges them: each `[[tool.pdm.source]]` by name, filled in from the
/// configuration's source of the same name; unless the configuration sets
/// `pypi.ignore_stored_index`, every other stored source too and the
/// default index (`pypi.url`, PyPI unless set) first, which a source named
/// `pypi`, declared or stored, takes the place of (filled in from it where
/// it sets no URL). `None` when either file is not one PDM reads.
pub fn pdm_indexes(pyproject: &str, pdm_toml: Option<&str>) -> Option<Vec<PdmIndex>> {
    let tools = toml_edit::de::from_str::<Value>(pyproject)
        .ok()
        .and_then(|value| serde_json::from_value::<PyprojectFile>(value).ok())?
        .tool
        .0?;
    let pdm = match tools.pdm {
        Some(Strict(Some(pdm))) => Some(pdm),
        Some(Strict(None)) => return None,
        None => None,
    };
    let config = match pdm_toml {
        Some(text) => toml_edit::de::from_str::<Value>(text)
            .ok()
            .and_then(|value| serde_json::from_value::<PdmConfig>(value).ok())?,
        None => PdmConfig::default(),
    };
    pdm_effective(pdm.as_ref(), &config)
}

fn pdm_effective(pdm: Option<&Pdm>, config: &PdmConfig) -> Option<Vec<PdmIndex>> {
    let mut stored = BTreeMap::new();
    for (name, source) in &config.pypi.sources {
        stored.insert(name.as_str(), source.0.as_ref()?);
    }
    let index = |name: &str, url: Option<&str>, kind: Option<PdmSourceType>| {
        Some(PdmIndex {
            name: name.to_owned(),
            url: url?.to_owned(),
            find_links: kind == Some(PdmSourceType::FindLinks),
        })
    };
    let default_url = config
        .pypi
        .url
        .as_deref()
        .unwrap_or("https://pypi.org/simple");
    let include_stored = !config.pypi.ignore_stored_index;
    let mut out: Vec<PdmIndex> = Vec::new();
    let declared = pdm.map_or(&[][..], |pdm| pdm.source.as_slice());
    for source in declared {
        let fill = stored.get(source.name.as_str());
        let url = source
            .url
            .as_deref()
            .or_else(|| fill.and_then(|s| s.url.as_deref()))
            .or_else(|| (source.name == "pypi").then_some(default_url));
        let kind = source.kind.or_else(|| fill.and_then(|s| s.kind));
        // A later source of the same name takes the earlier one's place.
        out.retain(|other| other.name != source.name);
        out.extend(index(&source.name, url, kind));
    }
    if include_stored {
        for (name, source) in &stored {
            if !declared.iter().any(|s| s.name == *name) {
                // A stored source named `pypi` is the default index, filled
                // in from `pypi.url` where it sets no URL of its own.
                let url = source
                    .url
                    .as_deref()
                    .or_else(|| (*name == "pypi").then_some(default_url));
                out.extend(index(name, url, source.kind));
            }
        }
        if !declared.iter().any(|s| s.name == "pypi") && !stored.contains_key("pypi") {
            out.insert(0, index("pypi", Some(default_url), None)?);
        }
    }
    Some(out)
}

/// Rye's table: only `sources` names an index; Rye's other settings
/// (`managed`, `virtual`, `dev-dependencies`, `excluded-dependencies`,
/// `universal`, `generate-hashes`, `lock-with-sources`, `scripts`,
/// `workspace`) do not.
#[derive(Debug, Deserialize)]
struct Rye {
    #[serde(default)]
    sources: Vec<RyeSource>,
}

/// A Rye source, with the keys Rye 0.44 documents.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
struct RyeSource {
    name: String,
    url: String,
    #[serde(rename = "type", default)]
    kind: RyeSourceType,
    username: Option<Value>,
    password: Option<Value>,
    verify_ssl: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum RyeSourceType {
    #[default]
    Index,
    FindLinks,
}

/// Pixi's PyPI options, in any feature or target: the indexes and link
/// pages its PyPI dependencies come from. The keys are the ones Pixi 0.86.0
/// accepts in `pypi-options` (its error for an unknown key lists them); the
/// others do not move a package. Conda channels are not read: the Count
/// looks up no conda package.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
struct PixiOptions {
    index_url: Option<String>,
    #[serde(default)]
    extra_index_urls: Vec<String>,
    #[serde(default)]
    find_links: Vec<PixiFindLinks>,
    no_build_isolation: Option<Value>,
    index_strategy: Option<Value>,
    no_build: Option<Value>,
    no_binary: Option<Value>,
    prerelease_mode: Option<Value>,
    dependency_overrides: Option<BTreeMap<String, Value>>,
    skip_wheel_filename_check: Option<Value>,
}

/// The keys of Pixi's `pypi-options`.
pub const PIXI_OPTIONS_KEYS: &[&str] = &[
    "index-url",
    "extra-index-urls",
    "find-links",
    "no-build-isolation",
    "index-strategy",
    "no-build",
    "no-binary",
    "prerelease-mode",
    "dependency-overrides",
    "skip-wheel-filename-check",
];

/// A Pixi `find-links` entry: a URL or a local path.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(
    dead_code,
    reason = "fields that are never read exist so their keys are accepted"
)]
struct PixiFindLinks {
    url: Option<String>,
    path: Option<String>,
}

/// The pip and uv variables a Hatch environment can set that name an
/// index, and how each lists its values.
const HATCH_INDEX_VARIABLES: &[(&str, Listed)] = &[
    ("PIP_INDEX_URL", Listed::One(Kind::Index)),
    ("PIP_EXTRA_INDEX_URL", Listed::Spaced(Kind::Index)),
    ("PIP_FIND_LINKS", Listed::Spaced(Kind::Links)),
    ("UV_INDEX_URL", Listed::One(Kind::Index)),
    ("UV_DEFAULT_INDEX", Listed::One(Kind::Index)),
    ("UV_EXTRA_INDEX_URL", Listed::Spaced(Kind::Index)),
    ("UV_INDEX", Listed::Spaced(Kind::Index)),
    ("UV_FIND_LINKS", Listed::Comma(Kind::Links)),
];

/// pip and uv variables a Hatch environment may set that do not choose
/// where a package comes from.
const HATCH_IRRELEVANT_VARIABLES: &[&str] = &[
    "PIP_DISABLE_PIP_VERSION_CHECK",
    "PIP_NO_CACHE_DIR",
    "PIP_CACHE_DIR",
    "PIP_PRE",
    "PIP_ONLY_BINARY",
    "PIP_NO_BINARY",
    "PIP_PREFER_BINARY",
    "PIP_TIMEOUT",
    "PIP_RETRIES",
    "PIP_PROGRESS_BAR",
    "PIP_QUIET",
    "PIP_VERBOSE",
    "PIP_NO_INPUT",
    "PIP_REQUIRE_VIRTUALENV",
    "PIP_NO_BUILD_ISOLATION",
    "PIP_TRUSTED_HOST",
    "UV_NO_CACHE",
    "UV_CACHE_DIR",
    "UV_PRERELEASE",
    "UV_RESOLUTION",
    "UV_INDEX_STRATEGY",
    "UV_HTTP_TIMEOUT",
    "UV_NO_BUILD_ISOLATION",
    "UV_COMPILE_BYTECODE",
    "UV_LINK_MODE",
    "UV_NO_PROGRESS",
    "UV_CONCURRENT_DOWNLOADS",
    "UV_CONCURRENT_BUILDS",
    "UV_CONCURRENT_INSTALLS",
    "UV_INSECURE_HOST",
    "UV_NATIVE_TLS",
];

#[derive(Debug, Clone, Copy)]
enum Kind {
    Index,
    Links,
}

#[derive(Debug, Clone, Copy)]
enum Listed {
    One(Kind),
    Spaced(Kind),
    Comma(Kind),
}

/// The tools' tables of a `pyproject.toml`.
#[derive(Debug, Default, Deserialize)]
struct Tools {
    uv: Option<Strict<UvSettings>>,
    poetry: Option<Strict<Poetry>>,
    pdm: Option<Strict<Pdm>>,
    rye: Option<Strict<Rye>>,
    pixi: Option<Value>,
    hatch: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct PyprojectFile {
    #[serde(default)]
    tool: Strict<Tools>,
}

impl Default for Strict<Tools> {
    fn default() -> Self {
        Self(Some(Tools::default()))
    }
}

/// A configuration file: read, or present but not understood.
enum Loaded<T> {
    Read(T),
    Unreadable,
}

fn load<T: DeserializeOwned>(files: &Files, path: &str) -> Option<Loaded<T>> {
    // An unread file is present but not understood.
    let read = files
        .get(path)?
        .read()
        .ok()
        .and_then(|text| toml_edit::de::from_str::<Value>(text).ok())
        .and_then(|value| serde_json::from_value(value).ok());
    Some(read.map_or(Loaded::Unreadable, Loaded::Read))
}

fn join(dir: &str, leaf: &str) -> String {
    if dir.is_empty() {
        leaf.to_owned()
    } else {
        format!("{dir}/{leaf}")
    }
}

/// The directory of `path` and those above it, nearest first.
fn ancestors(path: &str) -> Vec<&str> {
    let mut dirs = vec![path.rsplit_once('/').map_or("", |(dir, _)| dir)];
    while let Some(&dir) = dirs.last()
        && !dir.is_empty()
    {
        dirs.push(dir.rsplit_once('/').map_or("", |(parent, _)| parent));
    }
    dirs
}

fn unreadable(what: impl std::fmt::Display) -> Named {
    Named::Unusable(format!("{what} the Count cannot read"))
}

fn find_links(url: &str) -> Named {
    Named::Unusable(format!("--find-links {}", crate::redacted(url)))
}

/// Where the packages of one `pyproject.toml` come from, and the lockfile
/// whose versions are its current ones.
pub(crate) struct Discovery {
    pub origins: Origins,
    pub resolved_lock: Option<String>,
}

/// What applies to the `pyproject.toml` at `path`: the indexes configured at
/// or above it, the lockfiles uv and Poetry would read for it, and anything
/// the Count cannot read.
pub(crate) fn discover(path: &str, files: &Files) -> Discovery {
    let dirs = ancestors(path);
    let mut origins = Origins::default();
    let mut pyprojects: Vec<(&str, Loaded<PyprojectFile>)> = Vec::new();
    for dir in &dirs {
        let file = join(dir, "pyproject.toml");
        if let Some(loaded) = load(files, &file) {
            match &loaded {
                Loaded::Read(PyprojectFile {
                    tool: Strict(Some(tools)),
                }) => {
                    project_settings(tools, &file, &mut origins);
                }
                _ => origins.uncertain.push(unreadable(&file)),
            }
            pyprojects.push((dir, loaded));
        }
        let file = join(dir, "uv.toml");
        match load::<Strict<UvSettings>>(files, &file) {
            Some(Loaded::Read(Strict(Some(settings)))) => {
                uv_settings(&settings, &file, &mut origins);
            }
            Some(_) => origins.uncertain.push(unreadable(&file)),
            None => {}
        }
        let file = join(dir, "pdm.toml");
        match load::<PdmConfig>(files, &file) {
            Some(Loaded::Read(config)) => pdm_config(&config, &file, &mut origins),
            Some(Loaded::Unreadable) => origins.uncertain.push(unreadable(&file)),
            None => {}
        }
        // PDM 2.29.8 still reads the legacy `.pdm.toml` over `pdm.toml`,
        // one key at a time through its config setter, which rewrites
        // `pdm.toml` and fails on a stored source. The Count does not
        // reproduce that, so neither file decides where a package comes
        // from while it is there.
        let file = join(dir, PDM_LEGACY_CONFIG);
        if files.contains_key(&file) {
            origins.uncertain.push(unreadable(&file));
        }
        for (leaf, read) in [
            ("pixi.toml", pixi_settings as fn(&Value, &str, &mut Origins)),
            ("hatch.toml", hatch_settings),
        ] {
            let file = join(dir, leaf);
            match load::<Value>(files, &file) {
                Some(Loaded::Read(value)) => read(&value, &file, &mut origins),
                Some(Loaded::Unreadable) => origins.uncertain.push(unreadable(&file)),
                None => {}
            }
        }
    }
    let project_dir = dirs[0];
    // uv locks a workspace at its root: the nearest one whose `members` name
    // the project and whose `exclude` leaves it in. A member's own `uv.lock`
    // is left over from before it joined.
    let workspace = |dir: &str| -> Option<&UvWorkspace> {
        pyprojects.iter().find_map(|(d, loaded)| match loaded {
            Loaded::Read(PyprojectFile {
                tool: Strict(Some(tools)),
            }) if *d == dir => tools.uv.as_ref()?.0.as_ref()?.workspace.as_ref(),
            _ => None,
        })
    };
    let root = dirs
        .iter()
        .find_map(|dir| Some((*dir, workspace(dir)?)))
        .and_then(|(dir, workspace)| {
            if dir == project_dir {
                return Some(dir);
            }
            let member = project_dir
                .strip_prefix(dir)
                .map_or(project_dir, |rest| rest.trim_start_matches('/'));
            match membership(workspace, member) {
                Some(true) => Some(dir),
                Some(false) => None,
                None => {
                    origins.uncertain.push(unreadable(format!(
                        "workspace globs in {}",
                        join(dir, "pyproject.toml")
                    )));
                    None
                }
            }
        });
    let uv_lock = join(root.unwrap_or(project_dir), "uv.lock");
    let poetry_lock = join(project_dir, "poetry.lock");
    let pdm_lock = join(project_dir, "pdm.lock");
    let pylock = join(project_dir, "pylock.toml");
    for (lock, format) in [
        (&uv_lock, LockFormat::Uv),
        (&poetry_lock, LockFormat::Poetry),
        (&pdm_lock, LockFormat::Pdm),
        (&pylock, LockFormat::Pylock),
    ] {
        if let Some(text) = files.get(lock) {
            match text.read().ok().and_then(|text| locked(text, format)) {
                Some(recorded) => origins.locks.push(recorded),
                None => origins.uncertain.push(unreadable(lock)),
            }
        }
    }
    let resolved_lock = [&uv_lock, &poetry_lock, &pdm_lock, &pylock]
        .into_iter()
        .find(|lock| files.contains_key(*lock))
        .cloned();
    // A project PDM locks takes its packages from the indexes PDM searches,
    // which `pdm.lock` does not record: those, and no others, are where a
    // package may come from.
    if resolved_lock.as_deref() == Some(pdm_lock.as_str()) {
        let pyproject = files
            .get(&join(project_dir, "pyproject.toml"))
            .and_then(|text| text.read().ok());
        let pdm_toml = files.get(&join(project_dir, "pdm.toml"));
        let pdm_toml = match pdm_toml.map(|text| text.read()) {
            Some(Ok(text)) => Some(Some(text)),
            Some(Err(_)) => None,
            None => Some(None),
        };
        if let (Some(pyproject), Some(pdm_toml)) = (pyproject, pdm_toml)
            && let Some(indexes) = pdm_indexes(pyproject, pdm_toml)
        {
            origins.candidates = Some(indexes.iter().map(pdm_named).collect());
        }
    }
    Discovery {
        origins,
        resolved_lock,
    }
}

/// The index settings of one `pyproject.toml`'s tool tables.
fn project_settings(tools: &Tools, file: &str, origins: &mut Origins) {
    match tools.uv.as_ref() {
        Some(Strict(Some(settings))) => uv_settings(settings, file, origins),
        Some(Strict(None)) => origins
            .uncertain
            .push(unreadable(format!("[tool.uv] in {file}"))),
        None => {}
    }
    match tools.poetry.as_ref() {
        Some(Strict(Some(poetry))) => poetry_settings(poetry, origins),
        Some(Strict(None)) => origins
            .uncertain
            .push(unreadable(format!("[tool.poetry] in {file}"))),
        None => {}
    }
    match tools.pdm.as_ref() {
        Some(Strict(Some(pdm))) => pdm_settings(pdm, file, origins),
        Some(Strict(None)) => origins
            .uncertain
            .push(unreadable(format!("[tool.pdm] in {file}"))),
        None => {}
    }
    match tools.rye.as_ref() {
        Some(Strict(Some(rye))) => {
            origins
                .configured
                .extend(rye.sources.iter().map(|source| match source.kind {
                    RyeSourceType::Index => super::named(&source.url),
                    RyeSourceType::FindLinks => find_links(&source.url),
                }));
        }
        Some(Strict(None)) => origins
            .uncertain
            .push(unreadable(format!("[tool.rye] in {file}"))),
        None => {}
    }
    if let Some(pixi) = &tools.pixi {
        pixi_settings(pixi, file, origins);
    }
    if let Some(hatch) = &tools.hatch {
        hatch_settings(hatch, file, origins);
    }
}

/// What a PDM index names: a `find_links` page is no index the Count reads.
fn pdm_named(index: &PdmIndex) -> Named {
    if index.find_links {
        find_links(&index.url)
    } else {
        super::named(&index.url)
    }
}

/// The indexes `[tool.pdm]` configures: each source with a URL (one
/// without takes it from PDM's configuration, read on its own, or is the
/// default index), and an override that names a URL or path.
fn pdm_settings(pdm: &Pdm, file: &str, origins: &mut Origins) {
    for source in &pdm.source {
        let Some(url) = &source.url else {
            continue;
        };
        origins.configured.push(pdm_named(&PdmIndex {
            name: source.name.clone(),
            url: url.clone(),
            find_links: source.kind == Some(PdmSourceType::FindLinks),
        }));
    }
    let overrides = pdm.resolution.as_ref().map(|r| &r.overrides);
    if overrides
        .into_iter()
        .flatten()
        .any(|(_, value)| pdm_direct(value))
    {
        origins.configured.push(Named::Unusable(format!(
            "a PDM override naming a URL or path in {file}"
        )));
    }
}

/// Whether a `[tool.pdm.resolution.overrides]` value can take its package
/// from somewhere other than an index. PDM 2.29.8
/// (`get_requirement_from_override`) reads a value with a URL scheme as a
/// direct reference; then one `packaging`'s `SpecifierSet` accepts as
/// specifiers, `===` with any string included; and anything else as
/// `name==value`, which is a version or else a path requirement. A value is
/// an index release only when it has no scheme and is a specifier set or a
/// version; every other one is a URL, a path, or a form PDM rejects.
fn pdm_direct(value: &str) -> bool {
    url_scheme(value)
        || !(specifier_set(value)
            || pep440_rs::VersionSpecifier::from_str(&format!("=={value}")).is_ok())
}

/// Whether Python's `urlparse` finds a scheme in `value` (CPython 3.12):
/// after leading C0 controls and spaces are stripped and tabs and newlines
/// removed, a letter and then letters, digits, `+`, `-` or `.` up to the
/// first `:`. Older CPythons find a scheme in no other value.
fn url_scheme(value: &str) -> bool {
    let value: String = value
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    value.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// Whether `packaging`'s `SpecifierSet` accepts `value`: comma-separated
/// specifiers, empty ones skipped, where `===` takes any string without
/// whitespace, `;` or `)`. That string is taken as printable ASCII only,
/// and other operators by `pep440_rs`, so a value this accepts PDM reads as
/// specifiers or rejects.
fn specifier_set(value: &str) -> bool {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .all(|item| match item.strip_prefix("===") {
            Some(arbitrary) => arbitrary
                .trim_start()
                .chars()
                .all(|c| c.is_ascii_graphic() && !matches!(c, ';' | ')')),
            None => pep440_rs::VersionSpecifier::from_str(item).is_ok(),
        })
}

/// The indexes PDM's project configuration stores: the default index and
/// each source by name.
fn pdm_config(config: &PdmConfig, file: &str, origins: &mut Origins) {
    origins
        .configured
        .extend(config.pypi.url.as_deref().map(super::named));
    for (name, source) in &config.pypi.sources {
        match &source.0 {
            Some(source) => origins.configured.extend(source.url.as_ref().map(|url| {
                pdm_named(&PdmIndex {
                    name: name.clone(),
                    url: url.clone(),
                    find_links: source.kind == Some(PdmSourceType::FindLinks),
                })
            })),
            None => origins.uncertain.push(unreadable(format!(
                "{} in {file}",
                setting("PDM source", name)
            ))),
        }
    }
}

/// The indexes Pixi settings name, in `[tool.pixi]` or `pixi.toml`: every
/// `pypi-options` table, in any feature or target, and every PyPI
/// dependency pinned to an index.
fn pixi_settings(pixi: &Value, file: &str, origins: &mut Origins) {
    match pixi {
        Value::Object(map) => {
            for (key, value) in map {
                match key.as_str() {
                    "pypi-options" => match serde_json::from_value::<PixiOptions>(value.clone()) {
                        Ok(options) => {
                            let configured = &mut origins.configured;
                            configured.extend(options.index_url.as_deref().map(super::named));
                            configured
                                .extend(options.extra_index_urls.iter().map(|u| super::named(u)));
                            configured.extend(
                                options
                                    .find_links
                                    .iter()
                                    .filter_map(|links| links.url.as_deref())
                                    .map(find_links),
                            );
                        }
                        Err(_) => origins
                            .uncertain
                            .push(unreadable(format!("Pixi PyPI options in {file}"))),
                    },
                    "pypi-dependencies" => {
                        for dependency in value.as_object().into_iter().flat_map(|m| m.values()) {
                            match dependency.get("index") {
                                Some(Value::String(index)) => {
                                    origins.configured.push(super::named(index));
                                }
                                Some(_) => origins.uncertain.push(unreadable(format!(
                                    "a Pixi PyPI dependency's index in {file}"
                                ))),
                                None => {}
                            }
                        }
                    }
                    _ => pixi_settings(value, file, origins),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                pixi_settings(item, file, origins);
            }
        }
        _ => {}
    }
}

/// The indexes a Hatch environment gives pip or uv through its variables,
/// in `[tool.hatch]` or `hatch.toml`: every `env-vars` table, and every
/// `{ key, value }` entry an override lists, in any environment. A pip or
/// uv variable the Count does not know, or one whose value is not plain
/// text, could move any package.
fn hatch_settings(hatch: &Value, file: &str, origins: &mut Origins) {
    fn variable(name: &str, value: Option<&Value>, file: &str, origins: &mut Origins) {
        if !(name.starts_with("PIP_") || name.starts_with("UV_")) {
            return;
        }
        if HATCH_IRRELEVANT_VARIABLES.contains(&name) {
            return;
        }
        let Some((_, listed)) = HATCH_INDEX_VARIABLES
            .iter()
            .find(|(known, _)| *known == name)
        else {
            origins.uncertain.push(unreadable(format!(
                "{} in {file}",
                setting("Hatch environment variable", name)
            )));
            return;
        };
        let Some(Value::String(text)) = value else {
            origins.uncertain.push(unreadable(format!(
                "{} in {file}",
                setting("Hatch environment variable", name)
            )));
            return;
        };
        let (kind, values): (Kind, Vec<&str>) = match listed {
            Listed::One(kind) => (*kind, vec![text.trim()]),
            Listed::Spaced(kind) => (*kind, text.split_whitespace().collect()),
            Listed::Comma(kind) => (*kind, text.split([',', ' ']).collect()),
        };
        for value in values.into_iter().filter(|v| !v.is_empty()) {
            // uv names an index `name=url`; a URL's own `=` comes after
            // its scheme.
            let value = match value.split_once('=') {
                Some((name, url)) if !name.contains("://") => url,
                _ => value,
            };
            origins.configured.push(match kind {
                Kind::Index => super::named(value),
                Kind::Links => find_links(value),
            });
        }
    }
    match hatch {
        Value::Object(map) => {
            for (key, value) in map {
                if key == "pip-install-flags" {
                    origins
                        .uncertain
                        .push(unreadable(format!("Hatch installer flags in {file}")));
                } else if key == "env-vars" {
                    match value {
                        Value::Object(vars) => {
                            for (name, value) in vars {
                                variable(name, Some(value), file, origins);
                            }
                        }
                        Value::Array(entries) => {
                            for entry in entries {
                                match entry.get("key").and_then(Value::as_str) {
                                    Some(name) => {
                                        variable(name, entry.get("value"), file, origins);
                                    }
                                    None => {
                                        if let Value::String(entry) = entry {
                                            let (name, value) =
                                                entry.split_once('=').unwrap_or((entry, ""));
                                            variable(
                                                name,
                                                Some(&Value::String(value.to_owned())),
                                                file,
                                                origins,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                } else {
                    hatch_settings(value, file, origins);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                hatch_settings(item, file, origins);
            }
        }
        _ => {}
    }
}

/// A `kind` of setting named `name`: with the name when it is plainly one,
/// as "a `kind`" otherwise.
fn setting(kind: &str, name: &str) -> String {
    crate::origins::shown(name).map_or_else(|| format!("a {kind}"), |name| format!("{kind} {name}"))
}

/// The indexes and other sources one uv settings table configures, `[pip]`
/// included, since `uv pip` reads it for the project too.
fn uv_settings(settings: &UvSettings, file: &str, origins: &mut Origins) {
    for key in settings.rest.keys() {
        if !UV_IRRELEVANT.contains(&key.as_str()) {
            origins.uncertain.push(unreadable(format!(
                "{} in {file}",
                setting("uv setting", key)
            )));
        }
    }
    let configured = &mut origins.configured;
    configured.extend(settings.index.iter().map(uv_index));
    configured.extend(settings.index_url.as_deref().map(super::named));
    configured.extend(settings.extra_index_url.iter().map(|u| super::named(u)));
    configured.extend(settings.find_links.iter().map(|u| find_links(u)));
    if settings.no_index {
        configured.push(Named::Unusable("uv --no-index".into()));
    }
    if settings.torch_backend.is_some() {
        configured.push(Named::Unusable(
            "uv torch-backend, which routes packages to PyTorch's indexes".into(),
        ));
    }
    // A source that names git, a path, a URL or a workspace member says the
    // package comes from no index; one that names an index leaves it to the
    // lockfile.
    for (package, sources) in &settings.sources {
        let outside = sources.items().iter().all(|source| {
            source.index.is_none()
                && (source.git.is_some()
                    || source.url.is_some()
                    || source.path.is_some()
                    || source.workspace.is_some())
        });
        if outside {
            origins.outside.insert(patchula_words::pep503(package));
        } else {
            origins
                .configured
                .push(Named::Unusable(format!("[tool.uv.sources] in {file}")));
        }
    }
    let configured = &mut origins.configured;
    if settings
        .override_dependencies
        .iter()
        .chain(&settings.constraint_dependencies)
        .any(|requirement| direct_reference(requirement).is_some())
    {
        configured.push(Named::Unusable(format!(
            "an override naming a URL in {file}"
        )));
    }
    if let Some(pip) = &settings.pip {
        for key in pip.rest.keys() {
            if !UV_PIP_IRRELEVANT.contains(&key.as_str()) {
                origins.uncertain.push(unreadable(format!(
                    "{} in {file}",
                    setting("uv pip setting", key)
                )));
            }
        }
        let configured = &mut origins.configured;
        configured.extend(pip.index_url.as_deref().map(super::named));
        configured.extend(pip.extra_index_url.iter().map(|u| super::named(u)));
        configured.extend(pip.find_links.iter().map(|u| find_links(u)));
        if pip.no_index {
            configured.push(Named::Unusable("uv pip --no-index".into()));
        }
        if pip.torch_backend.is_some() {
            configured.push(Named::Unusable("uv pip torch-backend".into()));
        }
    }
}

/// The sources Poetry's table configures: its sources, and dependencies
/// pinned to one or taken from git, a path or a URL.
fn poetry_settings(poetry: &Poetry, origins: &mut Origins) {
    for source in &poetry.source {
        origins.configured.push(match (&source.url, source.links) {
            (Some(url), Some(true)) => find_links(url),
            (Some(url), _) => super::named(url),
            (None, _) if source.name.eq_ignore_ascii_case("pypi") => Named::Public,
            (None, _) => Named::Unusable(format!(
                "{} without a URL",
                setting("Poetry source", &source.name)
            )),
        });
    }
    let groups = poetry.group.values().map(|g| &g.dependencies);
    let pinned = [&poetry.dependencies, &poetry.dev_dependencies]
        .into_iter()
        .chain(groups)
        .flat_map(|dependencies| dependencies.values())
        .flat_map(|dependency| match dependency {
            PoetryDependency::Version(_) => &[][..],
            PoetryDependency::One(spec) => std::slice::from_ref(spec.as_ref()),
            PoetryDependency::Many(specs) => specs.as_slice(),
        })
        .any(|spec| {
            spec.source
                .as_deref()
                .is_some_and(|name| !name.eq_ignore_ascii_case("pypi"))
                || spec.git.is_some()
                || spec.path.is_some()
                || spec.file.is_some()
                || spec.url.is_some()
        });
    if pinned {
        origins.configured.push(Named::Unusable(
            "Poetry dependencies pinned to a source".into(),
        ));
    }
}

/// Which tool's lockfile format a lock is in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LockFormat {
    Uv,
    Poetry,
    /// `pdm.lock`, which records no index: it decides nothing, but must
    /// parse.
    Pdm,
    /// A PEP 751 `pylock.toml`, which records each package's index.
    Pylock,
}

/// What a lockfile records of each package, by normalised name; none when
/// it does not parse, in which case it could record anything.
fn locked(text: &str, format: LockFormat) -> Option<BTreeMap<String, Origin>> {
    let doc = text.parse::<toml_edit::Document<String>>().ok()?;
    let mut origins = BTreeMap::<String, Vec<Origin>>::new();
    if format == LockFormat::Pdm {
        return Some(BTreeMap::new());
    }
    let table = if format == LockFormat::Pylock {
        "packages"
    } else {
        "package"
    };
    for entry in doc
        .get(table)
        .and_then(toml_edit::Item::as_array_of_tables)
        .into_iter()
        .flatten()
    {
        let Some(name) = entry.get("name").and_then(toml_edit::Item::as_str) else {
            continue;
        };
        let origin = match format {
            LockFormat::Pylock => pylock_entry(entry),
            _ => lock_entry(entry, format == LockFormat::Poetry),
        };
        origins
            .entry(patchula_words::pep503(name))
            .or_default()
            .push(origin);
    }
    Some(
        origins
            .into_iter()
            .filter_map(|(name, entries)| Some((name, Origin::of(entries)?)))
            .collect(),
    )
}

/// Where one lockfile entry says its package came from. Entries for one
/// package that disagree, as a forked uv resolution can record, are
/// ambiguous.
fn lock_entry(entry: &toml_edit::Table, poetry: bool) -> Origin {
    let Some(source) = entry.get("source") else {
        // Poetry records no source for PyPI; uv records one for every package.
        return Origin::Index(if poetry {
            Named::Public
        } else {
            Named::Unusable("a locked package without a source".into())
        });
    };
    if let Some(registry) = source.get("registry").and_then(toml_edit::Item::as_str) {
        return Origin::Index(super::named(registry));
    }
    match source.get("type").and_then(toml_edit::Item::as_str) {
        // A source the lockfile names without its URL is not PyPI's.
        Some("legacy" | "pypi") => source
            .get("url")
            .and_then(toml_edit::Item::as_str)
            .map_or_else(
                || Origin::Index(Named::Unusable("a locked source without a URL".into())),
                |url| Origin::Index(super::named(url)),
            ),
        _ => Origin::Other,
    }
}

/// Where one `pylock.toml` package says it came from: its `index`, or no
/// index at all for a VCS, directory or archive package.
fn pylock_entry(entry: &toml_edit::Table) -> Origin {
    if ["vcs", "directory", "archive"]
        .iter()
        .any(|key| entry.contains_key(key))
    {
        return Origin::Other;
    }
    match entry.get("index").and_then(toml_edit::Item::as_str) {
        Some(index) => Origin::Index(super::named(index)),
        None => Origin::Index(Named::Unusable("a locked package without an index".into())),
    }
}

/// Whether `member` (relative to the root) is in the workspace: none when
/// the globs do not compile or use syntax uv may read differently, braces,
/// or a `*` whose match depends on crossing `/`.
fn membership(workspace: &UvWorkspace, member: &str) -> Option<bool> {
    let all = workspace.members.iter().chain(&workspace.exclude);
    if all.clone().any(|glob| glob.contains(['{', '}'])) {
        return None;
    }
    let matches = |values: &[String], literal: bool| -> Option<bool> {
        Some(!values.is_empty() && globs(values, literal)?.is_match(member))
    };
    let member_in = matches(&workspace.members, true)?;
    let excluded = matches(&workspace.exclude, true)?;
    if member_in != matches(&workspace.members, false)?
        || excluded != matches(&workspace.exclude, false)?
    {
        return None;
    }
    Some(member_in && !excluded)
}

/// Workspace globs as uv joins them to the root, `./packages/*/` being
/// `packages/*`. None when one does not compile.
fn globs(values: &[String], literal_separator: bool) -> Option<globset::GlobSet> {
    let mut set = globset::GlobSetBuilder::new();
    for glob in values {
        let mut glob = glob.trim_end_matches('/');
        while let Some(rest) = glob.strip_prefix("./") {
            glob = rest;
        }
        set.add(
            globset::GlobBuilder::new(glob)
                .literal_separator(literal_separator)
                .build()
                .ok()?,
        );
    }
    set.build().ok()
}

/// The package a PEP 508 requirement takes from a URL, if it does.
pub(crate) fn direct_reference(requirement: &str) -> Option<String> {
    let name: String = requirement
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let rest = requirement.trim()[name.len()..].trim_start();
    let rest = match rest.strip_prefix('[') {
        Some(extras) => extras.split_once(']')?.1.trim_start(),
        None => rest,
    };
    (!name.is_empty() && rest.starts_with('@')).then(|| patchula_words::pep503(&name))
}

fn uv_index(index: &UvIndex) -> Named {
    match index.format {
        UvFormat::Simple => super::named(&index.url),
        UvFormat::Flat => find_links(&index.url),
    }
}
