//! Where mise reads configuration, tasks and lockfiles in a repository,
//! decided from paths alone.

/// asdf's tool list, which mise reads as a configuration.
pub const TOOL_VERSIONS: &str = ".tool-versions";

/// The leaf name of a repository path.
pub(crate) fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A mise lockfile name: `mise.lock`, `mise.<env>.lock`, and the `.local`
/// form of either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockName<'a> {
    env: Option<&'a str>,
    local: bool,
}

impl<'a> LockName<'a> {
    /// The base lockfile name.
    pub const BASE: &'static str = "mise.lock";

    /// Parse a lockfile leaf name.
    pub fn parse(name: &'a str) -> Option<Self> {
        if name == Self::BASE {
            return Some(Self {
                env: None,
                local: false,
            });
        }
        let stem = name.strip_prefix("mise.")?.strip_suffix(".lock")?;
        if stem == "local" {
            return Some(Self {
                env: None,
                local: true,
            });
        }
        let (env, local) = match stem.strip_suffix(".local") {
            Some(env) => (env, true),
            None => (stem, false),
        };
        (!env.is_empty() && !env.contains('.') && env != "local").then_some(Self {
            env: Some(env),
            local,
        })
    }

    /// Build the lockfile name of an environment, or of the base
    /// configuration when `env` is `None`.
    pub fn new(env: Option<&'a str>, local: bool) -> Option<Self> {
        match env {
            Some(env) if !env.is_empty() && !env.contains('.') && env != "local" => Some(Self {
                env: Some(env),
                local,
            }),
            Some(_) => None,
            None => Some(Self { env: None, local }),
        }
    }

    /// The environment this lockfile is for, if any.
    pub fn env(&self) -> Option<&'a str> {
        self.env
    }

    /// Whether this is a local checkout's own lockfile.
    pub fn local(&self) -> bool {
        self.local
    }

    /// Whether `name` is in the family of lockfile names mise may write,
    /// whether or not it parses as one environment's name.
    pub fn family(name: &str) -> bool {
        name.starts_with("mise") && name.ends_with(".lock")
    }

    /// The leaf name as mise writes it.
    pub fn name(&self) -> String {
        let local = if self.local { ".local" } else { "" };
        match self.env {
            Some(env) => format!("mise.{env}{local}.lock"),
            None => format!("mise{local}.lock"),
        }
    }
}

/// The folders mise reads configuration from inside a directory, beside
/// that directory's own `mise.toml`.
pub(crate) const CONFIG_FOLDERS: [&str; 3] = [".config/mise/", ".mise/", "mise/"];

/// Whether `name` is `<stem>.toml` or `<stem>.<x>.toml` with `x` not
/// empty: the plain file and its `.local`, environment and environment
/// `.local` variants.
pub(crate) fn variant(name: &str, stem: &str) -> bool {
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_suffix(".toml"))
        .is_some_and(|rest| rest.is_empty() || rest.len() > 1 && rest.starts_with('.'))
}

