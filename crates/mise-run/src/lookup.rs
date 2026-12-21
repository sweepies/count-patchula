//! Version lists from the mise on `PATH`, run in a sandbox.
use crate::{Error, sandbox_env};
use patchula_process::{CommandSpec, Executor, Failure};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// A scratch directory that could not be made, as the run's failure.
fn io(error: std::io::Error) -> Error {
    Error::Failed(Failure::Io(error.to_string()))
}
/// The argument every lookup starts with, defined once here for the code
/// that builds and reads it.
const NO_CONFIG: &str = "--no-config";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(180);
const OUTPUT_LIMIT: usize = 16 << 20;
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
    /// The mise on `PATH`, or the plain name, whose spawn then fails.
    mise: PathBuf,
    data: PathBuf,
    /// The mise version the Count pins, which the server image ships.
    version: String,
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

/// The arguments a lookup hands mise after `--no-config`, read back from
/// its argv so a replay matches the layout the builder defines.
pub fn lookup_args(args: &[String]) -> Option<&[String]> {
    match args {
        [flag, rest @ ..] if flag.as_str() == NO_CONFIG && !rest.is_empty() => Some(rest),
        _ => None,
    }
}

impl Lookup {
    pub fn new(executor: Arc<dyn Executor>, mise: PathBuf, data: PathBuf, version: String) -> Self {
        Self {
            executor,
            mise,
            data,
            version,
            slots: tokio::sync::Semaphore::new(PARALLEL),
        }
    }
    /// The mise version the Count pins and the server image ships, under
    /// which listings are kept.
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
        // Nothing installs while looking up: mise is already there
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
        let mut spec = self.spec(self.mise.clone(), &home, &work, token, versions_host);
        configure(&mut spec);
        self.executor.run(spec).await.map_err(Error::Failed)
    }
    fn exec(spec: &mut CommandSpec, args: &[&str]) {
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
        let mut args = vec!["ls-remote", "--json", "--prerelease", "--", query.tool];
        args.extend(query.prefix);
        let out = self
            .run(query.token, query.versions_host, |spec| {
                spec.env
                    .insert("MISE_MINIMUM_RELEASE_AGE".into(), "0".into());
                Self::exec(spec, &args)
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
        let out = self
            .run(token, versions_host, |spec| {
                Self::exec(spec, &["tool", "--json", "--", tool])
            })
            .await?;
        serde_json::from_slice(&out).map_err(|e| Error::Unreadable(format!("`{tool}`: {e}")))
    }
}
