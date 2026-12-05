//! The published registry snapshot: which GitHub repositories the
//! mise-versions mirror lists, so that plain GitHub lookups read the mirror
//! only where it has data, and the backends it lists for a short tool name.
use std::{collections::BTreeMap, collections::BTreeSet, sync::LazyLock};

static REGISTRY: LazyLock<BTreeMap<String, Vec<String>>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../registry.json")).expect("published registry snapshot")
});

static REPOSITORIES: LazyLock<BTreeSet<String>> = LazyLock::new(|| {
    REGISTRY
        .values()
        .flatten()
        .filter_map(|backend| repository(backend))
        .collect()
});

/// `owner/repo`, lowercased, for a backend that names a GitHub repository.
fn repository(backend: &str) -> Option<String> {
    let (kind, rest) = backend.split_once(':')?;
    let rest = match kind {
        "github" | "ubi" | "aqua" => rest,
        "packslip" => rest.strip_prefix("github.com/").unwrap_or(rest),
        "cargo" => rest.strip_prefix("https://github.com/")?,
        _ => return None,
    };
    let mut parts = rest.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    // A host-qualified packslip source is not an owner.
    if owner.is_empty() || repo.is_empty() || owner.contains('.') {
        return None;
    }
    Some(format!("{owner}/{}", repo.trim_end_matches(".git")).to_ascii_lowercase())
}

/// The backends the registry snapshot lists for a short tool name, such as
/// `npm:prettier` for `prettier`; none for a name it does not list.
pub fn backends(tool: &str) -> &'static [String] {
    REGISTRY.get(tool).map_or(&[], Vec::as_slice)
}

/// The registry package mise installs a tool from with a package manager
/// whose source the project's configuration can choose, and which the
/// Count can look up where that package manager would fetch it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Followed<'a> {
    /// An npm registry package: `@scope/name` or `name`.
    Npm(&'a str),
    /// A PyPI project, installed by the `pipx` (`pypi`) backend.
    Pypi(&'a str),
    /// A crate, installed by `cargo install`.
    Cargo(&'a str),
    /// A Go package path, installed by `go install`.
    Go(&'a str),
}

/// The registry package mise installs `tool` from: the name after its
/// backend prefix, or for a short name the package of the first backend the
/// registry snapshot lists. None for any other backend, and for a spec that
/// names no registry package (a Git source, a URL, a tarball), whose
/// installs no registry setting moves.
pub fn followed(tool: &str) -> Option<Followed<'_>> {
    let name = crate::policy::split(tool).0;
    let (backend, package) = match name.split_once(':') {
        Some(split) => split,
        None => backends(name).first()?.split_once(':')?,
    };
    match backend {
        "npm" => npm_name(package).then_some(Followed::Npm(package)),
        "pipx" | "pypi" => python_name(package).then_some(Followed::Pypi(package)),
        "cargo" => crate_name(package).then_some(Followed::Cargo(package)),
        "go" => go_path(package).then_some(Followed::Go(package)),
        _ => None,
    }
}

/// The npm registry package mise installs `tool` from, when that is how it
/// installs it (`followed`).
pub fn npm_package(tool: &str) -> Option<&str> {
    match followed(tool)? {
        Followed::Npm(package) => Some(package),
        _ => None,
    }
}

/// `@scope/name` or `name`, in the characters npm allows in a new name.
fn npm_name(package: &str) -> bool {
    let part = |part: &str| {
        !part.is_empty()
            && !part.starts_with(['.', '_'])
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-._~".contains(&b))
    };
    match package.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, name)| part(scope) && part(name)),
        None => part(package),
    }
}

/// A PyPI project name as PEP 508 spells one: letters and digits, with
/// `-`, `_` and `.` inside. A Git URL, a path or a requirement with extras
/// or a version is none.
fn python_name(package: &str) -> bool {
    let bytes = package.as_bytes();
    !bytes.is_empty()
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
}

