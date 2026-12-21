//! `PklProject.deps.json` through `pkl project resolve`.
//!
//! A `PklProject` is a Pkl module, and `pkl project resolve` evaluates it,
//! so Pkl never sees the repository's: the Count reads the project's
//! dependencies without evaluating it (`patchula_config::pkl_project`),
//! renders a project that declares exactly those, and resolves that in a
//! scratch directory outside the checkout. Only the lock comes back. The
//! lock Pkl writes depends only on the dependencies' names, URIs and
//! checksums, never on how the project is written or what else it sets;
//! `pkl project resolve` reads no `evaluatorSettings` of the project
//! either. So the rendered project's lock is the one the repository's own
//! would get.
//!
//! Pkl reads `~/.pkl/settings.pkl` from the home its user account names,
//! whatever `HOME` says, and keeps a package cache there. The run passes a
//! settings module of the Count's own and `--no-cache`, so neither the
//! Count's user's settings nor a cache shared with other runs is read.
//!
//! A project with a local dependency (`import("…")`) is refused: the lock
//! records that project's own package, read from its `package` section, and
//! its dependencies, which the Count does not render. So is a project that
//! another project's committed lock records as a local dependency: that
//! lock would go stale beside this one, and Pkl refuses to evaluate it.
use super::*;
use patchula_config::{PklProjectSource, pkl_literal, pkl_project, render_pkl_project};
use patchula_http::Auth;
use patchula_manager::pkl::{PKL_PROJECT, PKL_PROJECT_LOCK};

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[Manager::Pkl],
    tools: &["pkl"],
    install: Install::Plain,
    proof: Proof::Declared,
    run: Run::Direct,
    output: Output::Default,
    tree: Tree::Shared,
};

/// The reason a project's lock is not regenerated.
fn refusal(directory: &str, why: &str) -> Failure {
    Failure::Refused(format!(
        "{PKL_PROJECT_LOCK} in {} is not regenerated: {why}",
        context::describe_dir(directory)
    ))
}