/// The directory a mise configuration at `path` configures, with its
/// trailing slash, or none when mise reads no configuration by that name.
///
/// The names, from mise 2026.12.15 (the version the server image ships):
/// `src/config/mod.rs` builds `DEFAULT_CONFIG_FILENAMES` from
/// `SHARED_CONFIG_FILENAMES`, `LOCAL_OVERRIDE_CONFIG_FILENAMES` and
/// `env_config_patterns`, each relative to a directory mise walks up
/// through. With `<dir>` each of `.config/mise`, `.mise` and `mise`:
///
/// - `mise.toml`, `.mise.toml`, `.config/mise.toml`, and the
///   `.local`, `<env>` and `<env>.local` variants of each
///   (`mise.local.toml`, `.mise.prod.toml`, `.config/mise.prod.local.toml`);
/// - `<dir>/config.toml` and its variants (`mise/config.local.toml`);
/// - `.config/mise/mise.toml` and `.config/mise/mise.local.toml`, with
///   no environment variants;
/// - `<dir>/conf.d/*.toml`, any name, environment suffixed or not, but
///   not a hidden one (`config_glob`);
/// - `<dir>/conf.d/<folder>/mise.toml` and its variants, the folder not
///   hidden (`is_conf_d_folder_file`).
///
/// `MISE_DEFAULT_CONFIG_FILENAME` and `MISE_OVERRIDE_CONFIG_FILENAMES`
/// replace these only from the environment or a `.miserc.toml`, which
/// counts below. `src/config/miserc.rs` (`find_miserc_files`) reads
/// `.miserc.toml`, `.miserc.local.toml` and `.config/miserc.toml` in each
/// directory; they can choose the environment and those overrides.
/// `.tool-versions`, also in the list, holds versions only.
///
/// Every file named `mise.toml` or a variant configures its own
/// directory, where mise reads it when run there. One mise reads from an
/// ancestor, such as `.config/mise.toml` or `mise/conf.d/x.toml`,
/// configures that ancestor: from there mise reads it in every folder
/// below.
pub fn config_root(path: &str) -> Option<&str> {
    // Every name below is a `.toml` file.
    if !path.ends_with(".toml") {
        return None;
    }
    let leaf = leaf(path);
    let dir = &path[..path.len() - leaf.len()];
    // A folder form names the directory above the folder.
    for folder in CONFIG_FOLDERS {
        for (at, _) in path.match_indices(folder) {
            if at != 0 && path.as_bytes()[at - 1] != b'/' {
                continue;
            }
            let rest = &path[at + folder.len()..];
            let read = match rest.split('/').collect::<Vec<_>>()[..] {
                [name] => {
                    variant(name, "config")
                        || folder == ".config/mise/"
                            && matches!(name, "mise.toml" | "mise.local.toml")
                }
                ["conf.d", name] => name.ends_with(".toml") && !name.starts_with('.'),
                ["conf.d", fragment, name] => !fragment.starts_with('.') && variant(name, "mise"),
                _ => false,
            };
            if read {
                return Some(&path[..at]);
            }
        }
    }
    // `.config/mise.toml` and `.config/miserc.toml` name the directory
    // above `.config`.
    if let Some(above) = dir
        .strip_suffix(".config/")
        .filter(|above| above.is_empty() || above.ends_with('/'))
        && (variant(leaf, "mise") || leaf == "miserc.toml")
    {
        return Some(above);
    }
    (variant(leaf, "mise")
        || variant(leaf, ".mise")
        || matches!(leaf, ".miserc.toml" | ".miserc.local.toml"))
    .then_some(dir)
}

/// The environment of a configuration at `path`, as mise's
/// `extract_env_from_config_path` (`src/lockfile.rs`) reads it with
/// `^(?:\.?mise|config)\.([^.]+)(?:\.local)?\.toml$`: `ci` for
/// `mise.ci.toml`, `.mise.ci.toml`, `config.ci.toml` or `mise.ci.local.toml`,
/// none for a base or plain local one.
pub fn config_env(path: &str) -> Option<&str> {
    let stem = leaf(path).strip_suffix(".toml")?;
    let stem = stem.strip_suffix(".local").unwrap_or(stem);
    let env = [".mise.", "mise.", "config."]
        .iter()
        .find_map(|prefix| stem.strip_prefix(prefix))?;
    (!env.is_empty() && !env.contains('.') && env != "local").then_some(env)
}

/// Whether mise counts a configuration named `leaf` as local, a file each
/// checkout keeps for itself: one with `.local.` in its name
/// (`is_local_config` in `src/lockfile.rs`).
pub fn local_config(leaf: &str) -> bool {
    leaf.contains(".local.")
}

/// Whether `path` is a `.miserc.toml`, which can rename every other
/// configuration file and choose the environment.
pub fn miserc(path: &str) -> bool {
    matches!(leaf(path), ".miserc.toml" | ".miserc.local.toml")
        || path == ".config/miserc.toml"
        || path.ends_with("/.config/miserc.toml")
}

/// Whether `path` is a mise configuration file: one `config_root` names a
/// directory for.
pub fn config_file(path: &str) -> bool {
    config_root(path).is_some()
}

/// Whether `path` is a file mise reads tools from by its name, as the Count
/// does: a configuration (`config_root`) other than a `.miserc.toml`, which
/// holds settings only, and a local one, which each checkout keeps for
/// itself (`local_config`); or a `.tool-versions`.
pub fn tools_file(path: &str) -> bool {
    let leaf = leaf(path);
    leaf == TOOL_VERSIONS || (config_file(path) && !miserc(path) && !local_config(leaf))
}