/// A crate name as crates.io and Cargo's registries take one: an ASCII
/// letter, then letters, digits, `-` and `_`, at most 64 bytes. A Git URL
/// is none.
fn crate_name(package: &str) -> bool {
    package.len() <= 64
        && package
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && package
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

/// A Go package path mise's go backend takes and a module proxy URL can
/// hold (`check_go_package_path` in mise's `src/backend/go.rs`), without the
/// `...` wildcards and `+` that no module path has: non-empty elements of
/// letters, digits and `-._~`, none starting or ending with a dot, no
/// leading dash, and a first element that is a host (it has a dot).
fn go_path(package: &str) -> bool {
    package.len() <= 512
        && !package.starts_with('-')
        && package
            .split('/')
            .next()
            .is_some_and(|host| host.contains('.'))
        && package.split('/').all(|element| {
            !element.is_empty()
                && !element.starts_with('.')
                && !element.ends_with('.')
                && element
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        })
}

/// The uv index strategies a recorded list of several Python indexes starts
/// with, as `<strategy>: <url>, <url>`: `first-index` installs a package from
/// the first index that has it, and `unsafe-first-match` and
/// `unsafe-best-match` take every index's versions together.
pub const INDEX_STRATEGIES: [&str; 3] = ["first-index", "unsafe-first-match", "unsafe-best-match"];

/// A recorded Python index source: the uv strategy across its indexes, when
/// it lists several, and the indexes in the order uv asks them. The first is
/// the one `mise ls-remote` lists the tool from and `mise lock` reads the
/// tool's own files from.
pub fn python_indexes(recorded: &str) -> (Option<&str>, Vec<&str>) {
    match recorded.split_once(": ") {
        Some((strategy, list)) if INDEX_STRATEGIES.contains(&strategy) => {
            (Some(strategy), list.split(", ").collect())
        }
        _ => (None, vec![recorded]),
    }
}
/// PyPI's simple index, which uv falls back to and pip reads by default.
pub const PYPI_SIMPLE: &str = "https://pypi.org/simple";
/// Go's module proxy list when `GOPROXY` is unset or empty.
pub const DEFAULT_GOPROXY: &str = "https://proxy.golang.org,direct";

/// The module paths that could provide the Go package `path`, deepest
/// first: every prefix of its elements, as mise's go backend tries them
/// (`module_path_candidates` in its `src/backend/go.rs`). `path` is one
/// `followed` takes, so no element holds a `+` or a wildcard.
pub fn go_module_candidates(path: &str) -> Vec<&str> {
    let mut candidates = vec![path];
    let mut rest = path;
    while let Some((parent, _)) = rest.rsplit_once('/') {
        candidates.push(parent);
        rest = parent;
    }
    candidates
}

/// Backends whose listing reads no GitHub repository when the name after
/// the backend is a plain registry name: no `/` (a path or GitHub
/// shorthand) and no `:` (a URL or a nested backend). npm's scoped names
/// are the exception, handled where they are read.
const REGISTRY_BACKENDS: &[&str] = &["cargo", "conda", "gem", "npm", "pipx", "pypi"];

/// The GitHub repositories, lowercased `owner/repo`, that mise may list
/// `tool`'s versions from. An empty set means none: a core tool or a
/// registry package, for which no GitHub token matters. `None` means the
/// Count cannot tell: a backend that reads arbitrary hosts or Go modules, a
/// shorthand the registry snapshot does not list, or one with a backend
/// like that. For a shorthand every backend the snapshot lists counts,
/// since mise picks the first one usable on its host. Options on the tool
/// can send any backend elsewhere, so a tool with options is `None`.
pub fn github_sources(tool: &str) -> Option<BTreeSet<String>> {
    if crate::policy::split(tool).1.is_some() {
        return None;
    }
    if tool.contains(':') {
        return backend_sources(tool);
    }
    let listed: Vec<&String> = backends(tool)
        .iter()
        .filter(|backend| {
            backend
                .split_once(':')
                .is_none_or(|(kind, _)| !crate::policy::PLUGIN_BACKENDS.contains(&kind))
        })
        .collect();
    if listed.is_empty() {
        return None;
    }
    let mut sources = BTreeSet::new();
    for backend in listed {
        sources.extend(backend_sources(backend)?);
    }
    Some(sources)
}

/// `github_sources` for one `backend:name`.
fn backend_sources(backend: &str) -> Option<BTreeSet<String>> {
    if let Some(repository) = repository(backend) {
        return Some(BTreeSet::from([repository]));
    }
    let (kind, name) = backend.split_once(':')?;
    let plain = !name.is_empty() && !name.contains(':');
    let registry_name = match kind {
        "core" => plain && !name.contains('/'),
        "npm" => {
            plain
                && name
                    .strip_prefix('@')
                    .map_or(!name.contains('/'), |scoped| {
                        scoped.matches('/').count() == 1
                    })
        }
        kind if REGISTRY_BACKENDS.contains(&kind) => plain && !name.contains('/'),
        _ => false,
    };
    registry_name.then(BTreeSet::new)
}

/// Whether mise fetches `tool` only from the source its name picks, with
/// nothing a repository chose: a core tool, an `aqua:` package from the
/// aqua registry mise bakes in, or a `github:` repository on github.com,
/// with only options that change how mise installs it. A shorthand counts
/// when every backend the snapshot lists for it does, as in
/// `github_sources`, and one it does not list does not. Every other
/// backend fails closed: its name can be a URL, a host, a module path or
/// a package a registry setting moves, or its source is a registry with
/// dependency graphs of its own.
pub fn public_source(tool: &str) -> bool {
    if !crate::policy::install_only(tool) {
        return false;
    }
    let name = crate::policy::split(tool).0;
    if name.contains(':') {
        return public_backend(name);
    }
    let listed: Vec<&String> = backends(name)
        .iter()
        .filter(|backend| {
            backend
                .split_once(':')
                .is_none_or(|(kind, _)| !crate::policy::PLUGIN_BACKENDS.contains(&kind))
        })
        .collect();
    !listed.is_empty() && listed.iter().all(|backend| public_backend(backend))
}

/// `public_source` for one `backend:name`.
fn public_backend(backend: &str) -> bool {
    let Some((kind, name)) = backend.split_once(':') else {
        return false;
    };
    let segment = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
    };
    let segments: Vec<&str> = name.split('/').collect();
    let plain = segments.iter().all(|part| segment(part));
    match kind {
        "core" => plain && segments.len() == 1,
        "github" => plain && segments.len() == 2,
        "aqua" => plain && segments.len() >= 2,
        _ => false,
    }
}

