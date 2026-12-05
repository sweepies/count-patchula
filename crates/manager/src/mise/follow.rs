//! The package sources a project's mise configuration sets for the package
//! managers mise runs as their own processes, which the Count follows rather
//! than fail the tool's lookup: the Python index list pip and uv install a
//! `pipx:` tool from, the Cargo registry `cargo install` takes a crate from,
//! and the module proxies `go install` and mise's go backend read. npm
//! registries are `super::npm_env`'s.
//!
//! Each is read from the `[env]` and `[settings]` mise merges where it runs:
//! the configurations in a folder and above it, a deeper folder's value
//! winning. mise may install the tool from its own folder or from the folder
//! of any configuration below it that governs it, so every one of those
//! places must come to the same source; where they differ, the lookup fails.
//! So does anything the Count cannot reproduce: a template, a value that is
//! not a plain string, a URL with a `$` variable, credentials or anything
//! but `https`, and a source only a file outside the repository defines.
//! Variables that relocate configuration (homes, `CARGO_HOME`, `GOENV`) stay
//! with the variables that move a tool (`super::redirected`).
use super::{config_root, governs, tool_dirs};
use crate::origins::Named;
use crate::*;
use patchula_mise::{DEFAULT_GOPROXY, Followed, PYPI_SIMPLE};
use std::cell::RefCell;
use std::collections::BTreeSet;
use toml_edit::{Document, Item};

/// Marks a configuration that sets a source variable or setting the Count
/// follows for pypi and pipx tools (`followed_key`).
pub(super) const FOLLOW_PYPI: &str = "follow:pypi";
/// The same for cargo tools.
pub(super) const FOLLOW_CARGO: &str = "follow:cargo";
/// The same for go tools.
pub(super) const FOLLOW_GO: &str = "follow:go";

/// What an `[env]` key, as written, does to the backends that read it,
/// when it is one of the keys this module reads: the backend names it
/// concerns, and the mark it leaves instead of moving them (`None` when
/// mise overrides it for the install, so it does nothing). Every other key
/// a backend reads moves its tools, as `super::env_readers` says.
///
/// - `UV_INDEX` and `PIP_INDEX_URL`: mise 2026.12.0 sets both itself, after
///   `[env]`, to the simple form of `pypi.registry_url` (`uvx_cmd` and
///   `pipx_cmd` in `src/backend/pipx.rs`).
/// - uv's default index (`UV_DEFAULT_INDEX`, `UV_INDEX_URL`), its extra
///   indexes and strategy, and pip's extra indexes (`pypi`).
/// - Cargo's default registry and any registry's index (`cargo`).
/// - Go's module proxies and private patterns (`go`).
pub(super) fn followed_key(key: &str) -> Option<(&'static [&'static str], Option<&'static str>)> {
    const PYPI: &[&str] = &["pypi", "pipx"];
    match key {
        "UV_INDEX" | "PIP_INDEX_URL" => Some((PYPI, None)),
        "UV_DEFAULT_INDEX"
        | "UV_INDEX_URL"
        | "UV_EXTRA_INDEX_URL"
        | "UV_INDEX_STRATEGY"
        | "PIP_EXTRA_INDEX_URL" => Some((PYPI, Some(FOLLOW_PYPI))),
        "CARGO_REGISTRY_DEFAULT" => Some((&["cargo"], Some(FOLLOW_CARGO))),
        "GOPROXY" | "GOPRIVATE" | "GONOPROXY" => Some((&["go"], Some(FOLLOW_GO))),
        _ => key
            .strip_prefix("CARGO_REGISTRIES_")
            .and_then(|rest| rest.strip_suffix("_INDEX"))
            .filter(|name| {
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            })
            .map(|_| (&["cargo"][..], Some(FOLLOW_CARGO))),
    }
}