/// The lockfile mise writes the tools of the configuration at `path` to
/// (`lockfile_path_for_config` in mise 2026.12.15's `src/lockfile.rs`):
/// `mise.lock` beside it, `mise.<env>.lock` for an environment
/// configuration, and `.local` in either name for a local one. A `conf.d`
/// file, and a `conf.d` folder's `mise.toml`, share the lockfile of the
/// folder that holds `conf.d`. `None` for a path mise reads no
/// configuration from.
pub fn lockfile_of(path: &str) -> Option<String> {
    config_root(path)?;
    let leaf = leaf(path);
    let name = LockName::new(config_env(leaf), local_config(leaf))?.name();
    let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let parent_name = parent.rsplit('/').next().unwrap_or(parent);
    let above =
        |dir: &'_ str| -> String { dir.rsplit_once('/').map_or("", |(up, _)| up).to_owned() };
    // `is_conf_d_folder_file` in `src/config/mod.rs`: a `mise.*.toml` in a
    // folder of a `conf.d` that `mise` or `.mise` holds.
    let owner = above(&above(parent));
    let folder_fragment = leaf.starts_with("mise.")
        && !parent_name.starts_with('.')
        && above(parent).rsplit('/').next() == Some("conf.d")
        && matches!(owner.rsplit('/').next(), Some("mise" | ".mise"));
    let dir = if parent_name == "conf.d" {
        above(parent)
    } else if folder_fragment {
        above(&above(parent))
    } else {
        parent.to_owned()
    };
    Some(if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    })
}

/// The directory mise roots the configuration at `path` in
/// (`spelled_config_root` in mise 2026.12.15's
/// `src/config/config_file/config_root.rs`): the project for most names,
/// but its own folder for a `conf.d` folder's `mise.toml`, for
/// `.config/mise/mise.toml` and for a configuration in `.config/.mise`,
/// which only a mise started in `.config` reads. mise keeps one tool's requests from the
/// configurations of one root together, and lets a configuration of
/// another root replace them. `None` for a path mise reads no configuration
/// from.
pub fn owner_root(path: &str) -> Option<&str> {
    let root = config_root(path)?;
    let leaf = leaf(path);
    let parent = &path[..path.len() - leaf.len()];
    let folder = parent.trim_end_matches('/');
    let parent_name = folder.rsplit('/').next().unwrap_or(folder);
    let above = folder.rsplit_once('/').map_or("", |(up, _)| up);
    let owner = above.rsplit_once('/').map_or("", |(up, _)| up);
    let fragment = leaf.starts_with("mise.")
        && !parent_name.starts_with('.')
        && above.rsplit('/').next() == Some("conf.d")
        && matches!(owner.rsplit('/').next(), Some("mise" | ".mise"));
    let config_mise = matches!(leaf, "mise.toml" | "mise.local.toml")
        && (folder == ".config/mise" || folder.ends_with("/.config/mise"));
    let config_dot_mise = folder == ".config/.mise" || folder.ends_with("/.config/.mise");
    Some(if fragment || config_mise || config_dot_mise {
        parent
    } else {
        root
    })
}

/// Whether `path` is a lockfile mise writes for configurations the Count
/// reads: `mise.lock`, or an environment's `mise.<env>.lock`. A local
/// configuration's lockfile is the checkout's own, as the configuration is.
pub fn lockfile(path: &str) -> bool {
    LockName::parse(leaf(path)).is_some_and(|name| !name.local())
}

/// Whether mise reads `path` by its name: a configuration file, or a
/// `.tool-versions`. mise reads any other file only as a task file a
/// configuration includes, which only that configuration tells.
pub fn loaded_by_name(path: &str) -> bool {
    config_file(path) || leaf(path) == TOOL_VERSIONS
}

/// Whether `path` lies below a directory where mise keeps a lockfile's
/// dependency sidecars, the `package.json` and `aube-lock.yaml` of an npm
/// tool or the `pyproject.toml` and `uv.lock` of a pipx one
/// (`sidecar_root_in` in mise's `src/lockfile/graph.rs`): `.mise/locks/`
/// beside a lockfile, or below a lockfile in `.mise`, and
/// `.config/mise/locks/` for a lockfile in `.config` or `.config/mise`.
/// No other manager reads or writes anything there; mise writes and removes
/// its own files (`SIDECAR_FILES`).
pub fn sidecar(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    let below = |root: &[&str]| {
        segments
            .windows(root.len())
            .enumerate()
            .any(|(i, window)| window == root && i + root.len() < segments.len())
    };
    below(&[".mise", "locks"]) || below(&[".config", "mise", "locks"])
}

