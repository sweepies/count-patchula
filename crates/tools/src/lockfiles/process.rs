use super::Runner;
use patchula_process::CommandSpec;
use std::{path::Path, time::Duration};

/// How long one tool run may take once its tools are installed.
const TOOL_TIMEOUT: Duration = Duration::from_secs(180);
/// The bytes of a run's output the executor keeps.
pub(super) const OUTPUT_LIMIT: usize = 4096;

impl Runner {
    /// A mise run in `driver`. The mise is found or installed once, by
    /// [`Runner::ready_mise`] before any store lock; a failed install fails
    /// this run and is tried again by the next.
    pub(super) async fn command(&self, driver: &Path) -> Result<CommandSpec, String> {
        let program = self.mise.path().await?;
        let home = driver.join("home");
        // The caller creates driver; failures creating HOME are reported by the
        // tool without falling back to the caller's home or credential files.
        let _ = std::fs::create_dir_all(&home);
        let mut env = patchula_mise::sandbox_env(&home, &self.mise_data);
        env.insert("MISE_AUTO_INSTALL".into(), "true".into());
        Ok(CommandSpec {
            program,
            args: vec!["--no-config".into()],
            cwd: driver.into(),
            env,
            secrets: Vec::new(),
            timeout: TOOL_TIMEOUT,
            output_limit: OUTPUT_LIMIT,
            complete_output: false,
        })
    }
}