/// The `[settings]` this module follows, by backend table: a table that sets
/// nothing else leaves the backend's mark (`FOLLOW_*`) rather than moving
/// its tools.
pub(super) fn followed_settings(backend: &str) -> Option<(&'static [&'static str], &'static str)> {
    match backend {
        // `pypi.registry_url`, the index mise lists and installs from, and
        // `pypi.uvx`, which picks pipx over uv.
        "pypi" => Some((&["registry_url", "uvx"], FOLLOW_PYPI)),
        // `cargo.registry_name`, which mise passes to `cargo install` as
        // `--registry`.
        "cargo" => Some((&["registry_name"], FOLLOW_CARGO)),
        _ => None,
    }
}

/// Whether the source of `followed`'s backend is one this module reads: the
/// marks a configuration leaves (`FOLLOW_*`) are left to this module only
/// for such a tool, and move any other tool of the backend.
pub(super) fn reads(mark: &str, followed: Option<Followed<'_>>) -> bool {
    matches!(
        (mark, followed),
        (FOLLOW_PYPI, Some(Followed::Pypi(_)))
            | (FOLLOW_CARGO, Some(Followed::Cargo(_)))
            | (FOLLOW_GO, Some(Followed::Go(_)))
    )
}

/// A value a configuration sets for a key this module reads.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Raw {
    Text(String),
    Bool(bool),
    /// Why the Count cannot read it.
    Unusable(String),
}

impl Raw {
    fn of(item: &Item, key: &str, config: &str) -> Self {
        match item.as_value() {
            Some(toml_edit::Value::String(value)) if value.value().contains("{{") => Raw::Unusable(
                format!("{key} in {config}, a template the Count does not render"),
            ),
            Some(toml_edit::Value::String(value)) => Raw::Text(value.value().clone()),
            Some(toml_edit::Value::Boolean(value)) => Raw::Bool(*value.value()),
            _ => Raw::Unusable(format!("{key} in {config}, which is not a plain value")),
        }
    }
}

/// What the configurations governing a tool set where mise runs from one
/// folder, merged as mise merges them.
struct Merged<'a, 'd> {
    at: &'a str,
    related: &'a [(&'a str, &'a Document<&'d str>)],
    /// The configurations a value came from, to name in a failure.
    read: &'a RefCell<BTreeSet<&'a str>>,
}

impl<'a> Merged<'a, '_> {
    /// The value at `path` below `table` (`env` or `settings`), from the
    /// deepest folder at or above `at` whose configurations set it. Two
    /// configurations of that folder that disagree make it unusable: mise
    /// orders them, and the Count does not.
    fn get(&self, table: &str, path: &[&str]) -> Option<Raw> {
        let name = format!("{table}.{}", path.join("."));
        let mut found: Option<(usize, Vec<(&str, Raw)>)> = None;
        for (config, doc) in self.related {
            let root = config_root(config).unwrap_or_default();
            if !self.at.starts_with(root) {
                continue;
            }
            let mut item = doc.get(table);
            for key in path {
                item = item.and_then(|item| item.get(key));
            }
            let Some(item) = item else {
                continue;
            };
            let raw = Raw::of(item, path.last().copied().unwrap_or_default(), config);
            match &mut found {
                Some((depth, values)) if *depth == root.len() => values.push((config, raw)),
                Some((depth, _)) if *depth > root.len() => {}
                _ => found = Some((root.len(), vec![(config, raw)])),
            }
        }
        let (_, values) = found?;
        let mut read = self.read.borrow_mut();
        read.extend(values.iter().map(|(config, _)| *config));
        let first = values[0].1.clone();
        if values.iter().all(|(_, raw)| *raw == first) {
            return Some(first);
        }
        let configs: Vec<&str> = values.iter().map(|(config, _)| *config).collect();
        Some(Raw::Unusable(format!(
            "{name} set differently in {}",
            configs.join(" and ")
        )))
    }
    fn env(&self, key: &str) -> Option<Raw> {
        self.get("env", &[key])
    }
    fn setting(&self, backend: &str, key: &str) -> Option<Raw> {
        self.get("settings", &[backend, key])
    }
    /// The text of `key` in `[env]`, or why it is unusable.
    fn env_text(&self, key: &str) -> Option<Result<String, String>> {
        self.env(key).map(|raw| text(raw, key))
    }
}