/// The files mise writes in a sidecar directory: each graph's project and
/// lock (`files` of `AubeLock` and `UvLock` in mise's
/// `src/lockfile/graph.rs`).
pub const SIDECAR_FILES: &[&str] = &[
    "package.json",
    "aube-lock.yaml",
    "pyproject.toml",
    "uv.lock",
];

/// mise's default task directories, relative to a config's folder, which it
/// searches when the config sets no `task_config.includes`
/// (`DEFAULT_TASK_INCLUDES` in mise's `src/config/mod.rs`).
pub(crate) const TASK_DIRECTORIES: &[&str] = &[
    "mise-tasks",
    ".mise-tasks",
    ".mise/tasks",
    ".config/mise/tasks",
    "mise/tasks",
];

/// Whether a directory walk for task files skips `below`, a path relative
/// to the walk's root, as configuration. mise's
/// `is_mise_config_file_in_task_include` (`src/config/mod.rs`) matches
/// `DEFAULT_CONFIG_FILENAMES` (see `config_root`) against the relative
/// path and the file name. The walk never enters a hidden folder, and
/// with no `MISE_ENV` that leaves `mise.toml` and `mise.local.toml` under
/// any folder, and `mise/config.toml`, `mise/config.local.toml`,
/// `mise/conf.d/*.toml` and `mise/conf.d/*/mise.toml` and
/// `mise.local.toml` at the root.
pub(crate) fn walk_config(below: &str) -> bool {
    matches!(leaf(below), "mise.toml" | "mise.local.toml")
        || matches!(
            below.split('/').collect::<Vec<_>>()[..],
            ["mise", "config.toml" | "config.local.toml"]
                | ["mise", "conf.d", _]
                | ["mise", "conf.d", _, "mise.toml" | "mise.local.toml"]
        ) && below.ends_with(".toml")
}

/// `path` relative to `directory`, when it lies below it, through no
/// hidden name and as nothing mise reads as configuration there: what a
/// task directory walk loads.
pub(crate) fn walked<'a>(directory: &str, path: &'a str) -> Option<&'a str> {
    let below = if directory.is_empty() {
        path
    } else {
        path.strip_prefix(directory)?.strip_prefix('/')?
    };
    (!below.is_empty()
        && !below.split('/').any(|part| part.starts_with('.'))
        && !walk_config(below))
    .then_some(below)
}

