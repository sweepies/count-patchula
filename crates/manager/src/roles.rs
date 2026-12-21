//! The file-role taxonomy: every file name an ecosystem knows, the roles it
//! plays, whether it is scanned for committed credentials and which
//! public-only verdict decides it, stated once here in one table per
//! manager ([`files`]) and read by every classifier that needs a file's
//! role. Everything fails closed: a name no ecosystem claims has no role,
//! so it is never materialized for a tool run and never public.

#![deny(clippy::wildcard_enum_match_arm)]
use crate::credentials::CredentialScan;
use crate::public::{self, Verdict};
use patchula_words::Manager;

/// The lockfile names one manager's ecosystem recognizes: `supported` are
/// regenerated in place by the ecosystem's tool, `unsupported` are names
/// the tool writes in a format the runner does not regenerate.
#[derive(Clone, Copy, Debug, Default)]
pub struct LockNames {
    pub supported: &'static [&'static str],
    pub unsupported: &'static [&'static str],
    /// Supported locks whose text the Count parses back, where that
    /// differs from `supported`.
    pub readable: &'static [&'static str],
    /// Supported locks the tool reads only for its own project, at or above
    /// its directory; the others (npm's, which a linked package's own lock
    /// can steer) count wherever they are.
    pub project: &'static [&'static str],
}

/// Everything one manager's ecosystem knows about repository files.
pub struct EcoFiles {
    /// The manifest leaf names the ecosystem reads. Names matched by
    /// extension (`.csproj`, `.gemspec`, `*.tf`) are in `rows` only.
    pub manifests: &'static [&'static str],
    pub locks: LockNames,
    /// Files that pin a runtime or tool, which no lockfile records.
    pub unlocked: &'static [&'static str],
    /// The roles, credential scan and verdict of each file the ecosystem
    /// knows. A path's roles are the union over the rows that match it.
    pub(crate) rows: &'static [Row],
}

/// One kind of file an ecosystem knows.
pub(crate) struct Row {
    pub on: On,
    pub roles: &'static [Role],
    pub credentials: Credentials,
    /// How the file is decided public-only. At most one row of any
    /// ecosystem gives a path a verdict; a file with none is never public.
    pub verdict: Option<Verdict>,
}

/// Which paths a row matches.
pub(crate) enum On {
    /// A leaf name, matched exactly.
    Leaves(&'static [&'static str]),
    /// The end of the path, matched exactly.
    Suffixes(&'static [&'static str]),
    /// The paths an ecosystem's predicate takes.
    Path(fn(&str) -> bool),
}

impl On {
    fn matches(&self, path: &str) -> bool {
        match self {
            Self::Leaves(names) => named(names, path),
            Self::Suffixes(suffixes) => suffixes.iter().any(|suffix| path.ends_with(suffix)),
            Self::Path(predicate) => predicate(path),
        }
    }
}

/// A role a file can play for one ecosystem.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Role {
    /// A settings file read whatever `files`/`exclude` select.
    Registry,
    /// Can say where packages come from.
    Settings,
    /// A lockfile tool may modify it.
    Writable,
    /// A lockfile tool reads it but never modifies it.
    Read,
    /// It can steer what this ecosystem's tools fetch.
    Steers,
}

/// Whether a file is checked for committed credentials, and why not when
/// it is not: every row states one, so a file cannot lack a decision.
pub(crate) enum Credentials {
    /// `committed_credentials` runs this check on the file's text.
    Scan(CredentialScan),
    /// Why the file gets no check: stated in the row, so the decision
    /// is made where the file is listed. Nothing reads it.
    Unscanned(#[expect(dead_code, reason = "documents the row's decision")] &'static str),
}

/// The roles one file name can have for one manager's ecosystem.
#[derive(Clone, Copy, Debug, Default)]
pub struct EcoRoles {
    /// A settings file read whatever `files`/`exclude` select.
    pub registry: bool,
    /// Can say where packages come from.
    pub settings: bool,
    /// The credential check this name's text gets, `Some` exactly when the
    /// file may hold a committed credential: `committed_credentials` runs it,
    /// so a credential-bearing file cannot lack a check.
    pub(crate) credential_scan: Option<CredentialScan>,
    /// A lockfile tool may modify it.
    pub writable: bool,
    /// A lockfile tool reads it but never modifies it.
    pub read: bool,
    /// It can steer what this ecosystem's tools fetch.
    pub steers: bool,
}

/// The roles a file name has across every ecosystem: the union, since a
/// path does not say which manager reads it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Roles {
    /// Can say where packages come from.
    pub settings: bool,
    /// May hold a committed credential.
    pub credentials: bool,
    /// A lockfile tool may modify it.
    pub writable: bool,
    /// A lockfile tool reads it but never modifies it.
    pub read: bool,
}

/// The last segment of `path`: its file name.
pub fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub(crate) fn named(names: &[&str], path: &str) -> bool {
    names.contains(&leaf(path))
}