fn text(raw: Raw, key: &str) -> Result<String, String> {
    match raw {
        Raw::Text(text) => Ok(text),
        Raw::Bool(_) => Err(format!("{key}, which is not a string")),
        Raw::Unusable(reason) => Err(reason),
    }
}

/// The source the project's configuration sends the mise tool `dep` to,
/// for a backend this module reads: `None` when it sets none, so the tool
/// is looked up as any other, `Some(Named::Public)` when it names the public
/// one, and an unusable value, kept as the reason, when the Count cannot
/// reproduce it or the places mise may run from disagree.
pub(super) fn source(
    dep: &Dependency,
    configs: &[&str],
    around: &super::Around<'_>,
) -> Option<Named> {
    let followed = patchula_mise::followed(&dep.package)?;
    let dirs = tool_dirs(dep);
    let related: Vec<(&str, &Document<&str>)> = configs
        .iter()
        .filter(|config| governs(&dirs, config))
        .filter_map(|config| Some((*config, around.config(config)?)))
        .collect();
    // mise runs from the tool's own folders, or from a folder below them
    // whose configuration governs the tool.
    let mut places: BTreeSet<&str> = dirs.iter().copied().collect();
    places.extend(
        related
            .iter()
            .map(|(config, _)| config_root(config).unwrap_or_default())
            .filter(|root| dirs.iter().any(|dir| root.starts_with(*dir))),
    );
    let read = RefCell::new(BTreeSet::new());
    let mut found: Vec<Named> = Vec::new();
    for at in places {
        let merged = Merged {
            at,
            related: &related,
            read: &read,
        };
        let named = match followed {
            Followed::Npm(_) => return None,
            Followed::Pypi(_) => pypi(&dep.package, &merged),
            Followed::Cargo(_) => cargo(&merged),
            Followed::Go(path) => go(path, &merged),
        }
        .unwrap_or(Named::Public);
        if let Named::Unusable(_) = named {
            return Some(named);
        }
        if !found.contains(&named) {
            found.push(named);
        }
    }
    match found.len() {
        0 => None,
        1 if found[0] == Named::Public && read.borrow().is_empty() => None,
        1 => found.pop(),
        _ => Some(Named::Unusable(format!(
            "{} name different sources for it depending on where mise runs",
            read.borrow().iter().copied().collect::<Vec<_>>().join(", ")
        ))),
    }
}

/// The options of a `pipx:` tool's own entry that choose its index or the
/// installer: mise lists the tool from its `registry_url`, and the rest set
/// indexes, arguments or pipx for that tool alone.
const PYPI_INDEX_OPTIONS: &[&str] = &[
    "registry_url",
    "registry_index",
    "uvx",
    "uvx_args",
    "pipx_args",
    "indexes",
    "sources",
];