/// Whether `path` lies in one of mise's default task directories of some
/// folder: a file task, or a TOML task file, of a configuration there that
/// sets no includes.
pub fn in_task_directory(path: &str) -> bool {
    TASK_DIRECTORIES.iter().any(|dir| {
        path.match_indices(&format!("{dir}/")).any(|(at, marker)| {
            (at == 0 || path.as_bytes()[at - 1] == b'/')
                && walked(&path[..at + marker.len() - 1], path).is_some()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every name mise 2026.12.15 reads configuration by, root and nested,
    /// with the directory it configures.
    #[test]
    fn mise_config_names_are_the_ones_mise_reads() {
        for (name, root) in [
            ("mise.toml", ""),
            ("mise.local.toml", ""),
            ("mise.prod.toml", ""),
            ("mise.prod.local.toml", ""),
            ("mise.ci.linux.toml", ""),
            (".mise.toml", ""),
            (".mise.local.toml", ""),
            (".mise.prod.toml", ""),
            (".mise.prod.local.toml", ""),
            (".config/mise.toml", ""),
            (".config/mise.local.toml", ""),
            (".config/mise.prod.toml", ""),
            (".config/mise.prod.local.toml", ""),
            (".config/mise/config.toml", ""),
            (".config/mise/config.local.toml", ""),
            (".config/mise/config.prod.toml", ""),
            (".config/mise/config.prod.local.toml", ""),
            (".config/mise/mise.toml", ""),
            (".config/mise/mise.local.toml", ""),
            (".config/mise/conf.d/node.toml", ""),
            (".config/mise/conf.d/node.prod.toml", ""),
            (".config/mise/conf.d/git/mise.toml", ""),
            (".config/mise/conf.d/git/mise.local.toml", ""),
            (".config/mise/conf.d/git/mise.prod.toml", ""),
            (".mise/config.toml", ""),
            (".mise/config.local.toml", ""),
            (".mise/config.prod.toml", ""),
            (".mise/conf.d/node.toml", ""),
            (".mise/conf.d/git/mise.toml", ""),
            (".mise/conf.d/git/mise.prod.local.toml", ""),
            ("mise/config.toml", ""),
            ("mise/config.local.toml", ""),
            ("mise/config.prod.toml", ""),
            ("mise/conf.d/node.toml", ""),
            ("mise/conf.d/git/mise.toml", ""),
            (".miserc.toml", ""),
            (".miserc.local.toml", ""),
            (".config/miserc.toml", ""),
            // A `mise.toml` configures its own folder, wherever it is.
            ("mise/mise.toml", "mise/"),
            (".mise/mise.local.toml", ".mise/"),
            (".config/mise/mise.prod.toml", ".config/mise/"),
            ("tools/mise/mise.toml", "tools/mise/"),
            (".config/.mise.toml", ".config/"),
        ] {
            assert_eq!(config_root(name), Some(root), "{name}");
            let nested = format!("app/{name}");
            assert_eq!(
                config_root(&nested),
                Some(format!("app/{root}").as_str()),
                "{nested}"
            );
        }
    }

    /// Other TOML files in and around mise's folders are not configuration:
    /// a crate named `mise`, task files, hidden `conf.d` files, names mise
    /// does not read.
    #[test]
    fn other_toml_files_in_mise_folders_are_not_configuration() {
        for name in [
            "crates/mise/Cargo.toml",
            "mise/Cargo.toml",
            "mise/tools.toml",
            "mise/tasks.toml",
            "mise/tasks/build.toml",
            ".mise/tools.toml",
            ".mise/tasks/build.toml",
            ".config/mise/tools.toml",
            ".config/mise/settings.toml",
            "mise/conf.d/.node.toml",
            "mise/conf.d/node.json",
            "mise/conf.d/git/tools.toml",
            "nginx/conf.d/site.toml",
            "mise/config/x.toml",
            "mise/configs.toml",
            "mise.toml.bak",
            "mise..toml",
            "mymise.toml",
            "notmise/config.toml",
            ".config/mise/config..toml",
            ".miserc",
            ".miserc.yaml",
            "miserc.toml",
            "x.config/miserc.toml",
            ".tool-versions",
        ] {
            assert!(!config_file(name), "{name}");
            assert!(!config_file(&format!("app/{name}")), "app/{name}");
        }
    }

    #[test]
    fn lockfile_names_parse_their_environment_and_local_form() {
        let base = LockName::parse("mise.lock").unwrap();
        assert_eq!(base.env(), None);
        assert!(!base.local());
        assert_eq!(base.name(), "mise.lock");

        let ci = LockName::parse("mise.ci.lock").unwrap();
        assert_eq!(ci.env(), Some("ci"));
        assert!(!ci.local());
        assert_eq!(ci.name(), "mise.ci.lock");

        let local = LockName::parse("mise.local.lock").unwrap();
        assert_eq!(local.env(), None);
        assert!(local.local());
        assert_eq!(local.name(), "mise.local.lock");

        let ci_local = LockName::parse("mise.ci.local.lock").unwrap();
        assert_eq!(ci_local.env(), Some("ci"));
        assert!(ci_local.local());
        assert_eq!(ci_local.name(), "mise.ci.local.lock");

        for name in [
            "mise..lock",
            "mise..local.lock",
            "mise.ci.linux.lock",
            "miselock",
            "other.lock",
        ] {
            assert_eq!(LockName::parse(name), None, "{name}");
        }
    }

    /// The root mise keeps a configuration's tool requests under: the
    /// project, or the configuration's own folder where mise roots it there.
    #[test]
    fn owner_roots_follow_mise() {
        for (name, root) in [
            ("mise.toml", ""),
            (".config/mise.toml", ""),
            (".config/.mise.toml", ".config/"),
            (".mise/config.toml", ""),
            (".config/mise/config.toml", ""),
            (".config/mise/mise.toml", ".config/mise/"),
            ("mise/conf.d/node.toml", ""),
            ("mise/conf.d/git/mise.toml", "mise/conf.d/git/"),
            ("mise-tasks/mise.toml", "mise-tasks/"),
            (".config/.mise/config.toml", ".config/.mise/"),
            (".config/.mise/config.prod.toml", ".config/.mise/"),
        ] {
            assert_eq!(owner_root(name), Some(root), "{name}");
            let nested = format!("app/{name}");
            assert_eq!(
                owner_root(&nested),
                Some(format!("app/{root}").as_str()),
                "{nested}"
            );
        }
    }
}