// Names that more than one list, row or extractor holds, each spelled once.
pub(crate) const PACKAGE_JSON: &str = "package.json";
pub(crate) const NPMRC: &str = ".npmrc";
pub(crate) const YARNRC: &str = ".yarnrc.yml";
pub(crate) const PNPM_WORKSPACE: &str = "pnpm-workspace.yaml";
pub(crate) const PACKAGE_LOCK: &str = "package-lock.json";
pub(crate) const SHRINKWRAP: &str = "npm-shrinkwrap.json";
pub(crate) const AUBE_LOCK: &str = "aube-lock.yaml";
pub(crate) const PNPM_LOCK: &str = "pnpm-lock.yaml";
pub(crate) const YARN_LOCK: &str = "yarn.lock";
pub(crate) const BUN_LOCK: &str = "bun.lock";
pub(crate) const BUNFIG: &str = "bunfig.toml";
pub(crate) const PYPROJECT: &str = "pyproject.toml";
pub(crate) const UV_TOML: &str = "uv.toml";
pub(crate) const POETRY_TOML: &str = "poetry.toml";
pub(crate) const PYTHON_VERSION: &str = ".python-version";
pub(crate) const UV_LOCK: &str = "uv.lock";
pub(crate) const POETRY_LOCK: &str = "poetry.lock";
pub(crate) const GEMFILE: &str = "Gemfile";
pub(crate) const GEMFILE_LOCK: &str = "Gemfile.lock";
pub(crate) const COMPOSER_JSON: &str = "composer.json";
pub(crate) const COMPOSER_LOCK: &str = "composer.lock";
pub(crate) const CARGO_TOML: &str = "Cargo.toml";
pub(crate) const CARGO_LOCK: &str = "Cargo.lock";
pub(crate) const GO_MOD: &str = "go.mod";
pub(crate) const GO_SUM: &str = "go.sum";
pub(crate) const NUGET_LOCK: &str = "packages.lock.json";
pub(crate) const GLOBAL_JSON: &str = "global.json";
pub(crate) const DOTNET_TOOLS: &str = "dotnet-tools.json";
pub(crate) const DIRECTORY_PACKAGES: &str = "Directory.Packages.props";
pub(crate) const DIRECTORY_BUILD_PROPS: &str = "Directory.Build.props";
pub(crate) const DIRECTORY_BUILD_TARGETS: &str = "Directory.Build.targets";
pub(crate) const TERRAFORM_LOCK: &str = ".terraform.lock.hcl";
pub(crate) const FLAKE_LOCK: &str = "flake.lock";
pub(crate) const FLAKE_NIX: &str = "flake.nix";
pub(crate) const APM_LOCK: &str = "apm.lock.yaml";
pub(crate) const APM_YML: &str = "apm.yml";
pub(crate) const CHART_YAML: &str = "Chart.yaml";
pub(crate) const REQUIREMENTS_YAML: &str = "requirements.yaml";
pub(crate) const CHART_LOCK: &str = "Chart.lock";
pub(crate) const REQUIREMENTS_LOCK: &str = "requirements.lock";
pub(crate) const GRADLE_LOCKFILE: &str = "gradle.lockfile";
/// The wrapper properties file a Gradle run reads.
pub(crate) const GRADLE_WRAPPER: &str = "gradle-wrapper.properties";
pub(crate) const TERRAFORM_VERSION: &str = ".terraform-version";
/// Rust's toolchain pins.
pub(crate) const RUST_TOOLCHAINS: &[&str] = &["rust-toolchain", "rust-toolchain.toml"];
const MISE_MANIFESTS: &[&str] = &[
    "mise.toml",
    ".mise.toml",
    "mise.local.toml",
    ".miserc.toml",
    ".miserc.local.toml",
    patchula_mise::paths::TOOL_VERSIONS,
];

const NODE_MANIFEST: &[&str] = &[PACKAGE_JSON];
/// npm's lockfiles: the ones it regenerates and the ones it parses back.
const NPM_LOCKS: &[&str] = &[PACKAGE_LOCK, SHRINKWRAP, AUBE_LOCK, PNPM_LOCK, YARN_LOCK];
/// Node's runtime pins.
pub(crate) const NODE_UNLOCKED: &[&str] = &[".nvmrc", ".node-version"];
/// Python's lockfiles, in the order a run regenerates them: a
/// `pylock.toml` uv exported is exported again from the new `uv.lock`.
const PYTHON_LOCKS: &[&str] = &[UV_LOCK, POETRY_LOCK, "pylock.toml"];
/// pip's own configuration, which `settings` covers but no index lookup
/// reads.
const PIP_SETTINGS: &[&str] = &["pip.conf", "pip.ini"];
/// A chart's locks: `helm dependency update` writes `requirements.lock`
/// for a chart of `apiVersion: v1` and `Chart.lock` for any other.
const HELM_LOCKS: &[&str] = &[CHART_LOCK, REQUIREMENTS_LOCK];
/// A Pkl project's lock, which `pkl project resolve` writes beside its
/// `PklProject`.
const PKL_LOCKS: &[&str] = &[crate::pkl::PKL_PROJECT_LOCK];
/// MSBuild project and solution suffixes NuGet reads.
const NUGET_PROJECTS: &[&str] = &[".csproj", ".fsproj", ".vbproj"];

// Why a file gets no credential check.
const LOCKFILE: &str = "a lockfile: names, versions, hashes and sources";
const NAMES_PACKAGES: &str = "names packages and versions; its tool reads no credential here";
const NUGET_UNSCANNED: &str = "NuGet reads source credentials only from nuget.config";
const MISE_UNSCANNED: &str = "environment values, out of the check's scope";
const CI_UNSCANNED: &str = "CI files, out of the check's scope";