/// `relative`, a path a lock records from `directory`, as a repository
/// path; `None` when it climbs out of the repository or is absolute.
fn resolve(directory: &str, relative: &str) -> Option<String> {
    if relative.starts_with('/') || relative.contains('\\') {
        return None;
    }
    let mut parts: Vec<&str> = directory.split('/').filter(|p| !p.is_empty()).collect();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// What a `PklProject.deps.json` records for each dependency key: its
/// `uri` and, for a local dependency, its `path`.
#[derive(serde::Deserialize)]
struct Lock {
    #[serde(rename = "resolvedDependencies")]
    resolved: BTreeMap<String, Resolved>,
}
#[derive(serde::Deserialize)]
struct Resolved {
    #[serde(rename = "type")]
    kind: String,
    uri: String,
    path: Option<String>,
}

/// The directories, as repository paths, of the projects `lock` records as
/// local dependencies of the project in `directory`. A lock that cannot be
/// read, or a local path that leaves the repository, is an error.
fn local_dependencies(directory: &str, lock: &str) -> Result<Vec<String>, String> {
    let lock: Lock = serde_json::from_str(lock).map_err(|e| e.to_string())?;
    lock.resolved
        .values()
        .filter(|resolved| resolved.kind == "local")
        .map(|resolved| {
            resolved
                .path
                .as_deref()
                .and_then(|path| resolve(directory, path))
                .ok_or_else(|| "a local dependency's path leaves the repository".to_owned())
        })
        .collect()
}

/// Whether `lock` resolves the package `package` names, requested at
/// `requested`, to that version or a later one of the same major version:
/// Pkl locks the newest version any package in the graph asks for.
pub(super) fn locked(lock: &str, package: &str, requested: &str) -> bool {
    let Ok(lock) = serde_json::from_str::<Lock>(lock) else {
        return false;
    };
    let Ok(wanted) = semver::Version::parse(requested) else {
        return false;
    };
    let path = patchula_config::pkl_uri_path(package, requested);
    let Some(base) = path.strip_suffix(&format!("@{requested}")) else {
        return false;
    };
    let key = format!("package://{base}@{}", wanted.major);
    lock.resolved.get(&key).is_some_and(|resolved| {
        resolved.kind == "remote"
            && resolved
                .uri
                .strip_prefix(&format!("projectpackage://{base}@"))
                .and_then(|version| semver::Version::parse(version).ok())
                .is_some_and(|version| version.major == wanted.major && version >= wanted)
    })
}

impl Runner {
    /// The settings module a Pkl run reads, with an `Authorization` header
    /// for each tools entry Pkl can be told about, and the entries used.
    ///
    /// Pkl adds a header to every request whose URL a glob matches. An
    /// entry's prefix covers whole path segments, so `<prefix>/**` matches
    /// exactly the URLs below it that Pkl fetches (each is a package path
    /// with a version). A prefix holding a character Pkl's glob compiler
    /// treats specially is left out: the glob metacharacters, and `@`, `+`,
    /// `!`, `(` and `)`, which it reads as extglob syntax (`@` matches a
    /// literal `+`, not `@`, and an unbalanced `)` fails the run). So is
    /// an entry that encloses another operator entry, for any
    /// installation: the Count's own requests under the inner one take the
    /// inner one's credentials or none, but Pkl would send the outer one's.
    fn pkl_settings(&self) -> (String, Vec<&patchula_http::Credential>) {
        use base64::Engine;
        let mut headers = Vec::new();
        let mut entries = Vec::new();
        for entry in &self.registries {
            let encloses_another = self
                .entries
                .iter()
                .any(|other| other != entry && entry.encloses(other));
            if encloses_another || entry.prefix().contains(PKL_GLOB_SPECIAL) {
                continue;
            }
            let value = match &entry.auth {
                Auth::Bearer { token } => format!("Bearer {token}"),
                Auth::Basic { username, password } => format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD
                        .encode(format!("{username}:{password}"))
                ),
                Auth::Withheld | Auth::Anonymous => continue,
            };
            headers.push(format!(
                "    [{}] {{ [\"Authorization\"] = {} }}\n",
                pkl_literal(&format!("{}/**", entry.prefix())),
                pkl_literal(&value)
            ));
            entries.push(entry);
        }
        let mut settings = String::from("amends \"pkl:settings\"\n");
        if !headers.is_empty() {
            settings.push_str("\nhttp {\n  headers {\n");
            settings.extend(headers);
            settings.push_str("  }\n}\n");
        }
        (settings, entries)
    }

    pub(super) async fn pkl_lock(&self, context: context::Context<'_>) -> Result<(), Failure> {
        let cwd = context.cwd();
        let directory = context.directory;
        let text = std::fs::read_to_string(cwd.join(PKL_PROJECT))
            .map_err(|_| format!("tool did not find {}", join(directory, PKL_PROJECT)))?;
        let project = pkl_project(&text).map_err(|why| refusal(directory, &why))?;
        let mut dependencies = Vec::new();
        for dependency in &project.dependencies {
            match &dependency.source {
                PklProjectSource::Remote { uri, sha256 } => dependencies.push((
                    dependency.name.as_str(),
                    uri.value.as_str(),
                    sha256.as_ref().map(|s| s.value.as_str()),
                )),
                PklProjectSource::Local { .. } => {
                    return Err(refusal(
                        directory,
                        "the project has a local dependency, whose package and dependencies the lock records from the other project, which the Count does not read",
                    ));
                }
            }
        }
        // Another project's lock that records this one as a local
        // dependency holds its packages too.
        for (path, file) in context.baseline {
            if patchula_manager::roles::leaf(path) != PKL_PROJECT_LOCK
                || contract::directory(path) == directory
            {
                continue;
            }
            let other = contract::directory(path);
            let locals = local_dependencies(other, &file.content).map_err(|why| {
                refusal(
                    directory,
                    &format!(
                        "the lock in {} cannot be read to tell whether it depends on this project ({why})",
                        context::describe_dir(other)
                    ),
                )
            })?;
            if locals.iter().any(|local| local == directory) {
                return Err(refusal(
                    directory,
                    &format!(
                        "the project in {} depends on this one locally, and its lock would go stale",
                        context::describe_dir(other)
                    ),
                ));
            }
        }
        let scratch = tempfile::Builder::new()
            .prefix("pkl-")
            .tempdir_in(context.driver)
            .map_err(|e| e.to_string())?;
        let project_dir = scratch.path().join("project");
        std::fs::create_dir_all(&project_dir).map_err(|e| e.to_string())?;
        std::fs::write(
            project_dir.join(PKL_PROJECT),
            render_pkl_project(dependencies),
        )
        .map_err(|e| e.to_string())?;
        let (settings, entries) = self.pkl_settings();
        let settings_path = scratch.path().join("settings.pkl");
        let mut private = context::Private::default();
        private.write(&settings_path, &settings)?;
        let path = |p: &Path| p.to_string_lossy().into_owned();
        self.tool(
            context.driver,
            Invocation {
                descriptor: &DESCRIPTOR,
                tools: vec![("pkl".into(), context.version("pkl")?)],
                bin: caches::Bin::Pkl,
                cwd: Some(scratch.path().to_owned()),
                env: Vec::new(),
                held: credentials::Held::of(entries.iter().copied()),
                refused: None,
                public: context.public,
                args: vec![
                    "project".into(),
                    "resolve".into(),
                    "--no-cache".into(),
                    "--settings".into(),
                    path(&settings_path),
                    "--color".into(),
                    "never".into(),
                    path(&project_dir),
                ],
            },
        )
        .await?;
        drop(private);
        let written = std::fs::read_to_string(project_dir.join(PKL_PROJECT_LOCK))
            .map_err(|_| format!("tool did not produce {PKL_PROJECT_LOCK}"))?;
        // The lock may rightly stay as it was: raising a declared version
        // that another package in the graph already asks past changes
        // nothing Pkl resolves. `validate_targets` proves the target.
        std::fs::write(cwd.join(PKL_PROJECT_LOCK), written).map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Characters Pkl 0.33's `GlobResolver` does not match literally in a
/// header pattern.
const PKL_GLOB_SPECIAL: &[char] = &['*', '?', '[', ']', '{', '}', '\\', '@', '+', '!', '(', ')'];

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"{
  "schemaVersion": 1,
  "resolvedDependencies": {
    "package://example.test/lib@1": {
      "type": "local",
      "uri": "projectpackage://example.test/lib@1.0.0",
      "path": "../lib"
    },
    "package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1": {
      "type": "remote",
      "uri": "projectpackage://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.2",
      "checksums": {
        "sha256": "ab5ec52c453bda3db3b4cb7302a8700ddb4565febc532d5173c0b97e317785d1"
      }
    },
    "package://github.com/jdx/hk/releases/download/v1.21.0/hk@1": {
      "type": "remote",
      "uri": "projectpackage://github.com/jdx/hk/releases/download/v1.21.0/hk@1.21.0"
    }
  }
}"#;

    /// The lock proves a request when it resolves the version asked for or
    /// a newer one of the same major version, as Pkl's highest-wins
    /// resolution may.
    #[test]
    fn a_lock_proves_the_version_it_resolves() {
        let toml = "pkg.pkl-lang.org/pkl-pantry/pkl.toml";
        assert!(locked(LOCK, toml, "1.0.2"));
        assert!(locked(LOCK, toml, "1.0.1"));
        assert!(!locked(LOCK, toml, "1.0.3"));
        assert!(!locked(LOCK, toml, "2.0.0"));
        let hk = "github.com/jdx/hk/releases/download/v%version%/hk";
        assert!(locked(LOCK, hk, "1.21.0"));
        // A release URI's key holds its tag, so another version is another
        // key.
        assert!(!locked(LOCK, hk, "1.20.0"));
        // A local project is no package.
        assert!(!locked(LOCK, "example.test/lib", "1.0.0"));
        assert!(!locked("{", toml, "1.0.2"));
    }

    #[test]
    fn local_dependencies_resolve_against_the_project() {
        assert_eq!(
            local_dependencies("apps/app", LOCK).unwrap(),
            ["apps/lib".to_string()]
        );
        assert_eq!(local_dependencies("app", LOCK).unwrap(), ["lib"]);
        assert!(local_dependencies("", LOCK).is_err());
        assert!(local_dependencies("app", "not json").is_err());
        assert_eq!(resolve("a/b", "./../c/"), Some("a/c".into()));
        assert_eq!(resolve("a", "/etc"), None);
    }

    /// An entry whose prefix Pkl's glob would not match literally gets no
    /// header: `@` compiles to a literal `+`, so `/@scope/**` would send the
    /// credential to `/+scope` paths instead.
    #[test]
    fn pkl_gets_no_header_for_a_prefix_its_glob_misreads() {
        let entry = |prefix: &str| {
            patchula_http::Credential::new(
                prefix,
                Auth::Bearer {
                    token: "tok".into(),
                },
            )
            .unwrap()
            .for_tools()
        };
        let entries = [
            entry("https://pkg.acme.dev/@scope"),
            entry("https://pkg.acme.dev/c++"),
            entry("https://pkg.acme.dev/a(b)"),
            entry("https://pkg.acme.dev/plain"),
        ];
        let runner = Runner::new(std::env::temp_dir(), "").with_registries(&entries);
        let (settings, used) = runner.pkl_settings();
        assert_eq!(used.len(), 1);
        assert_eq!(used[0].prefix(), entries[3].prefix());
        assert!(
            settings.contains("https://pkg.acme.dev/plain/**"),
            "{settings}"
        );
        assert!(!settings.contains("scope"), "{settings}");
    }
}
