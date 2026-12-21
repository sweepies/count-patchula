use super::Runner;
use patchula_process::CommandSpec;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// How long one tool run may take once its tools are installed.
const TOOL_TIMEOUT: Duration = Duration::from_secs(180);
/// The bytes of a run's output the executor keeps.
pub(super) const OUTPUT_LIMIT: usize = 4096;
/// The program a checkout's Git runs are, resolved on the sandbox `PATH`.
pub(super) const GIT: &str = "git";

impl Runner {
    /// A mise run in `driver`.
    pub(super) async fn command(&self, driver: &Path) -> Result<CommandSpec, String> {
        let mut spec = self.sandboxed(self.mise.clone(), driver);
        spec.args.push("--no-config".into());
        spec.env.insert("MISE_AUTO_INSTALL".into(), "true".into());
        Ok(spec)
    }

    /// A system `git` run in `driver`, found on the sandbox `PATH` with the
    /// same allowlisted environment as a mise run. Git is no tool mise
    /// manages, so it runs without mise's startup in front of it.
    pub(super) fn git_command(&self, driver: &Path) -> CommandSpec {
        self.sandboxed(GIT.into(), driver)
    }

    /// `program` run in `driver` from the sandbox environment alone.
    fn sandboxed(&self, program: PathBuf, driver: &Path) -> CommandSpec {
        let home = driver.join("home");
        // The caller creates driver; failures creating HOME are reported by the
        // tool without falling back to the caller's home or credential files.
        let _ = std::fs::create_dir_all(&home);
        CommandSpec {
            program,
            args: Vec::new(),
            cwd: driver.into(),
            env: patchula_mise_run::sandbox_env(&home, &self.mise_data),
            secrets: Vec::new(),
            timeout: TOOL_TIMEOUT,
            output_limit: OUTPUT_LIMIT,
            complete_output: false,
        }
    }
}
