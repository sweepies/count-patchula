//! Version lists from the pinned mise, run in a sandbox.
use crate::{Binary, Error, sandbox_env};
use patchula_process::{CommandSpec, Executor, Failure};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// The mise package the Count pins, installed into its own tool store.
pub const PACKAGE: &str = "aqua:jdx/mise";
/// A scratch directory that could not be made, as the run's failure.
fn io(error: std::io::Error) -> Error {
    Error::Failed(Failure::Io(error.to_string()))
}
/// The literal arguments every spec starts with and the bootstrap argv is
/// built from, defined once here for the code that builds and reads it.
const NO_CONFIG: &str = "--no-config";
const INSTALL: &str = "install";
const EXEC: &str = "exec";
const SEPARATOR: &str = "--";
const PROGRAM: &str = "mise";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(180);
/// A slow host can take most of this to serve the mise archive once.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(1800);
const OUTPUT_LIMIT: usize = 16 << 20;
/// What an install may print; only its failure is read.
const INSTALL_OUTPUT_LIMIT: usize = 1 << 16;
const PARALLEL: usize = 4;

/// One version in a `mise ls-remote --json` listing. Backends leave out what
/// they do not know: Node gives a date only, GitHub backends add a release URL.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub version: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub release_url: Option<String>,
    #[serde(default)]
    pub prerelease: Option<bool>,
}

/// What to ask mise. Deliberately not Debug: it carries a token.
pub struct Query<'a> {
    pub tool: &'a str,
    /// A version prefix mise filters by, such as `lts` for Node.
    pub prefix: Option<&'a str>,
    /// Passed to mise as `MISE_GITHUB_TOKEN`, and nothing else is inherited.
    pub token: Option<&'a str>,
    /// Whether mise may read the public mise-versions mirror before upstream.
    pub versions_host: bool,
}

pub struct Lookup {
    executor: Arc<dyn Executor>,
    /// A mise to bootstrap with; it only installs and starts the pinned one.
    mise: Arc<Binary>,
    data: PathBuf,
    version: String,
    installed: tokio::sync::OnceCell<()>,
    slots: tokio::sync::Semaphore,
}

/// What `mise tool --json` says about a tool that the Count reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInfo {
    /// The backend mise picks, such as `npm:prettier` for `prettier`.
    pub backend: String,
    /// mise's message when its registry marks the tool deprecated. mise
    /// before 2026.12.9 prints no such field, which reads as not deprecated.
    #[serde(default)]
    pub deprecated: Option<String>,
}

/// The pinned spec argument `version` installs or execs.
fn pinned(version: &str) -> String {
    format!("{PACKAGE}@{version}")
}

/// What the bootstrap mise's arguments ask it to do.
pub enum Bootstrap<'a> {
    /// `install <package>`: fetch the pinned mise into the tool store.
    Install,
    /// `exec <package> -- mise <args>`: the pinned binary's own arguments.
    Exec(&'a [String]),
    /// Anything `Lookup` never builds.
    Other,
}

/// Read back the argv `Lookup` builds, so a replay matches the layout the
/// builder defines instead of re-parsing it.
pub fn bootstrap(args: &[String]) -> Bootstrap<'_> {
    fn pinned_package(package: &str) -> bool {
        package
            .strip_prefix(PACKAGE)
            .is_some_and(|rest| rest.starts_with('@') && rest.len() > 1)
    }
    match args {
        [flag, command, package]
            if flag.as_str() == NO_CONFIG
                && command.as_str() == INSTALL
                && pinned_package(package) =>
        {
            Bootstrap::Install
        }
        [flag, command, package, separator, program, rest @ ..]
            if flag.as_str() == NO_CONFIG
                && command.as_str() == EXEC
                && pinned_package(package)
                && separator.as_str() == SEPARATOR
                && program.as_str() == PROGRAM =>
        {
            Bootstrap::Exec(rest)
        }
        _ => Bootstrap::Other,
    }
}