/// The index list uv or pip installs a `pipx:` tool's versions from, as
/// mise 2026.12.0 runs them (`src/backend/pipx.rs`), recorded as one
/// registry: a single index URL, or `<strategy>: <urls>` with the uv index
/// strategy that reproduces the installer across them
/// (`patchula_mise::python_indexes`). The Count lists the versions uv or
/// pip install from them (`Client::lookup`), which `mise install` and `mise
/// lock` take a pinned version from, though `mise ls-remote` lists the
/// first index alone.
///
/// mise lists the tool from `pypi.registry_url` (PyPI by default) and passes
/// that index's simple form to uv as `UV_INDEX` and to pip as
/// `PIP_INDEX_URL`, over whatever `[env]` sets. uv, which mise uses when it
/// is installed and `pypi.uvx` is not `false`, asks that index first, then
/// `UV_EXTRA_INDEX_URL`'s, then the default index (`UV_DEFAULT_INDEX`, else
/// `UV_INDEX_URL`, else PyPI), and installs from the first that has the
/// package; `UV_INDEX_STRATEGY`'s `unsafe-first-match` and
/// `unsafe-best-match` take every index's versions together. pip reads
/// `PIP_EXTRA_INDEX_URL` besides mise's index and takes the best version
/// across them, as `unsafe-best-match` does. With `pypi.uvx = false` only pip runs; otherwise
/// either may, depending on whether uv is installed, so pip's extra indexes
/// fail the lookup there.
fn pypi(tool: &str, merged: &Merged<'_, '_>) -> Option<Named> {
    let registry = merged.setting("pypi", "registry_url");
    let uvx = merged.setting("pypi", "uvx");
    let default = merged
        .env_text("UV_DEFAULT_INDEX")
        .map(|value| ("UV_DEFAULT_INDEX", value))
        .or_else(|| {
            merged
                .env_text("UV_INDEX_URL")
                .map(|value| ("UV_INDEX_URL", value))
        });
    let extra = merged.env_text("UV_EXTRA_INDEX_URL");
    let strategy = merged.env_text("UV_INDEX_STRATEGY");
    let pip_extra = merged.env_text("PIP_EXTRA_INDEX_URL");
    if registry.is_none()
        && uvx.is_none()
        && default.is_none()
        && extra.is_none()
        && strategy.is_none()
        && pip_extra.is_none()
    {
        return None;
    }
    let unusable = |reason: String| Some(Named::Unusable(reason));
    // Options the Count cannot read count as naming an index.
    if patchula_mise::split(tool).1.is_some()
        && patchula_mise::options(tool).is_none_or(|options| {
            options
                .iter()
                .any(|(key, _)| PYPI_INDEX_OPTIONS.contains(&key))
        })
    {
        return unusable(
            "the tool's own index options beside the project's Python index settings, which the Count does not combine".into(),
        );
    }
    let first = match registry {
        None => PYPI_SIMPLE.to_owned(),
        Some(raw) => match text(raw, "pypi.registry_url") {
            Ok(url) => match registry_index(&url) {
                Some(index) => index,
                None => {
                    return unusable(format!(
                        "pypi.registry_url names {}, which mise does not take: it needs an http or https URL with `{{}}`",
                        crate::redacted(&url)
                    ));
                }
            },
            Err(reason) => return unusable(reason),
        },
    };
    let pip_only = match uvx {
        None => false,
        Some(Raw::Bool(uvx)) => !uvx,
        Some(Raw::Unusable(reason)) => return unusable(reason),
        Some(Raw::Text(_)) => return unusable("pypi.uvx, which is not a boolean".into()),
    };
    let mut indexes = vec![("pypi.registry_url", first)];
    let words = |key: &'static str, value: Result<String, String>| {
        value.map(|value| {
            value
                .split_whitespace()
                .map(|url| (key, url.to_owned()))
                .collect::<Vec<_>>()
        })
    };
    // pip takes the best version across every index, as uv's
    // `unsafe-best-match` does.
    let strategy = if pip_only {
        if let Some(value) = pip_extra {
            match words("PIP_EXTRA_INDEX_URL", value) {
                Ok(urls) => indexes.extend(urls),
                Err(reason) => return unusable(reason),
            }
        }
        "unsafe-best-match"
    } else {
        if pip_extra.is_some() {
            return unusable(
                "PIP_EXTRA_INDEX_URL in [env]: pip takes every index's versions together and uv never reads it, and which of them mise runs depends on whether uv is installed".into(),
            );
        }
        let strategy = match strategy {
            None => "first-index",
            Some(Ok(strategy)) => match patchula_mise::INDEX_STRATEGIES
                .into_iter()
                .find(|known| *known == strategy)
            {
                Some(known) => known,
                None => {
                    return unusable(format!(
                        "UV_INDEX_STRATEGY in [env] names {}, which uv does not know",
                        crate::redacted(&strategy)
                    ));
                }
            },
            Some(Err(reason)) => return unusable(reason),
        };
        if let Some(value) = extra {
            match words("UV_EXTRA_INDEX_URL", value) {
                Ok(urls) => indexes.extend(urls),
                Err(reason) => return unusable(reason),
            }
        }
        match default {
            None => indexes.push(("PyPI", PYPI_SIMPLE.to_owned())),
            Some((key, Ok(url))) => indexes.push((key, uv_index_url(&url).to_owned())),
            Some((_, Err(reason))) => return unusable(reason),
        }
        strategy
    };
    let mut urls: Vec<String> = Vec::new();
    for (key, url) in indexes {
        let url = match crate::pypi::named(&url) {
            Named::Public => PYPI_SIMPLE.to_owned(),
            Named::Url(url) => url,
            Named::Unusable(value) => {
                return unusable(format!(
                    "{key} names {value}, where the Count cannot look a tool up"
                ));
            }
        };
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    Some(match urls.as_slice() {
        [only] if only == PYPI_SIMPLE => Named::Public,
        [only] => Named::Url(only.clone()),
        _ => Named::Url(format!("{strategy}: {}", urls.join(", "))),
    })
}

