//! `go.sum` through `go get` and `go mod tidy` (or `go mod download` where
//! tidy fails), with Go from mise and credentials for Go and Git in
//! `~/.netrc`, gone when the run finishes.
use super::*;

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[],
    tools: &["go"],
    install: Install::Plain,
    proof: Proof::Declared,
    run: Run::Direct,
    output: Output::Default,
};

/// The Go to run: the newest of the pin and the edited `go.mod`'s `go` and
/// `toolchain` directives. With GOTOOLCHAIN=local, an older Go refuses a
/// module that requires a newer one, which an update itself may introduce.
pub(super) fn go_version(cwd: &Path, pinned: &str) -> Result<String, String> {
    use patchula_versioning::Ecosystem as Scheme;
    let text = std::fs::read_to_string(cwd.join("go.mod")).map_err(|e| e.to_string())?;
    let mut best = pinned.to_string();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let version = match (words.next(), words.next()) {
            (Some("go"), Some(v)) => v,
            (Some("toolchain"), Some(v)) => v.strip_prefix("go").unwrap_or(v),
            _ => continue,
        };
        // Only plain release versions select a toolchain.
        if !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            continue;
        }
        if let (Ok(candidate), Ok(current)) =
            (Scheme::Loose.parse(version), Scheme::Loose.parse(&best))
            && Scheme::Loose.order(&candidate, &current).is_gt()
        {
            best = version.to_string();
        }
    }
    Ok(best)
}

impl Runner {
    /// Regenerate the go.sum of one directory: each targeted job's module
    /// moves with `go get`, then `go mod tidy` drops the checksums of the
    /// versions they replaced, which `go get` leaves behind. Where tidy
    /// fails, as it does when the module imports a package that is generated
    /// but not committed, `go mod download` runs instead and the branch
    /// warns that go.sum may keep stale lines.
    pub(super) async fn go_locks(
        &self,
        context: context::Context<'_>,
        jobs: &[&Job],
        warnings: &mut Vec<String>,
    ) -> Result<(), Failure> {
        let cwd = context.cwd();
        let dir = cwd.to_string_lossy().into_owned();
        let go = go_version(&cwd, &context.version("go")?)?;
        // Credentials for Go and Git in `~/.netrc`, gone when Go
        // finishes, and their hosts private to Go.
        let (netrc, hosts, entries) = self.netrc();
        let credentials = credentials::Held::of(entries.iter().copied());
        let _netrc = context.write_netrc(&netrc, &hosts)?;
        // Go writes its module cache read-only by default, which a plain
        // `rm -rf` or a scratch directory's cleanup then cannot remove;
        // `-modcacherw` keeps it writable, cached or not.
        let mut env = vec![("GOFLAGS".to_string(), "-modcacherw".to_string())];
        if !hosts.is_empty() {
            env.push(("GOPRIVATE".to_string(), hosts.join(",")));
        }
        let run = Go {
            context: &context,
            go: &go,
            env: &env,
            credentials: &credentials,
        };
        let mut calls = Vec::new();
        for job in jobs {
            if let Some(package) = job.package() {
                calls.push(vec![
                    "-C".into(),
                    dir.clone(),
                    "get".into(),
                    format!("{package}@{}", job.target().ok_or("missing Go target")?),
                ]);
            }
        }
        let tidy = calls.len();
        calls.push(vec!["-C".into(), dir.clone(), "mod".into(), "tidy".into()]);
        match self.go_calls(&run, &calls).await {
            Ok(()) => Ok(()),
            // Every `go get` finished; only tidy failed.
            Err((step, error)) if step == tidy => {
                let download = vec!["-C".into(), dir, "mod".into(), "download".into()];
                self.go_calls(&run, &[download])
                    .await
                    .map_err(|(_, error)| error)?;
                warnings.push(format!(
                    "{}: go mod tidy failed, so go.sum may keep checksums of \
                     versions the update replaced: {error}",
                    context::join(context.directory, "go.mod"),
                ));
                Ok(())
            }
            Err((_, error)) => Err(error),
        }
    }

    /// Run `calls` in order. A failure carries the index of the call that
    /// failed in the last attempt.
    async fn go_calls(&self, run: &Go<'_>, calls: &[Vec<String>]) -> Result<(), (usize, Failure)> {
        // What a Go run may fetch is bounded by GOPROXY, not
        // by file verdicts. In the `public` partition it is
        // `https://proxy.golang.org` alone — never `direct`,
        // which could fetch anonymously from a host only this
        // server's network reaches, such as a cluster-internal
        // Git host, and leave what it got in a cache every
        // installation shares; GOSUMDB keeps its default. A
        // run that fails there — an internal module the proxy
        // cannot serve — is rerun in the installation
        // partition with Go's environment as it was (GOPROXY
        // unset), so repositories with internal modules keep
        // working. A credentialed run goes straight to its
        // credential partition with that environment.
        let mut attempts = vec![(false, Vec::new())];
        if run.credentials.scopes().is_empty() {
            attempts.insert(
                0,
                (
                    true,
                    vec![("GOPROXY".into(), "https://proxy.golang.org".into())],
                ),
            );
        }
        for (public, extra) in attempts {
            let mut failed = None;
            for (step, args) in calls.iter().enumerate() {
                let mut env = run.env.to_vec();
                env.extend(extra.iter().cloned());
                let result = self
                    .tool(
                        run.context.driver,
                        Invocation {
                            descriptor: &DESCRIPTOR,
                            tools: vec![("go".into(), run.go.into())],
                            bin: caches::Bin::Go,
                            cwd: None,
                            env,
                            held: run.credentials.clone(),
                            refused: None,
                            public,
                            args: args.clone(),
                        },
                    )
                    .await;
                if let Err(error) = result {
                    failed = Some((step, error));
                    break;
                }
            }
            match failed {
                None => break,
                // The last attempt's error stands; only the
                // `public` attempt retries.
                Some(error) if !public => return Err(error),
                Some(_) => {}
            }
        }
        Ok(())
    }
}

/// What every Go call of one directory shares.
struct Go<'a> {
    context: &'a context::Context<'a>,
    go: &'a str,
    env: &'a [(String, String)],
    credentials: &'a credentials::Held,
}