impl Lookup {
    pub fn new(
        executor: Arc<dyn Executor>,
        mise: Arc<Binary>,
        data: PathBuf,
        version: String,
    ) -> Self {
        Self {
            executor,
            mise,
            data,
            version,
            installed: tokio::sync::OnceCell::new(),
            slots: tokio::sync::Semaphore::new(PARALLEL),
        }
    }
    /// The pinned mise version, which decides what listings look like.
    pub fn version(&self) -> &str {
        &self.version
    }
    fn spec(
        &self,
        program: PathBuf,
        home: &Path,
        work: &Path,
        token: Option<&str>,
        versions_host: bool,
    ) -> CommandSpec {
        let mut env = sandbox_env(home, &self.data);
        // Nothing installs while looking up: the pinned mise is installed first
        // and a lookup never needs another tool.
        env.insert("MISE_AUTO_INSTALL".into(), "0".into());
        env.insert(
            "MISE_USE_VERSIONS_HOST".into(),
            if versions_host { "1" } else { "0" }.into(),
        );
        // Only the token passed here is used: no `gh` login, credential command
        // or Git credential helper (the last is off by default).
        env.insert("MISE_GITHUB_GH_CLI_TOKENS".into(), "0".into());
        // Safe mode: a template in a tool's options, which the repository
        // chose, renders without `exec()` or file reads. A lookup hands mise
        // no netrc login, which safe mode would withhold.
        env.insert("MISE_SAFE".into(), "1".into());
        if let Some(token) = token {
            env.insert("MISE_GITHUB_TOKEN".into(), token.into());
        }
        CommandSpec {
            program,
            args: vec![NO_CONFIG.into()],
            cwd: work.into(),
            env,
            secrets: token.map(str::to_owned).into_iter().collect(),
            timeout: LOOKUP_TIMEOUT,
            output_limit: OUTPUT_LIMIT,
            complete_output: true,
        }
    }
    /// Each run gets its own empty working directory and home, so there is no
    /// project for mise to find and nothing to carry between runs.
    async fn run(
        &self,
        token: Option<&str>,
        versions_host: bool,
        configure: impl FnOnce(&mut CommandSpec),
    ) -> Result<Vec<u8>, Error> {
        let scratch = tempfile::tempdir().map_err(io)?;
        let (home, work) = (scratch.path().join("home"), scratch.path().join("work"));
        for dir in [&home, &work] {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        let program = self.mise.path().await.map_err(|message| {
            Error::Failed(Failure::Spawn {
                program: PROGRAM.into(),
                message,
            })
        })?;
        let mut spec = self.spec(program, &home, &work, token, versions_host);
        configure(&mut spec);
        self.executor.run(spec).await.map_err(Error::Failed)
    }
    async fn install(&self, token: Option<&str>) -> Result<(), Error> {
        self.installed
            .get_or_try_init(|| async {
                self.run(token, true, |spec| {
                    spec.args.extend([INSTALL.into(), pinned(&self.version)]);
                    spec.timeout = INSTALL_TIMEOUT;
                    spec.output_limit = INSTALL_OUTPUT_LIMIT;
                })
                .await
                .map(drop)
            })
            .await
            .map(drop)
    }
    /// The pinned mise, started through the bootstrap one with the tool store.
    fn exec(&self, spec: &mut CommandSpec, args: &[&str]) {
        spec.args.extend([
            EXEC.into(),
            pinned(&self.version),
            SEPARATOR.into(),
            PROGRAM.into(),
        ]);
        spec.args.extend(args.iter().map(|a| (*a).to_owned()));
    }
    /// List prereleases and recent releases so the Count can apply each
    /// dependency's prerelease policy and release-age wait to the same listing.
    pub async fn ls_remote(&self, query: &Query<'_>) -> Result<Vec<Release>, Error> {
        if let Some(prefix) = query.prefix {
            patchula_mise::check(prefix).map_err(Error::from)?;
        }
        crate::admit(query.tool).await?;
        let _slot = self
            .slots
            .acquire()
            .await
            .expect("the lookup never closes its slots");
        self.install(query.token).await?;
        let mut args = vec!["ls-remote", "--json", "--prerelease", "--", query.tool];
        args.extend(query.prefix);
        let out = self
            .run(query.token, query.versions_host, |spec| {
                spec.env
                    .insert("MISE_MINIMUM_RELEASE_AGE".into(), "0".into());
                self.exec(spec, &args)
            })
            .await?;
        let releases: Vec<Release> = serde_json::from_slice(&out)
            .map_err(|e| Error::Unreadable(format!("`{}`: {e}", query.tool)))?;
        if releases.is_empty() {
            return Err(Error::Empty(query.tool.into()));
        }
        Ok(releases)
    }
    /// What mise says about a tool: the backend it picks and whether its
    /// registry marks the tool deprecated. Asked with the token and versions
    /// host setting of the listing it goes with.
    pub async fn tool(
        &self,
        tool: &str,
        token: Option<&str>,
        versions_host: bool,
    ) -> Result<ToolInfo, Error> {
        crate::admit(tool).await?;
        let _slot = self
            .slots
            .acquire()
            .await
            .expect("the lookup never closes its slots");
        self.install(token).await?;
        let out = self
            .run(token, versions_host, |spec| {
                self.exec(spec, &["tool", "--json", "--", tool])
            })
            .await?;
        serde_json::from_slice(&out).map_err(|e| Error::Unreadable(format!("`{tool}`: {e}")))
    }
}