/// The URL in an index uv reads from the environment: `name=url` names it,
/// and the name changes nothing about where it fetches.
fn uv_index_url(value: &str) -> &str {
    match value.split_once('=') {
        Some((name, url))
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                && url.contains("://") =>
        {
            url
        }
        _ => value,
    }
}

/// The simple index mise 2026.12.0 hands uv and pip for a `pypi.registry_url`
/// (`get_index_url` in `src/backend/pipx.rs`), when mise takes the value
/// (`get_registry_url`: http or https, with `{}`): the URL without `{}` and
/// trailing slashes, with a PyPI JSON or simple path turned into
/// `https://pypi.org/simple`, any other `/json` into `/simple`, and `/simple`
/// added where it does not end so.
fn registry_index(registry_url: &str) -> Option<String> {
    let lower = registry_url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://"))
        || !registry_url.contains("{}")
    {
        return None;
    }
    let mut url = registry_url
        .replace("{}", "")
        .trim_end_matches('/')
        .to_owned();
    if url.contains("pypi.org") {
        if url.contains("/pypi/") {
            // `/pypi/<anything>/json` or `/pypi/<anything>/simple` at the end.
            if let Some(at) = url.rfind("/pypi/") {
                let tail = &url[at + "/pypi/".len()..];
                if let Some((middle, end)) = tail.split_once('/')
                    && !middle.contains('/')
                    && matches!(end, "json" | "simple")
                {
                    url = format!("{}/simple", &url[..at]);
                }
            }
        } else if !url.ends_with("/simple") {
            let base = url.split("/simple").next().unwrap_or(&url).to_owned();
            url = format!("{}/simple", base.trim_end_matches('/'));
        }
    } else if url.ends_with("/json") {
        url = url.replace("/json", "/simple");
    } else if !url.ends_with("/simple") {
        url = format!("{url}/simple");
    }
    Some(url)
}

