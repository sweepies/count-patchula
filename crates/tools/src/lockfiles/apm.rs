//! `apm.lock.yaml` through `apm lock`, the lock-only mode of APM's CLI. It
//! resolves and downloads packages into `apm_modules/` to hash them, but deploys
//! nothing to agent targets and runs no package content; only the lock is kept.
use super::*;

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[],
    tools: &["apm"],
    install: Install::Plain,
    proof: Proof::None,
    run: Run::Direct,
    output: Output::Default,
};

impl Runner {
    pub(super) async fn apm_lock(&self, context: context::Context<'_>) -> Result<(), Failure> {
        let mut args = vec!["lock".to_string()];
        if context.maintenance {
            args.push("--update".into());
        }
        self.tool(
            context.driver,
            Invocation {
                descriptor: &DESCRIPTOR,
                tools: vec![("apm".into(), context.version("apm")?)],
                bin: caches::Bin::Apm,
                cwd: Some(context.cwd()),
                // APM clones each package from its own local bare cache.
                env: vec![("GIT_ALLOW_PROTOCOL".into(), "https:file".into())],
                held: credentials::Held::default(),
                refused: None,
                public: context.public,
                args,
            },
        )
        .await?;
        context.ensure_lock_changed("apm.lock.yaml", context::Trigger::ManifestEdit)
    }
}
