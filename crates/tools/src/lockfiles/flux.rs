//! Generated Flux bundles through `flux install --export`, run with the
//! official Flux release the bundle names. The command prints the manifests
//! the release embeds and reads nothing from the repository. The header
//! records the release and its components, but not other install options
//! such as `--registry` or `--network-policy`, so a bundle is regenerated
//! only when the release it names reproduces it exactly; one that does not
//! is refused rather than regenerated without its options.
use super::*;
use patchula_manager::flux_bundle;

/// The Flux CLI's mise spec: fluxcd's own release binaries, through aqua.
const FLUX_SPEC: &str = "aqua:fluxcd/flux2";

/// Writes the CLI's stdout to `$FLUX_EXPORT` whole, past the executor's
/// output limit.
const SHELL: &str = "\"$0\" \"$@\" >\"$FLUX_EXPORT\"";

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[],
    // The release comes from the bundle and its update, never a pin.
    tools: &[],
    install: Install::None,
    proof: Proof::None,
    run: Run::Shell,
    output: Output::Default,
    tree: Tree::Shared,
};

/// The mise version of the Flux release `version` (`v2.10.1`), which must
/// be an exact release.
fn release(version: &str) -> Result<&str, Failure> {
    version
        .strip_prefix('v')
        .filter(|v| context::numeric(v, Some(3)))
        .ok_or_else(|| Failure::Refused(format!("{version:?} is not an exact Flux release")))
}

impl Runner {
    /// Regenerate each job's bundle at its target release.
    pub(super) async fn flux_bundles(
        &self,
        context: context::Context<'_>,
        jobs: &[&Job],
    ) -> Result<(), Failure> {
        for job in jobs {
            let path = job.package().ok_or("Flux bundle job names no file")?;
            let target = job.target().ok_or("Flux bundle job names no release")?;
            let file = context.root.join(path);
            let text = std::fs::read_to_string(&file).map_err(|e| format!("{path}: {e}"))?;
            let header =
                flux_bundle::header(&text).map_err(|e| Failure::Refused(format!("{path}: {e}")))?;
            let current = self.flux_export(&context, &header, &header.version).await?;
            if flux_bundle::unpinned(&current) != flux_bundle::unpinned(&text) {
                return Err(Failure::Refused(format!(
                    "{path}: `flux install --export` at {} does not reproduce it, so it was \
                     generated with options its header does not record or edited since; \
                     regenerate it by hand",
                    header.version
                )));
            }
            let regenerated = self.flux_export(&context, &header, target).await?;
            let written = flux_bundle::header(&regenerated).map_err(|e| format!("{path}: {e}"))?;
            if written.version != target || written.components != header.components {
                return Err(format!(
                    "{path}: flux {target} wrote a bundle for {} with other components",
                    written.version
                )
                .into());
            }
            std::fs::write(&file, regenerated).map_err(|e| format!("{path}: {e}"))?;
        }
        Ok(())
    }

    /// What `flux install --export` at `version` prints for `header`'s
    /// components.
    async fn flux_export(
        &self,
        context: &context::Context<'_>,
        header: &flux_bundle::Header,
        version: &str,
    ) -> Result<String, Failure> {
        let output = tempfile::NamedTempFile::new_in(context.driver).map_err(|e| e.to_string())?;
        let args = ["-c", SHELL, "flux"]
            .into_iter()
            .map(str::to_owned)
            .chain(flux_bundle::install_args(header))
            .collect();
        self.tool(
            context.driver,
            Invocation {
                descriptor: &DESCRIPTOR,
                tools: vec![(FLUX_SPEC.into(), release(version)?.into())],
                bin: caches::Bin::Flux,
                cwd: None,
                env: vec![(
                    "FLUX_EXPORT".into(),
                    output.path().to_string_lossy().into_owned(),
                )],
                held: credentials::Held::default(),
                refused: None,
                public: context.public,
                args,
            },
        )
        .await?;
        std::fs::read_to_string(output.path()).map_err(|e| Failure::Text(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_exact_release_runs() {
        assert_eq!(release("v2.10.1").unwrap(), "2.10.1");
        for bad in [
            "2.10.1",
            "v2.10",
            "v2.10.1-rc.1",
            "v2.10.1 --registry=x",
            "latest",
        ] {
            assert!(matches!(release(bad), Err(Failure::Refused(_))), "{bad}");
        }
    }
}
