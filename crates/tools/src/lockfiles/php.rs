//! `composer.lock` through `composer update --no-install`, with PHP and
//! Composer from mise: a prebuilt static-php.dev binary and Composer's own
//! download. mise's `php` tool has only plugin backends, which no mise of the
//! Count runs.
use super::*;

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[Manager::Composer],
    tools: &["php", "composer"],
    install: Install::Php,
    proof: Proof::DeclaredAndResolved,
    run: Run::Direct,
    output: Output::Default,
};

/// The mise tool specs for PHP and Composer. Both use the http backend for
/// the static build, so no compiler or system libraries are needed.
pub(super) fn tools(php: &str, composer: &str) -> Vec<(String, String)> {
    tools_on(php, composer, std::env::consts::OS, std::env::consts::ARCH)
}

/// `tools` for a host with this `std::env::consts` OS and architecture.
pub(super) fn tools_on(php: &str, composer: &str, os: &str, arch: &str) -> Vec<(String, String)> {
    let os = match os {
        "macos" => "macos",
        _ => "linux",
    };
    vec![
        (
            format!(
                "http:php[url=https://dl.static-php.dev/static-php-cli/common/php-{{{{version}}}}-cli-{os}-{arch}.tar.gz]"
            ),
            php.to_string(),
        ),
        (
            "http:composer[url=https://getcomposer.org/download/{{version}}/composer.phar,bin=composer]".into(),
            composer.to_string(),
        ),
    ]
}

/// Whether `composer.json` sets Composer's own release-age cooldown.
fn own_cooldown(cwd: &Path) -> bool {
    std::fs::read_to_string(cwd.join("composer.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|manifest| manifest.pointer("/config/policy/cooldown").is_some())
}

impl Runner {
    pub(super) async fn composer_lock(
        &self,
        context: context::Context<'_>,
        jobs: &[&Job],
    ) -> Result<(), Failure> {
        let php = context.version("php")?;
        let full = context::numeric(&php, Some(3));
        if !full {
            return Err(
                format!("static PHP needs an exact version, not {php}; pin php to x.y.z").into(),
            );
        }
        let cwd = context.cwd();
        let packages = context.packages(jobs);
        let mut args = vec!["update".to_string()];
        if !context.maintenance {
            args.extend(packages.iter().cloned());
            // Only the transitive changes the requested versions need.
            args.extend(["--with-all-dependencies".into(), "--minimal-changes".into()]);
            // A declaration left as it is gets its version as a temporary
            // constraint for this run, which composer.json never records.
            for job in jobs.iter().filter(|j| j.exact_version) {
                if let (Some(package), Some(target)) = (job.package(), job.target()) {
                    args.extend(["--with".into(), format!("{package}:{target}")]);
                }
            }
        }
        args.extend(
            [
                "--no-install",
                "--no-scripts",
                "--no-plugins",
                "--no-interaction",
                "--no-progress",
                // The PHP version still constrains resolution; extensions and
                // system libraries describe the deployment, not this runner.
                "--ignore-platform-req=ext-*",
                "--ignore-platform-req=lib-*",
            ]
            .map(String::from),
        );
        let home = context.driver.join("composer");
        let path = |p: &str| home.join(p).to_string_lossy().into_owned();
        let mut env = vec![
            ("COMPOSER_HOME".into(), path("home")),
            ("COMPOSER_NO_AUDIT".into(), "1".into()),
            ("COMPOSER_ALLOW_SUPERUSER".into(), "1".into()),
        ];
        // Composer 2.11 reads the wait and older ones ignore the variable,
        // which would override the project's own.
        if let Some(hours) = context.refresh(jobs).and_then(context::Wait::hours)
            && !own_cooldown(&cwd)
        {
            env.push((
                "COMPOSER_POLICY_COOLDOWN_PERIOD".into(),
                format!("{hours} hours"),
            ));
        }
        let (auth, entries) = self.composer_auth();
        if let Some(auth) = auth {
            env.push(("COMPOSER_AUTH".into(), auth));
        }
        self.tool(
            context.driver,
            Invocation {
                descriptor: &DESCRIPTOR,
                tools: tools(&php, &context.version("composer")?),
                bin: caches::Bin::Composer,
                cwd: Some(cwd),
                env,
                held: credentials::Held::of(entries.iter().copied()),
                refused: None,
                public: context.public,
                args,
            },
        )
        .await?;
        context.ensure_lock_changed("composer.lock", context::Trigger::ManifestEdit)
    }
}