/// The Cargo registry `cargo install` (and cargo-binstall, which reads the
/// same variables) takes a crate from, recorded as its sparse index
/// (`sparse+https://…/`): the registry `cargo.registry_name` names, which
/// mise passes as `--registry`, else `CARGO_REGISTRY_DEFAULT`'s, else
/// crates.io. A registry's index comes from
/// `CARGO_REGISTRIES_<NAME>_INDEX`; without it Cargo reads it from a Cargo
/// configuration, and mise runs `cargo install` in the tool's install
/// folder, outside the repository, where no configuration the Count can see
/// applies, so the lookup fails. So does a Git index, which the Count does
/// not read.
fn cargo(merged: &Merged<'_, '_>) -> Option<Named> {
    let (key, name) = match merged.setting("cargo", "registry_name") {
        Some(raw) => ("cargo.registry_name", text(raw, "cargo.registry_name")),
        None => (
            "CARGO_REGISTRY_DEFAULT",
            merged.env_text("CARGO_REGISTRY_DEFAULT")?,
        ),
    };
    let name = match name {
        Ok(name) => name,
        Err(reason) => return Some(Named::Unusable(reason)),
    };
    if name == "crates-io" {
        return Some(Named::Public);
    }
    let shown = crate::origins::shown(&name).map_or_else(
        || "a Cargo registry".to_owned(),
        |name| format!("the Cargo registry `{name}`"),
    );
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Some(Named::Unusable(format!(
            "{key} names {shown}, which Cargo does not take"
        )));
    }
    let index_key = format!(
        "CARGO_REGISTRIES_{}_INDEX",
        name.to_ascii_uppercase().replace('-', "_")
    );
    let index = match merged.env_text(&index_key) {
        None => {
            return Some(Named::Unusable(format!(
                "{key} names {shown}, whose index is not set in [env]: Cargo reads it from a configuration outside the repository, which the Count cannot see"
            )));
        }
        Some(Err(reason)) => return Some(Named::Unusable(reason)),
        Some(Ok(index)) => index,
    };
    if crate::cargo::crates_io(&index) {
        return Some(Named::Public);
    }
    Some(
        match index.strip_prefix("sparse+").and_then(crate::registry_url) {
            Some(url) => Named::Url(format!("sparse+{url}/")),
            None if index.starts_with("sparse+") => Named::Unusable(format!(
                "{index_key} names {}, where the Count cannot look a tool up",
                crate::redacted(&index["sparse+".len()..])
            )),
            None => Named::Unusable(format!(
                "{index_key} names a Git registry index, which the Count does not read: he reads Cargo's sparse protocol (`sparse+https://…`)"
            )),
        },
    )
}

/// The module proxy list a go tool is listed and installed from, recorded
/// as a `GOPROXY` value of `https` proxies, `direct` and `off`, each followed
/// by its separator (`,` moves on past a 404 or 410, `|` past any error).
/// mise 2026.12.0 lists a go tool from the proxies itself, and from version
/// control (`go list`) where none serves it and the list reaches `direct`,
/// and `go install` fetches from version control first where `direct` comes
/// before every proxy, which fails the lookup;
/// where `GOPRIVATE` or `GONOPROXY` is set it leaves the whole listing to
/// `go list`, which fetches the modules they match from version control and
/// the rest through the proxies. The Count reads module proxies only, so a
/// tool one of whose module paths those patterns match fails its lookup,
/// and so does one the proxies do not serve (`Client::lookup`).
///
/// Go also reads `GOPROXY` from the file `go env -w` writes and from its
/// distribution's `go.env`, neither of which is the repository's; the
/// variables that move them (`GOENV`, `GOROOT`, the homes) still move go
/// tools.
fn go(path: &str, merged: &Merged<'_, '_>) -> Option<Named> {
    let proxy = merged.env_text("GOPROXY");
    let private = merged.env_text("GOPRIVATE");
    let noproxy = merged.env_text("GONOPROXY");
    if proxy.is_none() && private.is_none() && noproxy.is_none() {
        return None;
    }
    let unusable = |reason: String| Some(Named::Unusable(reason));
    // Go uses GOPRIVATE where GONOPROXY is unset or empty; a value of
    // spaces is not empty.
    let patterns = match (noproxy, private) {
        (Some(Err(reason)), _) | (_, Some(Err(reason))) => return unusable(reason),
        (Some(Ok(noproxy)), _) if !noproxy.is_empty() => Some(("GONOPROXY", noproxy)),
        (_, Some(Ok(private))) if !private.is_empty() => Some(("GOPRIVATE", private)),
        _ => None,
    };
    if let Some((key, patterns)) = patterns {
        for module in patchula_mise::go_module_candidates(path) {
            match match_prefix_patterns(&patterns, module) {
                Ok(false) => {}
                Ok(true) => {
                    return unusable(format!(
                        "{key} in [env] matches {module}, which go then fetches from version control; the Count reads module proxies only"
                    ));
                }
                Err(()) => {
                    return unusable(format!(
                        "{key} in [env] has a pattern the Count does not match (a `[` class or a `\\` escape)"
                    ));
                }
            }
        }
    }
    // Go takes its default list only for an empty value; one that has no
    // entries (spaces, a lone comma) is an error.
    let chain = match proxy {
        None => DEFAULT_GOPROXY.to_owned(),
        Some(Err(reason)) => return unusable(reason),
        Some(Ok(chain)) if chain.is_empty() => DEFAULT_GOPROXY.to_owned(),
        Some(Ok(chain)) => chain,
    };
    let mut canonical = String::new();
    // Whether go has met a proxy or `off` before `direct`, which it would
    // otherwise try first.
    let mut proxied = false;
    for entry in chain.split_inclusive([',', '|']) {
        let (name, separator) = match entry.strip_suffix([',', '|']) {
            Some(name) => (name, &entry[name.len()..]),
            None => (entry, ""),
        };
        let name = name.trim();
        let name = match name {
            "" => continue,
            "direct" if !proxied => {
                return unusable(
                    "GOPROXY in [env] lists `direct` before any module proxy, so go fetches the tool from version control first; the Count reads module proxies only".into(),
                );
            }
            "direct" | "off" => {
                proxied = true;
                name.to_owned()
            }
            url => match crate::registry_url(url) {
                Some(url) => {
                    proxied = true;
                    url
                }
                None => {
                    return unusable(format!(
                        "GOPROXY names {}, where the Count cannot look a tool up",
                        crate::redacted(url)
                    ));
                }
            },
        };
        canonical.push_str(&name);
        canonical.push_str(separator);
    }
    let canonical = canonical.trim_end_matches([',', '|']).to_owned();
    if canonical.is_empty() {
        return unusable(
            "GOPROXY in [env] is not empty but lists no module proxy, which go refuses".into(),
        );
    }
    Some(if canonical == DEFAULT_GOPROXY {
        Named::Public
    } else {
        Named::Url(canonical)
    })
}

