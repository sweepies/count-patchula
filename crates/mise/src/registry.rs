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

/// The OSV.dev ecosystem and package that hold `tool`'s advisories, as
/// `mise audit` names them: the registry package or Go module a backend
/// installs, or Go's standard library for Go itself. A shorthand is its
/// first listed backend with such a name, whichever one mise installs from,
/// since they all ship the same releases. `None` for every other tool, and
/// for one with an option that can change which versions mise lists.
pub fn advisory_package(tool: &str) -> Option<(&'static str, String)> {
    if !crate::policy::install_only(tool) {
        return None;
    }
    if crate::lock_key(tool) == "go" {
        return Some(("Go", "stdlib".into()));
    }
    let name = crate::policy::split(tool).0;
    if name.contains(':') {
        return backend_package(name);
    }
    backends(name)
        .iter()
        .find_map(|backend| backend_package(backend))
}

/// `advisory_package` for one `backend:name`.
fn backend_package(backend: &str) -> Option<(&'static str, String)> {
    let (kind, name) = backend.split_once(':')?;
    // A `:` is a URL or a nested backend, never a registry name.
    if name.is_empty() || name.contains(':') {
        return None;
    }
    let ecosystem = match kind {
        "npm" => "npm",
        "cargo" => "crates.io",
        "pipx" | "pypi" => "PyPI",
        "gem" => "RubyGems",
        "dotnet" => "NuGet",
        "go" => return Some(("Go", go_module(name).into())),
        _ => return None,
    };
    // Outside an npm scope, a `/` is a path or a GitHub shorthand.
    (kind == "npm" || !name.contains('/')).then(|| (ecosystem, name.into()))
}

/// Commands that are modules of their own below another module's `cmd`, with
/// their own versions.
const COMMAND_MODULES: &[&str] = &["google.golang.org/grpc/cmd/protoc-gen-go-grpc"];

/// The module of a Go command's package path, by convention: it ends at its
/// major version (`/v2`) or before `/cmd/`. A path with neither is taken
/// whole, so a command elsewhere in its module finds no advisories rather
/// than another module's.
fn go_module(path: &str) -> &str {
    if COMMAND_MODULES.contains(&path) {
        return path;
    }
    let mut end = 0;
    for segment in path.split('/') {
        if segment == "cmd" && end > 0 {
            return &path[..end - 1];
        }
        end += segment.len() + 1;
        let major = segment.strip_prefix('v').unwrap_or_default();
        if !major.is_empty() && major.bytes().all(|b| b.is_ascii_digit()) {
            return &path[..end - 1];
        }
    }
    path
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
    fn advisory_packages_are_the_ones_osv_lists() {
        for (tool, package) in [
            ("npm:prettier", Some(("npm", "prettier"))),
            ("npm:@biomejs/biome", Some(("npm", "@biomejs/biome"))),
            ("cargo:ripgrep", Some(("crates.io", "ripgrep"))),
            ("pipx:black", Some(("PyPI", "black"))),
            ("pypi:black", Some(("PyPI", "black"))),
            ("gem:rails", Some(("RubyGems", "rails"))),
            ("dotnet:GitVersion.Tool", Some(("NuGet", "GitVersion.Tool"))),
            // A shorthand's plugin and GitHub backends are passed over.
            ("poetry", Some(("PyPI", "poetry"))),
            ("pnpm", Some(("npm", "pnpm"))),
            ("go", Some(("Go", "stdlib"))),
            ("core:go", Some(("Go", "stdlib"))),
            ("golang", Some(("Go", "stdlib"))),
            (
                "go:github.com/rhysd/actionlint/cmd/actionlint",
                Some(("Go", "github.com/rhysd/actionlint")),
            ),
            (
                "go:github.com/onsi/ginkgo/v2/ginkgo",
                Some(("Go", "github.com/onsi/ginkgo/v2")),
            ),
            (
                "go:golang.org/x/tools/gopls",
                Some(("Go", "golang.org/x/tools/gopls")),
            ),
            // Its versions are not grpc's.
            (
                "go:google.golang.org/grpc/cmd/protoc-gen-go-grpc",
                Some(("Go", "google.golang.org/grpc/cmd/protoc-gen-go-grpc")),
            ),
            ("npm:prettier[os=[\"linux\"]]", Some(("npm", "prettier"))),
            ("npm:prettier[version_prefix=\"v\"]", None),
            ("npm:github:org/tool", None),
            ("cargo:https://github.com/org/tool", None),
            ("pipx:org/tool", None),
            ("github:org/tool", None),
            ("aqua:org/tool", None),
            ("node", None),
            ("unknown-shorthand", None),
        ] {
            assert_eq!(
                advisory_package(tool),
                package.map(|(ecosystem, name)| (ecosystem, name.to_owned())),
                "{tool}"
            );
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