/// Whether the snapshot lists `owner/repo`, case-insensitively. A lookup
/// reads the mirror only for a listed repository rather than discovering
/// an unlisted one by a mirror 404.
pub fn listed_github_repository(package: &str) -> bool {
    REPOSITORIES.contains(&package.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_github_repositories_in_the_snapshot_are_listed() {
        for listed in ["FiloSottile/age", "jdx/fnox", "BurntSushi/ripgrep"] {
            assert!(listed_github_repository(listed), "{listed}");
        }
        for unlisted in ["private-org/internal", "age", "unknown/clean-room-tool"] {
            assert!(!listed_github_repository(unlisted), "{unlisted}");
        }
    }
    #[test]
    fn github_sources_name_the_repositories_a_listing_reads() {
        let set = |repos: &[&str]| Some(repos.iter().map(|r| (*r).to_owned()).collect());
        for (tool, sources) in [
            ("github:Org/Tool", set(&["org/tool"])),
            ("ubi:org/tool", set(&["org/tool"])),
            ("aqua:org/tool/cmd", set(&["org/tool"])),
            ("cargo:https://github.com/org/tool.git", set(&["org/tool"])),
            ("core:node", set(&[])),
            ("node", set(&[])),
            ("npm:prettier", set(&[])),
            ("npm:@types/node", set(&[])),
            ("cargo:ripgrep", set(&[])),
            ("pypi:black", set(&[])),
            ("gem:rails", set(&[])),
            // The snapshot lists aqua, asdf and cargo for ripgrep; the
            // plugin backend is never used.
            ("ripgrep", set(&["burntsushi/ripgrep"])),
            ("npm:github:org/tool", None),
            ("npm:@scope/a/b", None),
            ("pipx:org/tool", None),
            ("cargo:https://gitlab.com/org/tool", None),
            ("go:github.com/org/tool", None),
            ("http:tool", None),
            ("spm:org/tool", None),
            ("gitlab:org/tool", None),
            ("unknown-shorthand", None),
            ("github:org/tool[bin=tool]", None),
            ("rust[profile=\"minimal\"]", None),
        ] {
            assert_eq!(github_sources(tool), sources, "{tool}");
        }
    }
    #[test]
    fn public_sources_are_the_ones_the_name_alone_picks() {
        for tool in [
            "node",
            "core:node",
            "aqua:cli/cli",
            "aqua:kubernetes/kubernetes/kubectl",
            "github:BurntSushi/ripgrep",
            // The snapshot lists aqua and plugin backends for gh; plugins
            // never run.
            "gh",
            "rust",
            // Options that change only how mise installs the tool.
            "github:org/tool[os=[\"linux\"]]",
            "rust[profile=\"minimal\"]",
        ] {
            assert!(public_source(tool), "{tool}");
        }
        for tool in [
            // A source option or a repository-chosen host.
            "github:org/tool[api_url=https://ghe.example/api/v3]",
            "github:org/tool[bin=tool]",
            "http:tool[url=https://example.com/tool.tgz]",
            "gitlab:org/tool",
            "forgejo:org/tool",
            "ubi:org/tool",
            "go:github.com/org/tool",
            "cargo:https://github.com/org/tool.git",
            "s3:tool",
            // Registry packages, whose registry a setting moves and whose
            // dependency graphs mise resolves.
            "npm:prettier",
            "prettier",
            "pipx:black",
            "cargo:ripgrep",
            // uv's shorthand lists `pypi:uv` too.
            "uv",
            "unknown-shorthand",
            "github:org",
            "github:org/tool/extra",
            "github:org/..",
            "aqua:org",
            "core:a/b",
        ] {
            assert!(!public_source(tool), "{tool}");
        }
    }
    #[test]
    fn npm_packages_are_registry_names_mise_installs_with_npm_first() {
        for (tool, package) in [
            ("npm:prettier", Some("prettier")),
            ("npm:@acme/cli", Some("@acme/cli")),
            ("npm:@acme/cli[bin=acme]", Some("@acme/cli")),
            // Short names whose first listed backend is npm.
            ("prettier", Some("prettier")),
            ("markdownlint-cli2", Some("markdownlint-cli2")),
            // npm is only a fallback for biome; aqua installs it.
            ("biome", None),
            ("jq", None),
            ("pipx:black", None),
            ("npm:github:org/tool", None),
            ("npm:https://example.com/tool.tgz", None),
            ("npm:@scope/a/b", None),
            ("npm:Upper", None),
            ("npm:", None),
        ] {
            assert_eq!(npm_package(tool), package, "{tool}");
        }
    }
    /// The packages of the other followed backends: plain registry names,
    /// prefixed or through a short name's first listed backend, and no Git
    /// source, URL or path.
    #[test]
    fn followed_packages_are_plain_registry_names() {
        for (tool, followed_as) in [
            ("pipx:black", Some(Followed::Pypi("black"))),
            ("pypi:ruff[uvx=false]", Some(Followed::Pypi("ruff"))),
            (
                "pipx:zope.interface",
                Some(Followed::Pypi("zope.interface")),
            ),
            ("ansible", Some(Followed::Pypi("ansible"))),
            ("pipx:git+https://github.com/psf/black.git", None),
            ("pipx:psf/black", None),
            ("pipx:black==24.1.0", None),
            ("pipx:-black", None),
            ("cargo:ripgrep", Some(Followed::Cargo("ripgrep"))),
            ("cargo:cargo-deny", Some(Followed::Cargo("cargo-deny"))),
            ("tokei", Some(Followed::Cargo("tokei"))),
            ("cargo:https://github.com/BurntSushi/ripgrep", None),
            ("cargo:1password", None),
            (
                "go:github.com/acme/tool/cmd/tool",
                Some(Followed::Go("github.com/acme/tool/cmd/tool")),
            ),
            (
                "ginkgo",
                Some(Followed::Go("github.com/onsi/ginkgo/v2/ginkgo")),
            ),
            ("go:github.com/acme/tool/...", None),
            ("go:github.com/acme/../tool", None),
            ("go:localtool", None),
            ("go:github.com/acme/tool?x", None),
            ("gem:rubocop", None),
            ("aqua:jqlang/jq", None),
        ] {
            assert_eq!(followed(tool), followed_as, "{tool}");
        }
        assert_eq!(
            go_module_candidates("github.com/acme/tool/cmd/tool"),
            [
                "github.com/acme/tool/cmd/tool",
                "github.com/acme/tool/cmd",
                "github.com/acme/tool",
                "github.com/acme",
                "github.com",
            ]
        );
    }
    #[test]
    fn backends_that_name_a_repository() {
        for (backend, repo) in [
            ("github:org/tool", Some("org/tool")),
            ("ubi:Org/Tool", Some("org/tool")),
            ("aqua:org/tool/cmd", Some("org/tool")),
            ("packslip:org/tool", Some("org/tool")),
            ("packslip:github.com/org/tool", Some("org/tool")),
            ("packslip:tool.example.com", None),
            ("cargo:https://github.com/org/tool.git", Some("org/tool")),
            ("cargo:tool", None),
            ("npm:@scope/tool", None),
            ("asdf:org/plugin", None),
        ] {
            assert_eq!(repository(backend).as_deref(), repo, "{backend}");
        }
    }
}