/// Whether any comma-separated glob of `patterns` matches a prefix of
/// `target` with as many elements as the glob has, as Go's
/// `module.MatchPrefixPatterns` decides: each glob loses one trailing `/`
/// and nothing else, so a space is part of it, `*` matches within an
/// element and `?` one character of one. `Err` for a `[` class or `\`
/// escape, which the Count does not match.
fn match_prefix_patterns(patterns: &str, target: &str) -> Result<bool, ()> {
    for glob in patterns
        .split(',')
        .map(|glob| glob.strip_suffix('/').unwrap_or(glob))
        .filter(|glob| !glob.is_empty())
    {
        if glob.contains(['[', '\\']) {
            return Err(());
        }
        let elements = glob.split('/').count();
        let parts: Vec<&str> = target.split('/').collect();
        if parts.len() < elements {
            continue;
        }
        let prefix = parts[..elements].join("/");
        if glob_match(glob, &prefix) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `path.Match` for globs of literals, `*` and `?`, neither crossing `/`:
/// each element of `glob` against the same element of `name`, in time
/// proportional to their lengths' product however many `*` a repository's
/// pattern holds.
fn glob_match(glob: &str, name: &str) -> bool {
    let globs: Vec<&str> = glob.split('/').collect();
    let names: Vec<&str> = name.split('/').collect();
    globs.len() == names.len()
        && globs
            .iter()
            .zip(&names)
            .all(|(glob, name)| element_match(glob, name))
}

/// One element of `glob_match`: `*` matches any run of characters and `?`
/// one. On a mismatch the last `*` takes one more character and matching
/// resumes after it; an earlier `*` never needs to, since the last one can
/// absorb whatever it would have.
fn element_match(glob: &str, name: &str) -> bool {
    let glob: Vec<char> = glob.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut g, mut n) = (0, 0);
    // The last `*` seen and the character of `name` it matches up to.
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match glob.get(g) {
            Some('*') => {
                star = Some((g, n));
                g += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                g += 1;
                n += 1;
            }
            _ => match star {
                Some((at, upto)) => {
                    star = Some((at, upto + 1));
                    g = at + 1;
                    n = upto + 1;
                }
                None => return false,
            },
        }
    }
    glob[g..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The index mise hands uv and pip for each form of `pypi.registry_url`.
    #[test]
    fn registry_urls_become_the_simple_index_mise_passes_on() {
        for (setting, index) in [
            (
                "https://pypi.org/pypi/{}/json",
                Some("https://pypi.org/simple"),
            ),
            (
                "https://pypi.org/simple/{}/",
                Some("https://pypi.org/simple"),
            ),
            (
                "https://pypi.acme.dev/simple/{}/",
                Some("https://pypi.acme.dev/simple"),
            ),
            (
                "https://pypi.acme.dev/api/{}/json",
                Some("https://pypi.acme.dev/api//simple"),
            ),
            (
                "https://pypi.acme.dev/repo/{}",
                Some("https://pypi.acme.dev/repo/simple"),
            ),
            ("https://pypi.acme.dev/simple/", None),
            ("ftp://pypi.acme.dev/{}", None),
        ] {
            assert_eq!(registry_index(setting).as_deref(), index, "{setting}");
        }
    }

    /// Go's prefix patterns match whole leading elements, `*` and `?` inside
    /// one. A glob loses one trailing `/` and keeps its spaces, as
    /// `module.MatchPrefixPatterns` reads it.
    #[test]
    fn go_prefix_patterns_match_leading_elements() {
        for (patterns, target, matched) in [
            ("acme.dev", "acme.dev/tool", Ok(true)),
            ("*.acme.dev", "git.acme.dev/tool/cmd", Ok(true)),
            ("*.acme.dev", "acme.dev/tool", Ok(false)),
            ("github.com/acme", "github.com/acme/tool", Ok(true)),
            ("github.com/acme", "github.com/acmecorp/tool", Ok(false)),
            (
                "github.com/*/private",
                "github.com/acme/private/x",
                Ok(true),
            ),
            ("github.com/acme/tool/x", "github.com/acme/tool", Ok(false)),
            (" , other.dev ,acme.dev", "acme.dev/tool", Ok(true)),
            ("acme.de?", "acme.dev/tool", Ok(true)),
            ("acme.de?", "acme.de/tool", Ok(false)),
            ("*", "acme.dev/tool", Ok(true)),
            ("*/*/x", "acme.dev/tool/x", Ok(true)),
            ("a*c*e.dev", "acme.dev/tool", Ok(true)),
            ("a*c*z.dev", "acme.dev/tool", Ok(false)),
            ("*e*", "acme.dev/tool", Ok(true)),
            ("**v", "acme.dev/tool", Ok(true)),
            ("acme.dev*?", "acme.dev/tool", Ok(false)),
            ("acme.[dz]ev", "acme.dev/tool", Err(())),
            (" acme.dev", "acme.dev/tool", Ok(false)),
            ("other.dev, acme.dev", "acme.dev/tool", Ok(false)),
            ("acme.dev ", "acme.dev/tool", Ok(false)),
            ("acme.dev/", "acme.dev/tool", Ok(true)),
            ("acme.dev/", "acme.dev", Ok(true)),
            ("github.com/acme/", "github.com/acme/tool", Ok(true)),
            ("acme.dev//", "acme.dev/tool", Ok(false)),
            ("/", "acme.dev/tool", Ok(false)),
        ] {
            assert_eq!(
                match_prefix_patterns(patterns, target),
                matched,
                "{patterns} {target}"
            );
        }
    }

    /// A repository's private patterns cannot make matching take long: many
    /// `*` against a long element that almost matches finish at once.
    #[test]
    fn go_prefix_patterns_match_in_bounded_time() {
        let pattern = format!("{}b", "*?".repeat(40));
        let target = format!("{}/tool", "a".repeat(4000));
        let started = std::time::Instant::now();
        assert_eq!(match_prefix_patterns(&pattern, &target), Ok(false));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }
}