use Credentials::{Scan, Unscanned};
use On::{Leaves, Path, Suffixes};
use Role::{Read, Registry, Settings, Steers, Writable};

/// The files of an ecosystem that reads no repository file beyond the ones
/// it extracts from.
const NONE: EcoFiles = EcoFiles {
    manifests: &[],
    locks: LockNames {
        supported: &[],
        unsupported: &[],
        readable: &[],
        project: &[],
    },
    unlocked: &[],
    rows: &[],
};

const NPM: EcoFiles = EcoFiles {
    manifests: NODE_MANIFEST,
    locks: LockNames {
        supported: NPM_LOCKS,
        unsupported: &["bun.lockb"],
        readable: &[PACKAGE_LOCK, SHRINKWRAP, AUBE_LOCK],
        project: &[AUBE_LOCK, PNPM_LOCK, YARN_LOCK],
    },
    unlocked: NODE_UNLOCKED,
    rows: &[
        Row {
            on: Leaves(NODE_MANIFEST),
            roles: &[Writable, Steers],
            credentials: Unscanned(NAMES_PACKAGES),
            verdict: Some(public::package_json),
        },
        Row {
            on: Leaves(&[NPMRC]),
            roles: &[Registry, Settings, Read, Steers],
            credentials: Scan(CredentialScan::Npmrc),
            verdict: Some(public::npmrc),
        },
        Row {
            on: Leaves(&[YARNRC]),
            roles: &[Registry, Settings, Read, Steers],
            credentials: Scan(CredentialScan::Yarnrc),
            verdict: Some(public::yarnrc),
        },
        Row {
            on: Leaves(&[PNPM_WORKSPACE]),
            roles: &[Read, Steers],
            credentials: Scan(CredentialScan::PnpmWorkspace),
            verdict: Some(public::pnpm_workspace),
        },
        Row {
            on: Leaves(&[PACKAGE_LOCK, SHRINKWRAP]),
            roles: &[Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: Some(public::npm_json_lock),
        },
        Row {
            on: Leaves(&[AUBE_LOCK, PNPM_LOCK]),
            roles: &[Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: Some(public::npm_yaml_lock),
        },
        Row {
            on: Leaves(&[YARN_LOCK]),
            roles: &[Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: Some(public::yarn_lock),
        },
    ],
};

/// Bun reads npm's settings files too; their verdicts are npm's rows'.
const BUN: EcoFiles = EcoFiles {
    manifests: NODE_MANIFEST,
    locks: LockNames {
        supported: &[BUN_LOCK],
        unsupported: &[],
        readable: &[BUN_LOCK],
        project: &[BUN_LOCK],
    },
    unlocked: NODE_UNLOCKED,
    rows: &[
        Row {
            on: Leaves(NODE_MANIFEST),
            roles: &[Steers],
            credentials: Unscanned(NAMES_PACKAGES),
            verdict: None,
        },
        Row {
            on: Leaves(&[NPMRC]),
            roles: &[Registry, Settings, Read, Steers],
            credentials: Scan(CredentialScan::Npmrc),
            verdict: None,
        },
        Row {
            on: Leaves(&[YARNRC]),
            roles: &[Registry, Settings, Read, Steers],
            credentials: Scan(CredentialScan::Yarnrc),
            verdict: None,
        },
        Row {
            on: Leaves(&[BUNFIG]),
            roles: &[Registry, Settings, Read, Steers],
            credentials: Scan(CredentialScan::Bunfig),
            verdict: Some(public::bunfig),
        },
        Row {
            on: Leaves(&[BUN_LOCK]),
            roles: &[Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: Some(public::bun_lock),
        },
    ],
};

/// Python's settings files are `pyproject.toml`'s tool tables and the
/// tool's own config, including `poetry.toml`, which `poetry lock` reads
/// for its repositories.
const PYPROJECT_FILES: EcoFiles = EcoFiles {
    manifests: &[PYPROJECT],
    locks: LockNames {
        supported: PYTHON_LOCKS,
        unsupported: &["Pipfile.lock"],
        readable: &[],
        project: PYTHON_LOCKS,
    },
    unlocked: &[PYTHON_VERSION],
    rows: &[
        Row {
            on: Leaves(&[PYPROJECT]),
            roles: &[Registry, Settings, Writable, Steers],
            credentials: Scan(CredentialScan::Python),
            verdict: Some(public::pyproject),
        },
        Row {
            on: Leaves(&[UV_TOML]),
            roles: &[Registry, Settings, Read, Steers],
            credentials: Scan(CredentialScan::Python),
            verdict: Some(public::uv_toml),
        },
        Row {
            on: Leaves(&[POETRY_TOML]),
            roles: &[Registry, Settings, Read, Steers],
            credentials: Scan(CredentialScan::Poetry),
            verdict: Some(public::poetry_toml),
        },
        Row {
            on: Leaves(PIP_SETTINGS),
            roles: &[Settings],
            credentials: Scan(CredentialScan::Pip),
            verdict: None,
        },
        Row {
            on: Leaves(PYTHON_LOCKS),
            roles: &[Registry, Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: Some(public::python_lock),
        },
        Row {
            on: Leaves(&[PYTHON_VERSION]),
            roles: &[Read],
            credentials: Unscanned(NAMES_PACKAGES),
            verdict: None,
        },
    ],
};

const BUNDLER: EcoFiles = EcoFiles {
    manifests: &[GEMFILE],
    locks: LockNames {
        supported: &[GEMFILE_LOCK],
        unsupported: &[],
        readable: &[],
        project: &[GEMFILE_LOCK],
    },
    unlocked: &[],
    rows: &[
        Row {
            on: Path(crate::bundle_config),
            roles: &[Registry, Settings],
            credentials: Unscanned("not scanned yet: BUNDLE_<HOST> credentials"),
            verdict: None,
        },
        Row {
            on: Leaves(&[GEMFILE]),
            roles: &[Writable, Steers],
            credentials: Scan(CredentialScan::Gemfile),
            verdict: Some(public::gemfile),
        },
        Row {
            on: Leaves(&[GEMFILE_LOCK]),
            roles: &[Registry, Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: Some(public::gemfile_lock),
        },
        // A gemspec steers the run and has no verdict, so a run it steers
        // is never public.
        Row {
            on: Suffixes(&[".gemspec"]),
            roles: &[Read, Steers],
            credentials: Unscanned(NAMES_PACKAGES),
            verdict: None,
        },
    ],
};

const COMPOSER: EcoFiles = EcoFiles {
    manifests: &[COMPOSER_JSON],
    locks: LockNames {
        supported: &[COMPOSER_LOCK],
        unsupported: &[],
        readable: &[],
        project: &[COMPOSER_LOCK],
    },
    unlocked: &[],
    rows: &[
        Row {
            on: Leaves(&[COMPOSER_JSON]),
            roles: &[Writable, Steers],
            credentials: Scan(CredentialScan::Composer),
            verdict: Some(public::composer_json),
        },
        Row {
            on: Leaves(&[COMPOSER_LOCK]),
            roles: &[Registry, Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: Some(public::composer_lock),
        },
    ],
};

const CARGO: EcoFiles = EcoFiles {
    manifests: &[CARGO_TOML],
    locks: LockNames {
        supported: &[CARGO_LOCK],
        unsupported: &[],
        readable: &[],
        project: &[CARGO_LOCK],
    },
    unlocked: RUST_TOOLCHAINS,
    rows: &[
        Row {
            on: Path(crate::cargo::config_file),
            roles: &[Registry, Settings],
            credentials: Scan(CredentialScan::Cargo),
            verdict: None,
        },
        Row {
            on: Leaves(&[CARGO_TOML]),
            roles: &[Settings, Writable, Steers],
            credentials: Unscanned("Cargo reads registry tokens only from its config"),
            verdict: Some(public::cargo_toml),
        },
        Row {
            on: Leaves(&[CARGO_LOCK]),
            roles: &[Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: Some(public::cargo_lock),
        },
        Row {
            on: Suffixes(&[".rs"]),
            roles: &[Read],
            credentials: Unscanned("Rust source, out of the check's scope"),
            verdict: None,
        },
    ],
};

const GO: EcoFiles = EcoFiles {
    manifests: &[GO_MOD],
    unlocked: &[],
    locks: NONE.locks,
    rows: &[
        Row {
            on: Path(crate::go::work_file),
            roles: &[Registry, Settings, Read],
            credentials: Unscanned("Go reads credentials from .netrc or GOAUTH"),
            verdict: None,
        },
        Row {
            on: Leaves(&[GO_MOD, GO_SUM]),
            roles: &[Writable],
            credentials: Unscanned("Go reads credentials from .netrc or GOAUTH"),
            verdict: None,
        },
        Row {
            on: Leaves(&["go.work.sum"]),
            roles: &[Read],
            credentials: Unscanned("Go reads credentials from .netrc or GOAUTH"),
            verdict: None,
        },
        Row {
            on: Suffixes(&[".go"]),
            roles: &[Read],
            credentials: Unscanned("Go source, out of the check's scope"),
            verdict: None,
        },
    ],
};

const TERRAFORM: EcoFiles = EcoFiles {
    manifests: &[],
    locks: LockNames {
        supported: &[TERRAFORM_LOCK],
        unsupported: &[],
        readable: &[],
        project: &[TERRAFORM_LOCK],
    },
    unlocked: &[TERRAFORM_VERSION],
    rows: &[
        Row {
            on: Suffixes(&[".tf"]),
            roles: &[Writable],
            credentials: Unscanned("Terraform reads registry credentials from its CLI config"),
            verdict: None,
        },
        Row {
            on: Leaves(&[TERRAFORM_LOCK]),
            roles: &[Writable],
            credentials: Unscanned(LOCKFILE),
            verdict: None,
        },
    ],
};

const NUGET: EcoFiles = EcoFiles {
    manifests: &[
        GLOBAL_JSON,
        DOTNET_TOOLS,
        DIRECTORY_PACKAGES,
        DIRECTORY_BUILD_PROPS,
        DIRECTORY_BUILD_TARGETS,
    ],
    locks: LockNames {
        supported: &[NUGET_LOCK],
        unsupported: &[],
        readable: &[],
        project: &[],
    },
    unlocked: &[],
    rows: &[
        Row {
            on: Path(crate::nuget::config_file),
            roles: &[Registry, Settings, Read, Steers],
            credentials: Scan(CredentialScan::Nuget),
            verdict: Some(public::nuget_config),
        },
        // An MSBuild file that can set restore sources, in any letter case.
        Row {
            on: Path(crate::nuget::msbuild_file),
            roles: &[Registry, Settings],
            credentials: Unscanned(NUGET_UNSCANNED),
            verdict: Some(public::msbuild),
        },
        Row {
            on: Leaves(&[NUGET_LOCK]),
            roles: &[Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: Some(public::nuget_json),
        },
        // The NuGet JSON manifests that are not MSBuild files.
        Row {
            on: Leaves(&[GLOBAL_JSON, DOTNET_TOOLS]),
            roles: &[Writable, Steers],
            credentials: Unscanned(NUGET_UNSCANNED),
            verdict: Some(public::nuget_json),
        },
        // MSBuild files holding central package management and restore
        // settings, which the Count rewrites; `msbuild_file` decides them.
        Row {
            on: Leaves(&[DIRECTORY_PACKAGES, DIRECTORY_BUILD_PROPS]),
            roles: &[Writable, Steers],
            credentials: Unscanned(NUGET_UNSCANNED),
            verdict: None,
        },
        Row {
            on: Leaves(&[DIRECTORY_BUILD_TARGETS]),
            roles: &[Read, Steers],
            credentials: Unscanned(NUGET_UNSCANNED),
            verdict: None,
        },
        Row {
            on: Suffixes(NUGET_PROJECTS),
            roles: &[Read, Steers],
            credentials: Unscanned(NUGET_UNSCANNED),
            verdict: None,
        },
        Row {
            on: Suffixes(&[".sln"]),
            roles: &[Read, Steers],
            credentials: Unscanned(NUGET_UNSCANNED),
            verdict: Some(public::sln),
        },
        Row {
            on: Suffixes(&[".slnx"]),
            roles: &[Read, Steers],
            credentials: Unscanned(NUGET_UNSCANNED),
            verdict: Some(public::slnx),
        },
        // Property and target files that can carry restore sources.
        Row {
            on: Suffixes(&[".props", ".targets"]),
            roles: &[Steers],
            credentials: Unscanned(NUGET_UNSCANNED),
            verdict: None,
        },
    ],
};

const MAVEN: EcoFiles = EcoFiles {
    manifests: &[],
    locks: NONE.locks,
    unlocked: &[],
    rows: &[
        Row {
            on: Path(crate::maven::settings_file),
            roles: &[Registry, Settings],
            credentials: Unscanned("not scanned yet: Maven server passwords"),
            verdict: None,
        },
        Row {
            on: Path(crate::maven::build_pom),
            roles: &[Registry, Settings],
            credentials: Unscanned("Maven reads server credentials from settings.xml"),
            verdict: None,
        },
        Row {
            on: Path(crate::maven::config_file),
            roles: &[Registry, Settings],
            credentials: Unscanned("Maven reads server credentials from settings.xml"),
            verdict: None,
        },
    ],
};

const GRADLE: EcoFiles = EcoFiles {
    manifests: &[],
    locks: LockNames {
        supported: &[],
        unsupported: &[GRADLE_LOCKFILE],
        readable: &[],
        project: &[],
    },
    unlocked: &[],
    rows: &[
        Row {
            on: Path(crate::gradle::build_logic),
            roles: &[Registry, Settings],
            credentials: Unscanned("build logic, out of the check's scope"),
            verdict: None,
        },
        Row {
            on: Leaves(&[GRADLE_WRAPPER]),
            roles: &[Writable],
            credentials: Unscanned("not scanned yet: a user and password in distributionUrl"),
            verdict: None,
        },
    ],
};

const MISE: EcoFiles = EcoFiles {
    manifests: MISE_MANIFESTS,
    locks: LockNames {
        supported: &[patchula_mise::paths::LockName::BASE],
        unsupported: &[],
        readable: &[],
        project: &[],
    },
    unlocked: &[patchula_mise::paths::TOOL_VERSIONS],
    rows: &[
        Row {
            on: Path(patchula_mise::paths::config_file),
            roles: &[Registry, Settings],
            credentials: Unscanned(MISE_UNSCANNED),
            verdict: None,
        },
        // A package backend mise runs in the project reads its settings.
        Row {
            on: Path(crate::mise::backend_settings),
            roles: &[Registry],
            credentials: Unscanned("a backend's own settings, scanned as its ecosystem's"),
            verdict: None,
        },
        Row {
            on: Path(patchula_mise::paths::tools_file),
            roles: &[Read],
            credentials: Unscanned(MISE_UNSCANNED),
            verdict: None,
        },
        Row {
            on: Path(patchula_mise::paths::lockfile),
            roles: &[Writable],
            credentials: Unscanned(LOCKFILE),
            verdict: None,
        },
    ],
};

const NIX: EcoFiles = EcoFiles {
    manifests: &[FLAKE_NIX],
    locks: LockNames {
        supported: &[FLAKE_LOCK],
        unsupported: &[],
        readable: &[],
        project: &[],
    },
    unlocked: &[],
    rows: &[
        Row {
            on: Leaves(&[FLAKE_LOCK]),
            roles: &[Writable],
            credentials: Unscanned(LOCKFILE),
            verdict: None,
        },
        Row {
            on: Leaves(&[FLAKE_NIX]),
            roles: &[Read],
            credentials: Unscanned(NAMES_PACKAGES),
            verdict: None,
        },
    ],
};

const APM: EcoFiles = EcoFiles {
    manifests: &[APM_YML],
    locks: LockNames {
        supported: &[APM_LOCK],
        unsupported: &[],
        readable: &[],
        project: &[],
    },
    unlocked: &[],
    rows: &[
        Row {
            on: Leaves(&[APM_LOCK]),
            roles: &[Writable],
            credentials: Unscanned(LOCKFILE),
            verdict: None,
        },
        Row {
            on: Leaves(&[APM_YML]),
            roles: &[Read],
            credentials: Unscanned(NAMES_PACKAGES),
            verdict: None,
        },
    ],
};

/// `helm dependency update` reads the chart's `Chart.yaml` and deprecated
/// `requirements.yaml`, and a `file://` dependency's, and writes
/// `Chart.lock`, or `requirements.lock` for a chart of `apiVersion: v1`; it
/// reads either lock for any chart.
const HELM: EcoFiles = EcoFiles {
    manifests: &[CHART_YAML, REQUIREMENTS_YAML],
    locks: LockNames {
        supported: HELM_LOCKS,
        unsupported: &[],
        readable: HELM_LOCKS,
        project: &[],
    },
    unlocked: &[],
    rows: &[
        Row {
            on: Leaves(&[CHART_YAML, REQUIREMENTS_YAML]),
            roles: &[Writable, Steers],
            credentials: Unscanned(NAMES_PACKAGES),
            verdict: None,
        },
        Row {
            on: Leaves(HELM_LOCKS),
            roles: &[Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: None,
        },
    ],
};

/// The Pkl run writes a project's lock from a project the Count renders; it
/// reads every `PklProject`, to find the projects that depend on the one it
/// locks.
const PKL: EcoFiles = EcoFiles {
    manifests: &[crate::pkl::PKL_PROJECT],
    locks: LockNames {
        supported: PKL_LOCKS,
        unsupported: &[],
        readable: PKL_LOCKS,
        project: &[],
    },
    unlocked: &[],
    rows: &[
        Row {
            on: Leaves(PKL_LOCKS),
            roles: &[Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: None,
        },
        Row {
            on: Leaves(&[crate::pkl::PKL_PROJECT]),
            roles: &[Read, Steers],
            credentials: Unscanned(
                "the Pkl run reads a project the Count renders from the dependencies, never this file's evaluatorSettings",
            ),
            verdict: None,
        },
    ],
};

/// The Actions run writes the lock; the workflows and action files it is
/// written from are checked out only while the work holds an Actions job
/// (checkout.rs), so nothing here is `read` and `.github/dependabot.yml`
/// stays out. A workflow, an action definition or the lockfile can name
/// private repositories no static read rules out, so none is ever
/// public-only.
const GITHUB_ACTIONS: EcoFiles = EcoFiles {
    manifests: &[],
    locks: NONE.locks,
    unlocked: &[],
    rows: &[
        // The lockfile is read into the snapshot without being extracted
        // from: which workflows it lists is the pinning fact, and its
        // `uses:` entries are the tool's.
        Row {
            on: Path(actions_lock),
            roles: &[Registry, Writable, Steers],
            credentials: Unscanned(LOCKFILE),
            verdict: Some(public::never),
        },
        // A workflow or action file can steer the run's fetches: it names
        // the repositories the tool resolves.
        Row {
            on: Path(actions_definition),
            roles: &[Steers],
            credentials: Unscanned(CI_UNSCANNED),
            verdict: Some(public::never),
        },
    ],
};

/// What `manager`'s ecosystem knows about repository files; exhaustive, so
/// a new `Manager` variant fails to compile until it states its files.
pub fn files(manager: Manager) -> &'static EcoFiles {
    match manager {
        Manager::Npm => &NPM,
        Manager::Bun => &BUN,
        Manager::Pyproject => &PYPROJECT_FILES,
        Manager::Bundler => &BUNDLER,
        Manager::Composer => &COMPOSER,
        Manager::Cargo => &CARGO,
        Manager::Go => &GO,
        Manager::Terraform => &TERRAFORM,
        Manager::Nuget => &NUGET,
        Manager::Maven => &MAVEN,
        Manager::Gradle => &GRADLE,
        Manager::Mise => &MISE,
        Manager::Nix => &NIX,
        Manager::Apm => &APM,
        Manager::Helm => &HELM,
        Manager::Pkl => &PKL,
        Manager::GithubActions => &GITHUB_ACTIONS,
        Manager::Dockerfile
        | Manager::Compose
        | Manager::Kubernetes
        | Manager::Kustomize
        | Manager::Flux
        | Manager::HelmValues
        | Manager::PreCommit
        | Manager::Devcontainer
        | Manager::Woodpecker
        | Manager::Copier
        | Manager::Gitlabci
        | Manager::GitlabciInclude
        | Manager::Regex => &NONE,
    }
}

/// The rows of `manager`'s ecosystem that match `path`.
fn rows(manager: Manager, path: &str) -> impl Iterator<Item = &'static Row> {
    files(manager)
        .rows
        .iter()
        .filter(move |row| row.on.matches(path))
}

pub fn eco_roles(manager: Manager, path: &str) -> EcoRoles {
    let mut roles = EcoRoles::default();
    // A mise dependency sidecar is mise's to write, whatever its name says
    // to other ecosystems. A file mise does not write there has no role.
    if patchula_mise::paths::sidecar(path) {
        roles.writable =
            manager == Manager::Mise && named(patchula_mise::paths::SIDECAR_FILES, path);
        return roles;
    }
    for row in rows(manager, path) {
        for role in row.roles {
            match role {
                Role::Registry => roles.registry = true,
                Role::Settings => roles.settings = true,
                Role::Writable => roles.writable = true,
                Role::Read => roles.read = true,
                Role::Steers => roles.steers = true,
            }
        }
        if let (None, Scan(scan)) = (roles.credential_scan, &row.credentials) {
            roles.credential_scan = Some(*scan);
        }
    }
    roles
}

/// The managers whose ecosystem gives `path` any role: reading it, writing
/// it, or taking registries, settings or credentials from it.
pub fn owners(path: &str) -> impl Iterator<Item = Manager> + '_ {
    Manager::ALL.iter().copied().filter(move |manager| {
        let roles = eco_roles(*manager, path);
        roles.registry
            || roles.settings
            || roles.writable
            || roles.read
            || roles.steers
            || roles.credential_scan.is_some()
    })
}

/// The verdict rule that decides whether `path` is public-only: the one
/// row of any ecosystem that gives it one.
pub(crate) fn verdict_rule(path: &str) -> Option<Verdict> {
    Manager::ALL
        .iter()
        .flat_map(|manager| rows(*manager, path))
        .find_map(|row| row.verdict)
}

pub fn roles(path: &str) -> Roles {
    let mut roles = Roles::default();
    for manager in Manager::ALL {
        let eco = eco_roles(*manager, path);
        roles.settings |= eco.settings;
        roles.credentials |= eco.credential_scan.is_some();
        roles.writable |= eco.writable;
        roles.read |= eco.read;
    }
    roles
}

/// A file that can say where packages come from: Python settings,
/// Bundler's settings, a NuGet config, an MSBuild file that can set
/// restore sources, or Maven or Gradle build files that can add
/// repositories. One the Count cannot read, such as a symlink or a file
/// that is not text, must reach the scanner as unreadable, since leaving it
/// out would make its packages the public registry's.
pub fn registry_settings(path: &str) -> bool {
    roles(path).settings
}

pub fn credential_scope(path: &str) -> bool {
    roles(path).credentials
}

/// A Cargo configuration file, read only for its `registries`.
pub fn cargo_config(path: &str) -> bool {
    crate::cargo::config_file(path)
}

/// The links one Cargo configuration may pass through before it ends at a
/// file: past this, it defines nothing the Count can read.
pub const LINK_HOPS: usize = 8;

/// The repository path a symlink at `link` whose target is `target` points
/// to, resolved against the link's folder: `None` when the target is
/// absolute, empty, or climbs out of the repository. The target is only
/// read as a path here; the caller decides what the path holds.
pub fn link_target(link: &str, target: &str) -> Option<String> {
    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
        return None;
    }
    let mut parts: Vec<&str> = link.split('/').collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The GitHub Actions workflow lockfile's one path: not a leaf name
/// matched anywhere in the tree.
pub const ACTIONS_LOCK: &str = ".github/workflows/actions.lock";

fn actions_lock(path: &str) -> bool {
    path == ACTIONS_LOCK
}

/// A workflow file directly under `.github/workflows/` — never nested,
/// and never the lockfile itself. `.forgejo` and `.gitea` workflows are
/// not GitHub Actions' and match nothing here.
pub fn github_workflow(path: &str) -> bool {
    let Some(rest) = path.strip_prefix(".github/workflows/") else {
        return false;
    };
    path != ACTIONS_LOCK
        && !rest.contains('/')
        && matches!(rest.rsplit('.').next(), Some("yml" | "yaml"))
}

/// A workflow or an in-repository action definition; one row, so a
/// workflow named `action.yml` gets one verdict.
fn actions_definition(path: &str) -> bool {
    github_workflow(path) || action_file(path)
}

/// An in-repository action definition, `action.yml` or `action.yaml` at
/// any depth.
pub fn action_file(path: &str) -> bool {
    matches!(leaf(path), "action.yml" | "action.yaml")
}

/// Whether `path` is a NuGet configuration file, in any letter case.
pub fn nuget_config(path: &str) -> bool {
    crate::nuget::config_file(path)
}

/// The settings file a symlink at `path` could stand for: the path itself
/// when it is a settings file, or one inside a linked folder the tools
/// follow: `.bundle` for Bundler, `.mvn` for Maven, `.cargo` for Cargo, and
/// Gradle's build-logic folders, whose contents the Count then cannot read.
pub fn linked_settings(path: &str) -> Option<String> {
    if roles(path).settings {
        return Some(path.to_owned());
    }
    let leaf = leaf(path);
    if leaf == ".bundle" {
        return Some(format!("{path}/config"));
    }
    if leaf == ".mvn" {
        return Some(format!("{path}/maven.config"));
    }
    if leaf == ".cargo" {
        return Some(format!("{path}/config.toml"));
    }
    if crate::gradle::logic_folder(path) {
        return Some(format!("{path}/build.gradle.kts"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Paths for the rows matched by suffix or predicate; every leaf name
    /// the table lists is probed besides these.
    const PATH_PROBES: &[&str] = &[
        ".cargo/config.toml",
        ".cargo/config",
        ".bundle/config",
        "settings.xml",
        "pom.xml",
        ".mvn/maven.config",
        "build.gradle",
        "settings.gradle.kts",
        "buildSrc/src/main/kotlin/Conventions.kt",
        "mise.toml",
        "mise.production.toml",
        "mise.ci.toml",
        "mise/config.toml",
        "mise/conf.d/node.toml",
        ".config/mise/config.toml",
        ".config/mise/conf.d/tools.toml",
        "mise.ci.lock",
        "go.work",
        "main.go",
        "src/main.rs",
        "main.tf",
        "app.gemspec",
        "nuget.config",
        "NuGet.Config",
        "App.csproj",
        "App.fsproj",
        "App.sln",
        "App.slnx",
        "Build.props",
        "Build.targets",
        "App.rsp",
        ".github/workflows/ci.yml",
        ".github/workflows/action.yml",
        "action.yml",
        ACTIONS_LOCK,
    ];

    /// Every probe path, at the root and nested.
    fn probes() -> Vec<String> {
        let mut names: Vec<&str> = PATH_PROBES.to_vec();
        for manager in Manager::ALL {
            let files = files(*manager);
            names.extend(files.manifests);
            names.extend(files.locks.supported.iter().chain(files.locks.unsupported));
            names.extend(files.unlocked);
            for row in files.rows {
                if let On::Leaves(leaves) = row.on {
                    names.extend(leaves);
                }
            }
        }
        names.sort_unstable();
        names.dedup();
        names
            .into_iter()
            .flat_map(|name| [name.to_owned(), format!("sub/dir/{name}")])
            .collect()
    }

    /// Every file the tools read credentials from is scanned for committed
    /// ones, and no other: the rows state the scan or why there is none, so
    /// this pins which files the hygiene check covers.
    #[test]
    fn credential_bearing_settings_are_scanned() {
        /// Files whose tools read credentials, or credentialed registry
        /// URLs, from them.
        const SCANNED: &[&str] = &[
            ".npmrc",
            ".yarnrc.yml",
            "bunfig.toml",
            "pnpm-workspace.yaml",
            "composer.json",
            "pyproject.toml",
            "uv.toml",
            "poetry.toml",
            "pip.conf",
            "pip.ini",
            "Gemfile",
            "nuget.config",
            "NuGet.Config",
            ".cargo/config.toml",
            ".cargo/config",
        ];
        for path in probes() {
            let name = path.strip_prefix("sub/dir/").unwrap_or(&path);
            assert_eq!(
                credential_scope(&path),
                SCANNED.contains(&name),
                "{path}: scanned only when listed"
            );
        }
    }

    /// At most one row of any ecosystem gives a path a verdict, so which
    /// rule decides a file never depends on the order managers are listed.
    #[test]
    fn each_path_has_at_most_one_verdict() {
        for path in probes() {
            let verdicts = Manager::ALL
                .iter()
                .flat_map(|manager| rows(*manager, &path).map(move |row| (manager, row)))
                .filter(|(_, row)| row.verdict.is_some())
                .map(|(manager, _)| manager.as_str())
                .collect::<Vec<_>>();
            assert!(verdicts.len() <= 1, "{path} has verdicts from {verdicts:?}");
        }
    }

    /// Managers the Count only reads through other files name no lockfile
    /// or manifest of their own; Gradle's one lockfile is unsupported.
    #[test]
    fn managers_without_lockfiles_or_manifests_report_none() {
        let go = files(Manager::Go).locks;
        assert!(go.supported.is_empty() && go.unsupported.is_empty() && go.readable.is_empty());
        assert!(
            files(Manager::Gradle)
                .locks
                .unsupported
                .contains(&GRADLE_LOCKFILE)
        );
        assert!(files(Manager::Gradle).manifests.is_empty());
        assert!(files(Manager::Terraform).manifests.is_empty());
        assert!(files(Manager::GithubActions).manifests.is_empty());
    }

    /// A lock the tool reads only for its own project is one it regenerates.
    #[test]
    fn project_locks_are_supported() {
        for manager in Manager::ALL {
            let locks = files(*manager).locks;
            for lock in locks.project {
                assert!(locks.supported.contains(lock), "{manager}: {lock}");
            }
        }
    }

    #[test]
    fn link_targets_resolve_inside_the_repository_only() {
        for (link, target, want) in [
            (
                ".cargo/config.toml",
                "../shared/cargo.toml",
                Some("shared/cargo.toml"),
            ),
            (
                "a/.cargo/config.toml",
                "base.toml",
                Some("a/.cargo/base.toml"),
            ),
            (
                "a/.cargo/config.toml",
                "./x/../../../c.toml",
                Some("c.toml"),
            ),
            ("a/.cargo/config.toml", "../../../c.toml", None),
            (".cargo/config.toml", "/etc/cargo.toml", None),
            (".cargo/config.toml", "", None),
            (".cargo/config.toml", "../..", None),
        ] {
            assert_eq!(
                link_target(link, target).as_deref(),
                want,
                "{link} -> {target}"
            );
        }
    }
}
