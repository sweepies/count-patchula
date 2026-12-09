//! Command-line entry point for patchula.
#![forbid(unsafe_code)]

mod apply;
mod cli;
mod copier;
mod output;
mod palette;
mod plan;
mod progress;
mod remote;
mod server;
mod tree;
mod tui;
mod updates;
mod user;

use cli::{App, CacheCommand, Command, ConfigCommand, RemoteCommand, ToolsCommand};
use patchula_process::Executor as _;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

/// Environment variables the CLI reads. Their meanings are in
/// docs/src/content/docs/reference/environment.md.
const TOKEN_VARS: [&str; 3] = ["PATCHULA_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"];
/// The GitHub CLI host whose token is the last fallback; the Count only talks
/// to github.com, whatever host `gh` defaults to.
const GH_HOST: &str = "github.com";
const GH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const TOKEN_HELP: &str = "no GitHub token found; set PATCHULA_TOKEN, GITHUB_TOKEN, or GH_TOKEN, or sign in with `gh auth login`";
const LOG_VAR: &str = "PATCHULA_LOG";
/// A lookup or apply finished, but some dependencies' lookups failed.
const LOOKUP_FAILED: u8 = 4;
/// The command failed.
pub(crate) const FAILED: u8 = 1;
/// The command line or its environment is not usable.
pub(crate) const USAGE: u8 = 2;
/// A run finished, but a repository changed under it; a rerun retries it.
const STALE: u8 = 5;
const RECHECK_VAR: &str = "PATCHULA_RECHECK";
const RECHECK_HELP: &str = "PATCHULA_RECHECK must be now or next-run";
const HOME_VAR: &str = "HOME";

/// The exit for an engine error: a configuration error is a usage error.
fn engine_failure(error: patchula_engine::Error) -> (u8, miette::Report) {
    if matches!(error, patchula_engine::Error::Configuration(_)) {
        usage(error)
    } else {
        fail(error)
    }
}
/// A failure exit with `message`.
pub(crate) fn fail(message: impl std::fmt::Display) -> (u8, miette::Report) {
    (FAILED, miette::miette!("{message}"))
}
/// A usage exit with `message`.
pub(crate) fn usage(message: impl std::fmt::Display) -> (u8, miette::Report) {
    (USAGE, miette::miette!("{message}"))
}

// Only the token and transport are replaced in offline CLI tests. Dispatch,
// configuration, disk-cache opening and engine construction stay on this path.
#[derive(Default)]
struct Services {
    #[cfg(test)]
    token: Option<String>,
    #[cfg(test)]
    transport: Option<std::sync::Arc<dyn patchula_http::Transport>>,
    #[cfg(test)]
    config_dir: Option<std::path::PathBuf>,
    /// Stands in for PATCHULA_SERVER.
    #[cfg(test)]
    server: Option<String>,
    /// The key pressed at a one-key question; tests are interactive when it is set.
    #[cfg(test)]
    key: Option<char>,
    /// Stands in for the current directory.
    #[cfg(test)]
    dir: Option<std::path::PathBuf>,
    /// Stands in for the checkout's GitHub remote (`owner/repo`).
    #[cfg(test)]
    repository: Option<String>,
}
impl Services {
    fn current_dir(&self) -> io::Result<std::path::PathBuf> {
        #[cfg(test)]
        if let Some(dir) = &self.dir {
            return Ok(dir.clone());
        }
        std::env::current_dir()
    }
    async fn token(&self) -> Option<String> {
        #[cfg(test)]
        {
            self.token.clone()
        }
        #[cfg(not(test))]
        {
            resolve_token(
                |name| std::env::var(name).ok(),
                &patchula_process::SystemExecutor,
            )
            .await
        }
    }
    fn transport(
        &self,
    ) -> Result<std::sync::Arc<dyn patchula_http::Transport>, patchula_http::Error> {
        #[cfg(test)]
        if let Some(transport) = &self.transport {
            return Ok(transport.clone());
        }
        Ok(std::sync::Arc::new(patchula_http::Network::new()?))
    }
    /// Whether a person is at the terminal to answer a question.
    fn interactive(&self) -> bool {
        #[cfg(test)]
        {
            self.key.is_some()
        }
        #[cfg(not(test))]
        {
            io::stdin().is_terminal() && io::stderr().is_terminal()
        }
    }
    /// A one-key question on stderr, asked until a key `pick` accepts. Enter
    /// is `'\n'`; Esc and Ctrl-C are `'q'`.
    fn pick<T>(&self, question: &str, pick: impl Fn(char) -> Option<T>) -> io::Result<T> {
        eprint!("{question}");
        #[cfg(test)]
        if let Some(key) = self.key {
            eprintln!();
            return pick(key).ok_or_else(|| io::Error::other(format!("unexpected key {key:?}")));
        }
        use ratatui::crossterm::{
            event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
            terminal,
        };
        io::stderr().flush()?;
        terminal::enable_raw_mode()?;
        let answer = loop {
            let key = match event::read() {
                Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => key,
                Ok(_) => continue,
                Err(error) => break Err(error),
            };
            let key = match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => 'q',
                KeyCode::Esc => 'q',
                KeyCode::Enter => '\n',
                KeyCode::Char(key) => key,
                _ => continue,
            };
            if let Some(answer) = pick(key) {
                if key.is_ascii_graphic() {
                    eprint!("{key}");
                }
                break Ok(answer);
            }
        };
        terminal::disable_raw_mode()?;
        eprintln!();
        answer
    }
    /// For `patchula remote`, which may reach a `patchula serve` on loopback without TLS.
    fn remote_transport(
        &self,
    ) -> Result<std::sync::Arc<dyn patchula_http::Transport>, patchula_http::Error> {
        #[cfg(test)]
        if let Some(transport) = &self.transport {
            return Ok(transport.clone());
        }
        Ok(std::sync::Arc::new(
            patchula_http::Network::with_loopback_http()?,
        ))
    }
}

/// The first non-empty token variable, else the token of a GitHub CLI signed in
/// to github.com. A missing, signed-out, failing or hung `gh` gives nothing,
/// and its output never reaches an error or a log.
async fn resolve_token(
    var: impl Fn(&str) -> Option<String>,
    executor: &dyn patchula_process::Executor,
) -> Option<String> {
    if let Some(token) = TOKEN_VARS
        .iter()
        .filter_map(|name| var(name))
        .find(|token| !token.is_empty())
    {
        return Some(token);
    }
    let output = executor
        .run(patchula_process::CommandSpec {
            program: "gh".into(),
            args: ["auth", "token", "--hostname", GH_HOST]
                .map(String::from)
                .into(),
            cwd: std::env::temp_dir(),
            env: std::env::vars_os().collect(),
            secrets: Vec::new(),
            timeout: GH_TIMEOUT,
            output_limit: 4096,
            complete_output: true,
        })
        .await
        .ok()?;
    let token = String::from_utf8(output).ok()?.trim().to_owned();
    (!token.is_empty()).then_some(token)
}

async fn run(app: &App, services: &Services) -> Result<u8, (u8, miette::Report)> {
    match &app.command {
        Command::Apply(options) => {
            let style = if options.dry_run {
                output::Style::stderr(app.color)
            } else {
                output::Style::stdout(app.color)
            };
            apply::command(
                app,
                options,
                services,
                &mut io::stdout(),
                &mut io::stderr(),
                &style,
            )
            .await
        }
        Command::Cache(cache) => cache_command(cache),
        Command::Completion(completion) => completion_command(completion),
        Command::Config(config) => config_command(app, config),
        Command::Lookup(options) => batch(app, Batch::Lookup(options), services).await,
        Command::Remote(remote) => remote_command(app, remote, services).await,
        Command::Run(options) => batch(app, Batch::Run(options), services).await,
        Command::Tui(tui) => tui_command(app, tui, services).await,
        Command::Tools(tools) => tools_command(app, tools).await,
        Command::Serve(serve) => server::run(serve).await,
    }
}

/// `patchula remote ...`: run against a Count Patchula server.
async fn remote_command(
    app: &App,
    remote: &cli::Remote,
    services: &Services,
) -> Result<u8, (u8, miette::Report)> {
    match &remote.command {
        RemoteCommand::Login(options) => {
            let mut discovered_repo = None;
            let target = match options.server.as_deref() {
                Some(server) => remote::Server::named(remote::parse(server)?),
                None => match remote::configured(services)? {
                    Some(server) => remote::Server::named(server),
                    None => {
                        let found = match current_repository(services, REMOTE_CHECKOUT_HELP).await {
                            Ok(repo) => match remote::find(services, &repo).await? {
                                Some((server, newly_discovered)) => {
                                    if newly_discovered {
                                        discovered_repo = Some(repo);
                                    }
                                    Some(server)
                                }
                                None => None,
                            },
                            Err(_) => None,
                        };
                        found.ok_or_else(|| {
                            usage(format!(
                                "name the server with --server or {}",
                                remote::SERVER_VAR
                            ))
                        })?
                    }
                },
            };
            remote::sign_in(services, &target).await?;
            if let Some(repo) = discovered_repo {
                remote::remember(services, &repo, &target, !app.json)?;
            }
            let result = if app.json {
                serde_json::json!({"schemaVersion":1,"server":target.url,"changed":true})
                    .to_string()
            } else {
                format!("Signed in to {}", target.url)
            };
            writeln!(io::stdout().lock(), "{result}")
                .map(|_| 0)
                .map_err(fail)
        }
        RemoteCommand::Logout(options) => {
            let server = match options.server.as_deref() {
                Some(server) => remote::parse(server)?,
                None => match remote::configured(services)? {
                    Some(server) => server,
                    None => {
                        let remembered =
                            match current_repository(services, REMOTE_CHECKOUT_HELP).await {
                                Ok(repo) => remote::remembered(services, &repo)?,
                                Err(_) => None,
                            };
                        remembered.map(|s| s.url).ok_or_else(|| {
                            usage(format!(
                                "name the server with --server or {}",
                                remote::SERVER_VAR
                            ))
                        })?
                    }
                },
            };
            let removed = remote::forget(services, &server)?;
            let message = if removed {
                format!("Signed out of {server}")
            } else {
                format!("Not signed in to {server}")
            };
            let result = if app.json {
                serde_json::json!({"schemaVersion":1,"server":server,"changed":removed}).to_string()
            } else {
                message
            };
            writeln!(io::stdout().lock(), "{result}")
                .map(|_| 0)
                .map_err(fail)
        }
        RemoteCommand::Lookup(options) => {
            let (server, repositories, discovered) =
                remote_target(options.server.as_deref(), &options.repositories, services).await?;
            let report = remote::report(
                services,
                &server,
                repositories.clone(),
                remote::Mode::Lookup,
                (!app.json).then_some(app.color),
            )
            .await?;
            if discovered && let [repo] = repositories.as_slice() {
                remote::remember(services, repo, &server, !app.json)?;
            }
            write_report(app, &report, false)
        }
        RemoteCommand::Run(options) => {
            let (server, repositories, discovered) =
                remote_target(options.server.as_deref(), &options.repositories, services).await?;
            let mode = if options.dry_run {
                remote::Mode::DryRun
            } else {
                remote::Mode::Run
            };
            let report = remote::report(
                services,
                &server,
                repositories.clone(),
                mode,
                (!app.json).then_some(app.color),
            )
            .await?;
            if discovered && let [repo] = repositories.as_slice() {
                remote::remember(services, repo, &server, !app.json)?;
            }
            write_report(app, &report, true)
        }
        RemoteCommand::Tui(options) => {
            if !options.once && !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
                return Err(usage(
                    "patchula remote tui needs a terminal; use --once for a plain snapshot",
                ));
            }
            let (server, repositories, discovered) =
                remote_target(options.server.as_deref(), &options.repositories, services).await?;
            let report = remote::report(
                services,
                &server,
                repositories.clone(),
                remote::Mode::Lookup,
                (!app.json).then_some(app.color),
            )
            .await?;
            if discovered && let [repo] = repositories.as_slice() {
                remote::remember(services, repo, &server, false)?;
            }
            run_tui(options.once, &report, tui::Origin::Server)
        }
    }
}

/// Resolves the repositories and server for `patchula remote lookup|run|tui`,
/// returning whether the server was newly discovered (not yet remembered).
async fn remote_target(
    explicit: Option<&str>,
    repositories: &[String],
    services: &Services,
) -> Result<(remote::Server, Vec<String>, bool), (u8, miette::Report)> {
    let repositories = if repositories.is_empty() {
        vec![
            current_repository(services, REMOTE_CHECKOUT_HELP)
                .await
                .map_err(|e| (USAGE, e))?,
        ]
    } else {
        for repository in repositories {
            if !remote::valid_repository(repository) {
                return Err(usage(format!(
                    "repository must be owner/repo: {repository}"
                )));
            }
        }
        repositories.to_vec()
    };
    let (server, discovered) = match explicit {
        Some(server) => (remote::Server::named(remote::parse(server)?), false),
        None => match remote::configured(services)? {
            Some(server) => (remote::Server::named(server), false),
            None => match repositories.as_slice() {
                [repository] => remote::find(services, repository).await?.ok_or_else(|| {
                    usage(format!(
                        "no Patchula server found for {repository}; pass --server URL or set {}",
                        remote::SERVER_VAR
                    ))
                })?,
                _ => {
                    return Err(usage(format!(
                        "pass --server URL or set {} when naming several repositories",
                        remote::SERVER_VAR
                    )));
                }
            },
        },
    };
    Ok((server, repositories, discovered))
}

/// `patchula cache schema`: print the cache schema this binary supports.
fn cache_command(cache: &cli::Cache) -> Result<u8, (u8, miette::Report)> {
    match cache.command {
        CacheCommand::Schema => writeln!(io::stdout().lock(), "{}", patchula_cache::SCHEMA)
            .map(|_| 0)
            .map_err(fail),
    }
}

/// `patchula completion <shell>`: print or install shell completions.
fn completion_command(
    completion: &usage_rs::completion::Completion,
) -> Result<u8, (u8, miette::Report)> {
    completion
        .run_split(
            "patchula",
            &mut io::stdout().lock(),
            &mut io::stderr().lock(),
        )
        .map(|()| 0)
        .map_err(|error| match error {
            usage_rs::completion::Error::Install(usage_rs::install::Error::Foreign { path }) => (
                FAILED,
                miette::miette!(
                    help = "pass --force to replace it",
                    "{} was not generated by patchula, so it was left alone",
                    path.display()
                ),
            ),
            other => fail(other),
        })
}

/// `patchula config ...`: print or validate configuration and operator settings.
fn config_command(app: &App, config: &cli::Config) -> Result<u8, (u8, miette::Report)> {
    match &config.command {
        ConfigCommand::SettingsSchema => {
            write!(io::stdout().lock(), "{}", patchula_config::settings::SCHEMA)
                .map(|_| 0)
                .map_err(fail)
        }
        ConfigCommand::CheckSettings(check) => {
            patchula_config::settings::Settings::load(&check.path)
                .and_then(|settings| {
                    patchula_engine::settings::checked(settings, Some(&check.path))
                })
                .map_err(|e| (USAGE, e))?;
            writeln!(
                io::stdout().lock(),
                "{}",
                if app.json {
                    serde_json::json!({"schemaVersion":1,"valid":true,"path":check.path})
                        .to_string()
                } else {
                    format!("Valid settings: {}", check.path.display())
                }
            )
            .map(|_| 0)
            .map_err(fail)
        }
        ConfigCommand::Schema => write!(io::stdout().lock(), "{}", patchula_config::SCHEMA)
            .map(|_| 0)
            .map_err(fail),
        ConfigCommand::Check(check) => {
            let config = patchula_config::load(&check.path).map_err(|error| (USAGE, error))?;
            if app.verbose > 0 && !app.json {
                eprintln!(
                    "patchula: {} managers, {} rules, {} extractors",
                    config.managers.len(),
                    config.rules.len(),
                    config.extractors.len()
                );
            }
            let result = if app.json {
                serde_json::json!({"schemaVersion": 1, "valid": true, "path": check.path})
                    .to_string()
            } else {
                format!("Valid configuration: {}", check.path.display())
            };
            writeln!(io::stdout().lock(), "{result}")
                .map(|_| 0)
                .map_err(fail)
        }
    }
}

/// `patchula tui`: browse a lookup, and in a working tree, apply chosen updates.
async fn tui_command(
    app: &App,
    tui: &cli::Tui,
    services: &Services,
) -> Result<u8, (u8, miette::Report)> {
    if !tui.once && !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Err(usage(
            "patchula tui needs a terminal; use --once for a plain snapshot",
        ));
    }
    let Some((report, read)) = report(app, Batch::Lookup(&tui.lookup), services, !tui.once).await?
    else {
        return Ok(USAGE);
    };
    let origin = match read {
        Read::Checkout(checkout) => tui::Origin::Local(Box::new(
            plan::local(&checkout.0, checkout.1).map_err(usage)?,
        )),
        Read::GitHub => tui::Origin::GitHub,
    };
    run_tui(tui.once, &report, origin)
}

fn run_tui(
    once: bool,
    report: &patchula_report::Report,
    origin: tui::Origin,
) -> Result<u8, (u8, miette::Report)> {
    let model = tui::Model::new(report, origin);
    if once {
        // A snapshot in CI fails the way `lookup` would.
        write!(io::stdout().lock(), "{}", tui::snapshot(&model))
            .map(|_| exit_code(report, false))
            .map_err(fail)
    } else {
        tui::interact(model)
            .map(|_| 0)
            .map_err(|e| fail(format!("terminal error: {e}")))
    }
}

/// `patchula tools install|prune`: manage the lockfile tool store.
async fn tools_command(app: &App, tools: &cli::Tools) -> Result<u8, (u8, miette::Report)> {
    let (store, days) = match &tools.command {
        ToolsCommand::Install(store) => (store, None),
        ToolsCommand::Prune(prune) => (&prune.store, Some(prune.days)),
    };
    if days.is_some_and(|d| d < 1) {
        return Err(usage("--days must be at least 1"));
    }
    let dir = cache_dir(store.cache.as_deref()).map_err(|e| (FAILED, e))?;
    let mut runner = patchula_tools::Runner::new(dir.join("worktrees"), "");
    if let Some(mise_data) = user::mise_data() {
        runner = runner.with_seed(mise_data);
    }
    let (action, verb, specs) = match days {
        None => ("installed", "Installed", runner.prewarm().await),
        Some(days) => ("pruned", "Pruned", runner.prune(days).await),
    };
    let specs = specs.map_err(fail)?;
    let result = if app.json {
        serde_json::json!({"schemaVersion":1,"store":runner.tools(),action:specs}).to_string()
    } else {
        format!(
            "{verb} {} in {}",
            output::count(specs.len(), "tool version", "tool versions"),
            runner.tools().display()
        )
    };
    writeln!(io::stdout().lock(), "{result}")
        .map(|_| 0)
        .map_err(fail)
}

fn main() -> ExitCode {
    // Handle help, version, parse failures and Tab completion callbacks before
    // building the async runtime, so every Tab press avoids thread-pool startup.
    let argv: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let app = match App::embedded_outcome_paletted(&argv, cli::PALETTE) {
        usage_rs::embedded::Outcome::Parsed(app) => app,
        usage_rs::embedded::Outcome::Exit(exit) => {
            if exit.stderr && exit.code == i32::from(USAGE) {
                return handle_parse_exit(&argv, &exit);
            }
            let text = palette::help(&exit.text, palette::depth());
            let _ = if exit.stderr {
                io::stderr().lock().write_all(text.as_bytes())
            } else {
                io::stdout().lock().write_all(text.as_bytes())
            };
            return ExitCode::from(u8::try_from(exit.code).unwrap_or(1));
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let style = output::Style::stderr(app.color);
            eprintln!(
                "{} cannot start runtime: {error}",
                style.paint(output::Paint::Error, &style.bold("error:"))
            );
            return ExitCode::from(FAILED);
        }
    };
    runtime.block_on(run_app(app))
}

/// Renders a CLI parse error with the failing command's short help inline so no
/// follow-up `--help` invocation is needed, or JSON when `--json` was passed.
fn handle_parse_exit(argv: &[std::ffi::OsString], exit: &usage_rs::embedded::Exit) -> ExitCode {
    let refs: Vec<&std::ffi::OsStr> = argv.iter().map(std::ffi::OsString::as_os_str).collect();
    let parsed = App::parse_from(&refs);
    if has_json_flag(&refs) {
        let message = match &parsed {
            Err(usage_rs::Error::MissingArgsHelp { .. } | usage_rs::Error::MissingSubcommand) => {
                "a subcommand is required".to_owned()
            }
            Err(error) => {
                let raw = usage_rs::diagnostic::render(
                    App::spec(),
                    &refs,
                    error,
                    usage_rs::diagnostic::Style::PLAIN,
                );
                let trimmed = strip_usage_footer(&raw);
                trimmed
                    .strip_prefix("error: ")
                    .unwrap_or(trimmed)
                    .to_owned()
            }
            Ok(_) => strip_usage_footer(&exit.text).to_owned(),
        };
        let _ = writeln!(
            io::stdout().lock(),
            "{}",
            serde_json::json!({"schemaVersion": 1, "error": message, "exitCode": USAGE})
        );
        return ExitCode::from(USAGE);
    }
    let color = color_flag(&refs).unwrap_or(cli::Color::Auto);
    let help_style = match color {
        cli::Color::Always => usage_rs::help::Style::COLOURED,
        cli::Color::Never => usage_rs::help::Style::PLAIN,
        cli::Color::Auto => usage_rs::help::Style::auto_stderr(),
    }
    .palette(cli::PALETTE);
    let diag_style = match color {
        cli::Color::Always => usage_rs::diagnostic::Style::COLOURED,
        cli::Color::Never => usage_rs::diagnostic::Style::PLAIN,
        cli::Color::Auto => usage_rs::diagnostic::Style::auto(),
    };
    let route = command_route(&refs);
    let short_help = usage_rs::help::render_at_styled(App::spec(), &route, false, help_style)
        .map(|page| palette::help(&page, palette::depth()))
        .unwrap_or_default();
    let text = match &parsed {
        Err(usage_rs::Error::MissingArgsHelp { .. } | usage_rs::Error::MissingSubcommand) => {
            short_help
        }
        Err(error) => {
            let raw = usage_rs::diagnostic::render(App::spec(), &refs, error, diag_style);
            let header = strip_usage_footer(&raw);
            if short_help.is_empty() {
                format!("{header}\n")
            } else {
                format!("{header}\n\n{short_help}")
            }
        }
        Ok(_) => palette::help(&exit.text, palette::depth()),
    };
    let _ = io::stderr().lock().write_all(text.as_bytes());
    ExitCode::from(USAGE)
}

fn has_json_flag(argv: &[&std::ffi::OsStr]) -> bool {
    for word in argv {
        if *word == "--" {
            break;
        }
        if *word == "--json" {
            return true;
        }
    }
    false
}

fn color_flag(argv: &[&std::ffi::OsStr]) -> Option<cli::Color> {
    let mut iter = argv.iter();
    while let Some(word) = iter.next() {
        let Some(text) = word.to_str() else {
            continue;
        };
        if text == "--" {
            break;
        }
        let value = if text == "--color" {
            iter.next().and_then(|v| v.to_str())
        } else {
            text.strip_prefix("--color=")
        };
        if let Some(value) = value {
            return match value {
                "auto" => Some(cli::Color::Auto),
                "always" => Some(cli::Color::Always),
                "never" => Some(cli::Color::Never),
                _ => None,
            };
        }
    }
    None
}

/// Resolves the subcommand route reached by `argv` so parse failures can print
/// that command's short help inline.
fn command_route<'a>(argv: &[&std::ffi::OsStr]) -> Vec<&'a usage_rs::Command<'a>> {
    let mut route = vec![App::command()];
    let mut skip_value = false;
    for word in argv {
        let Some(text) = word.to_str() else {
            continue;
        };
        if text == "--" {
            break;
        }
        if skip_value {
            skip_value = false;
            continue;
        }
        if text.starts_with('-') {
            if !text.contains('=') && flag_takes_value(&route, text) {
                skip_value = true;
            }
            continue;
        }
        let current = *route.last().expect("route has root");
        if let Some(sub) = current
            .subcommands
            .iter()
            .find(|sub| sub.name == text || sub.aliases.contains(&text))
        {
            route.push(sub);
        }
    }
    route
}

fn flag_takes_value(route: &[&usage_rs::Command<'_>], token: &str) -> bool {
    let flags = route.iter().flat_map(|cmd| cmd.flags.iter());
    if let Some(long) = token.strip_prefix("--") {
        flags
            .into_iter()
            .find(|flag| flag.longs.contains(&long))
            .is_some_and(|flag| flag.takes_value)
    } else if let Some(short) = token.strip_prefix('-')
        && short.len() == 1
    {
        let byte = short.as_bytes()[0];
        flags
            .into_iter()
            .find(|flag| flag.shorts.contains(&byte))
            .is_some_and(|flag| flag.takes_value)
    } else {
        false
    }
}

/// Removes usage-rs's trailing `Usage:` and `For more information, try '--help'.`
/// lines while keeping the `error:` line and any `tip:` or value list above them.
fn strip_usage_footer(rendered: &str) -> &str {
    let without_help = rendered
        .split("\nFor more information, try ")
        .next()
        .unwrap_or(rendered);
    let without_usage = without_help
        .rsplit_once("\nUsage:")
        .or_else(|| without_help.rsplit_once("\n\x1b[1m\x1b[4mUsage:"))
        .map_or(without_help, |(head, _)| head);
    without_usage.trim_end_matches('\n')
}

/// Formats a runtime or usage error: miette's source-snippet box when a Pkl
/// file span is attached, otherwise plain `error:` / `hint:` matching parse errors.
fn format_error(error: &miette::Report, style: &output::Style) -> String {
    if error.source_code().is_some() {
        return format!("{error:?}");
    }
    let label = style.paint(output::Paint::Error, &style.bold("error:"));
    let mut out = format!("{label} {error:#}");
    if let Some(help) = error.help() {
        let hint = style.paint(output::Paint::AccentDim, &style.bold("hint:"));
        out.push('\n');
        out.push_str(&format!("{hint} {help}"));
    }
    out
}

async fn run_app(app: App) -> ExitCode {
    let serving = matches!(app.command, Command::Serve(_));
    // Only our explicitly sanitized events reach stderr. Dependency HTTP debug
    // logs can contain headers even when the user requests maximum verbosity.
    use tracing_subscriber::{filter::Targets, prelude::*};
    let level = std::env::var(LOG_VAR)
        .ok()
        .and_then(|value| value.parse::<tracing::level_filters::LevelFilter>().ok())
        .unwrap_or(if app.verbose >= 2 {
            tracing::level_filters::LevelFilter::DEBUG
        } else if serving {
            tracing::level_filters::LevelFilter::INFO
        } else {
            tracing::level_filters::LevelFilter::WARN
        });
    let layer = if serving {
        tracing_subscriber::fmt::layer()
            .json()
            .with_writer(io::stderr)
            .with_ansi(false)
            .boxed()
    } else {
        tracing_subscriber::fmt::layer()
            .with_writer(io::stderr)
            .with_ansi(false)
            .boxed()
    };
    let _ = tracing_subscriber::registry()
        .with(layer.with_filter(Targets::new().with_target("patchula", level)))
        .try_init();
    let color = output::colored(app.color, io::stderr().is_terminal());
    console::set_colors_enabled_stderr(color);
    let _ = miette::set_hook(Box::new(move |_| {
        Box::new(
            miette::MietteHandlerOpts::new()
                .color(color)
                .terminal_links(false)
                .build(),
        )
    }));
    match run(&app, &Services::default()).await {
        Ok(code) => ExitCode::from(code),
        Err((code, error)) => {
            if serving {
                let diagnostic = if error.source_code().is_some() {
                    format!("{error:?}")
                } else {
                    format!("{error:#}")
                };
                tracing::error!(target: "patchula_server", error = %diagnostic, exit_code = code, "server stopped");
            } else if app.json {
                println!(
                    "{}",
                    serde_json::json!({"schemaVersion": 1, "error": format!("{error:#}"), "exitCode": code})
                );
            } else {
                eprintln!(
                    "{}",
                    format_error(&error, &output::Style::stderr(app.color))
                );
            }
            ExitCode::from(code)
        }
    }
}

#[derive(Clone, Copy)]
enum Batch<'a> {
    Lookup(&'a cli::Lookup),
    Run(&'a cli::Run),
}
impl<'a> Batch<'a> {
    fn scan(self) -> &'a cli::Scan {
        match self {
            Self::Lookup(options) => &options.scan,
            Self::Run(options) => &options.scan,
        }
    }
    fn config_dir(self) -> Option<&'a std::path::PathBuf> {
        match self {
            Self::Lookup(options) => options.config_dir.as_ref(),
            Self::Run(options) => options.config_dir.as_ref(),
        }
    }
    fn run(self) -> Option<&'a cli::Run> {
        match self {
            Self::Lookup(_) => None,
            Self::Run(options) => Some(options),
        }
    }
}

async fn batch(
    app: &App,
    batch: Batch<'_>,
    services: &Services,
) -> Result<u8, (u8, miette::Report)> {
    let Some((report, _)) = report(app, batch, services, false).await? else {
        return Ok(USAGE);
    };
    write_report(app, &report, batch.run().is_some())
}

fn write_report(
    app: &App,
    report: &patchula_report::Report,
    is_run: bool,
) -> Result<u8, (u8, miette::Report)> {
    if app.json {
        // Streamed: a large report is never held whole as text.
        let mut out = io::BufWriter::new(io::stdout().lock());
        serde_json::to_writer(&mut out, report).map_err(|e| {
            if e.is_io() {
                fail(io::Error::from(e))
            } else {
                fail(format!("cannot write report: {e}"))
            }
        })?;
        out.write_all(b"\n")
            .and_then(|()| out.flush())
            .map_err(fail)?;
    } else {
        write!(
            io::stdout().lock(),
            "{}",
            output::report(report, &output::Style::stdout(app.color))
        )
        .map_err(fail)?;
    }
    if app.verbose > 0
        && let Some(stats) = &report.stats
    {
        eprintln!(
            "patchula: {} requests, {} 304s, {} cache hits, {} extraction hits, {} unique lookups",
            stats.requests,
            stats.not_modified,
            stats.cache_hits,
            stats.extraction_hits,
            stats.lookups
        );
        eprintln!(
            "patchula: timings {}",
            stats
                .phase_micros
                .iter()
                .map(|(phase, micros)| format!("{phase}={:.2}ms", *micros as f64 / 1000.0))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(exit_code(report, is_run))
}

/// The exit code a finished lookup or run reports: 1 when a repository
/// failed, `STALE` when one changed during a run, `LOOKUP_FAILED` when a
/// lookup (not a run) could not read a dependency, else 0.
fn exit_code(report: &patchula_report::Report, is_run: bool) -> u8 {
    use patchula_report::Status;
    let any = |status: Status| report.repositories.iter().any(|repo| repo.status == status);
    let failures = report
        .repositories
        .iter()
        .any(|repo| !repo.lookup_failures.is_empty());
    if any(Status::Error) {
        FAILED
    } else if any(Status::Stale) {
        STALE
    } else if failures && !is_run {
        LOOKUP_FAILED
    } else {
        0
    }
}

/// Operator settings: `--settings`, then `PATCHULA_SETTINGS`, then
/// `patchula/settings.pkl` in the user config directory when it exists, else
/// the schema's defaults. The full check runs here, before tokens, secrets
/// or the cache are touched, and a failure points into the file.
fn settings(scan: &cli::Scan) -> Result<patchula_config::settings::Settings, (u8, miette::Report)> {
    patchula_config::settings::Settings::for_cli(scan.settings.as_deref(), user::settings_file())
        .and_then(|(path, settings)| patchula_engine::settings::checked(settings, path.as_deref()))
        .map_err(|e| (USAGE, e))
}

/// `PATCHULA_RECHECK`'s value: `now` or `next-run`.
fn parse_recheck(value: &str) -> Result<patchula_words::Recheck, (u8, miette::Report)> {
    value.parse().map_err(|_| usage(RECHECK_HELP))
}

/// The checkbox wording: `--recheck`, then for runs `PATCHULA_RECHECK` and the
/// settings file; `next-run` otherwise.
fn recheck(
    run: Option<&cli::Run>,
    settings: &patchula_config::settings::Settings,
) -> Result<patchula_words::Recheck, (u8, miette::Report)> {
    let Some(run) = run else {
        return Ok(patchula_words::Recheck::NextRun);
    };
    Ok(match run.recheck {
        Some(recheck) => recheck,
        None => match std::env::var(RECHECK_VAR) {
            Ok(value) => parse_recheck(&value)?,
            Err(std::env::VarError::NotPresent) => {
                settings.recheck.unwrap_or(patchula_words::Recheck::NextRun)
            }
            Err(_) => {
                return Err(usage(RECHECK_HELP));
            }
        },
    })
}

/// The local cache directory: `--cache`, or `patchula/` in the user cache directory.
fn cache_dir(flag: Option<&std::path::Path>) -> Result<std::path::PathBuf, miette::Report> {
    let dir = match flag {
        Some(dir) => std::path::absolute(dir)
            .map_err(|e| miette::miette!("cannot resolve --cache {}: {e}", dir.display()))?,
        None => user::cache_dir()
            .ok_or_else(|| {
                miette::miette!(
                    "cannot find a cache directory; set HOME or XDG_CACHE_HOME, or pass --cache DIR"
                )
            })?
            .join("patchula"),
    };
    if dir.is_file() {
        return Err(miette::miette!(
            "--cache takes a directory, but {} is a file",
            dir.display()
        ));
    }
    Ok(dir)
}

/// The repositories a batch names: the ones given, or every one the token can
/// reach with `--all-repos` (an empty list, which the engine discovers).
fn repositories(repositories: &[String], all_repos: bool) -> Result<Vec<String>, miette::Report> {
    if all_repos {
        if !repositories.is_empty() {
            return Err(miette::miette!(
                "--all-repos cannot be combined with named repositories"
            ));
        }
        return Ok(Vec::new());
    }
    Ok(repositories.to_vec())
}

/// Where a local lookup, run or tui batch reads from.
enum Source {
    /// A working tree on disk, uncommitted changes included, with the config to
    /// apply when it is not the tree's own `patchula.pkl`.
    Local(std::path::PathBuf, Option<Box<patchula_config::Config>>),
    /// Repositories read through the GitHub API.
    GitHub(Vec<String>),
    /// The user chose to quit an interactive prompt.
    Quit,
}

/// `lookup` and `tui` read the working tree in the current directory unless
/// repositories or `--all-repos` are named. `run` always reads GitHub (inferring
/// this checkout's repository when omitted), unless `--dry-run --dir` points it
/// at a local directory.
async fn source(
    app: &App,
    batch: Batch<'_>,
    services: &Services,
) -> Result<Source, (u8, miette::Report)> {
    match batch {
        Batch::Lookup(options) => {
            let named = !options.repositories.is_empty() || options.all_repos;
            if options.default_config {
                if options.scan.config.is_some() || options.config_dir.is_some() {
                    return Err(usage(
                        "--default-config cannot be combined with --config or --config-dir",
                    ));
                }
                if named {
                    return Err(usage(
                        "--default-config only applies to the local working tree; GitHub repositories need their own patchula.pkl",
                    ));
                }
            }
            if named {
                return repositories(&options.repositories, options.all_repos)
                    .map(Source::GitHub)
                    .map_err(|e| (USAGE, e));
            }
            if options.config_dir.is_some() {
                return Err(usage(
                    "--config-dir picks config per repository; name repositories, or use --config for the working tree",
                ));
            }
            let dir = services
                .current_dir()
                .map_err(|e| usage(format!("cannot read the current directory: {e}")))?;
            let config = match &options.scan.config {
                Some(path) => Some(Box::new(
                    patchula_config::load(path).map_err(|e| (USAGE, e))?,
                )),
                None => match missing_config(
                    &dir,
                    options.default_config,
                    app.json,
                    services,
                    &output::Style::stderr(app.color),
                )? {
                    ConfigChoice::Use(config) => config,
                    ConfigChoice::Quit => return Ok(Source::Quit),
                },
            };
            Ok(Source::Local(dir, config))
        }
        Batch::Run(options) => {
            let named = !options.repositories.is_empty() || options.all_repos;
            if let Some(dir) = &options.dir {
                if !options.dry_run {
                    return Err(usage(
                        "--dir requires --dry-run; a real run opens pull requests on GitHub",
                    ));
                }
                if named {
                    return Err(usage(
                        "--dir cannot be combined with named repositories or --all-repos",
                    ));
                }
                if options.config_dir.is_some() {
                    return Err(usage(
                        "--config-dir picks config per repository; use --config with --dir",
                    ));
                }
                if !dir.is_dir() {
                    return Err(usage(format!("--dir {} is not a directory", dir.display())));
                }
                let config = match &options.scan.config {
                    Some(path) => Some(patchula_config::load(path).map_err(|e| (USAGE, e))?),
                    None => {
                        let found = patchula_config::discover(dir)
                            .map_err(|e| usage(format!("cannot read {}: {e}", dir.display())))?;
                        if found.is_none() {
                            let path = dir.join(patchula_config::CONFIG_PATH);
                            return Err((
                                USAGE,
                                miette::miette!(
                                    help = format!(
                                        "pass --config FILE, or create {} containing `amends \"PatchulaConfig.pkl\"`",
                                        path.display()
                                    ),
                                    "{} has no patchula.pkl",
                                    dir.display()
                                ),
                            ));
                        }
                        None
                    }
                };
                return Ok(Source::Local(dir.clone(), config.map(Box::new)));
            }
            if named {
                return repositories(&options.repositories, options.all_repos)
                    .map(Source::GitHub)
                    .map_err(|e| (USAGE, e));
            }
            let repository = current_repository(services, CHECKOUT_HELP)
                .await
                .map_err(|e| (USAGE, e))?;
            Ok(Source::GitHub(vec![repository]))
        }
    }
}

/// What to do when the working tree has no `patchula.pkl`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missing {
    /// Use the default configuration for this run only.
    Defaults,
    /// Write the starter `patchula.pkl` and read it.
    Write,
    Quit,
}

impl Missing {
    /// The answer a key gives; Enter takes the defaults.
    fn from_key(key: char) -> Option<Self> {
        match key.to_ascii_lowercase() {
            'd' | '\n' => Some(Self::Defaults),
            'w' => Some(Self::Write),
            'q' | 'n' => Some(Self::Quit),
            _ => None,
        }
    }
}

#[derive(Debug)]
enum ConfigChoice {
    Use(Option<Box<patchula_config::Config>>),
    Quit,
}

/// The config for a working tree with no `--config`: none when it has a
/// `patchula.pkl` for the engine to read, else the defaults if
/// `--default-config` or the person at the terminal asks for them. Asked, the
/// person may instead have the starter file written. Without a terminal, it
/// says how to choose.
fn missing_config(
    dir: &std::path::Path,
    default_config: bool,
    json: bool,
    services: &Services,
    style: &output::Style,
) -> Result<ConfigChoice, (u8, miette::Report)> {
    let found = patchula_config::discover(dir)
        .map_err(|e| usage(format!("cannot read {}: {e}", dir.display())))?;
    if found.is_some() {
        return Ok(ConfigChoice::Use(None));
    }
    let defaults = || {
        patchula_config::defaults()
            .map(|config| ConfigChoice::Use(Some(Box::new(config))))
            .map_err(|e| (USAGE, e))
    };
    if default_config {
        return defaults();
    }
    let path = dir.join(patchula_config::CONFIG_PATH);
    if json || !services.interactive() {
        return Err((
            USAGE,
            miette::miette!(
                help = format!(
                    "pass --default-config to use defaults for this run, or create {} containing `amends \"PatchulaConfig.pkl\"`",
                    path.display()
                ),
                "{} has no patchula.pkl",
                dir.display()
            ),
        ));
    }
    let shown = std::env::var_os(HOME_VAR)
        .and_then(|home| dir.strip_prefix(home).ok())
        .map_or_else(
            || dir.display().to_string(),
            |rest| format!("~/{}", rest.display()),
        );
    let choice = |key: &str, text: &str| format!("  {}  {text}\n", style.bold(key));
    let mut question = String::new();
    style.wrap(
        &mut question,
        0,
        &format!("No patchula.pkl found in {shown}."),
        output::Paint::Bold,
    );
    question.push_str(&format!(
        "{}{}{}  {} ",
        choice(
            "d",
            &format!("use defaults for this run {}", style.dim("(Enter)"))
        ),
        choice("w", "write a starter patchula.pkl"),
        choice("q", "quit"),
        style.dim("›"),
    ));
    let answer = services
        .pick(&question, Missing::from_key)
        .map_err(|e| fail(format!("cannot read the answer: {e}")))?;
    match answer {
        Missing::Defaults => {
            eprintln!(
                "{}",
                style.dim("Using defaults for this run (--default-config skips this prompt).\n")
            );
            defaults()
        }
        Missing::Write => {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .and_then(|mut file| file.write_all(patchula_config::STARTER.as_bytes()))
                .map_err(|e| fail(format!("cannot write {}: {e}", path.display())))?;
            eprintln!(
                "{}",
                style.dim(&format!(
                    "Wrote {shown}/{}.\n",
                    patchula_config::CONFIG_PATH
                ))
            );
            Ok(ConfigChoice::Use(None))
        }
        Missing::Quit => Ok(ConfigChoice::Quit),
    }
}

/// Runs git in the current directory: its trimmed stdout, or None on failure.
/// The environment is the minimum git needs, and a hung git is stopped.
async fn git(args: &[&str]) -> Option<String> {
    let mut env = std::collections::BTreeMap::new();
    env.insert("LC_ALL".into(), "C".into());
    // GIT_DIR and GIT_WORK_TREE choose the checkout git reads, as the user set them.
    for var in ["PATH", "HOME", "GIT_DIR", "GIT_WORK_TREE"] {
        if let Some(value) = std::env::var_os(var) {
            env.insert(var.into(), value);
        }
    }
    let output = patchula_process::SystemExecutor
        .run(git_command(std::env::current_dir().ok()?, args, env))
        .await
        .ok()?;
    Some(String::from_utf8_lossy(&output).trim().to_owned())
}

/// The one way the CLI runs git: `args` in `dir`, seeing exactly `env`,
/// under the shared timeout. It reads a line or two, such as a remote's
/// name: 64 KiB, cut beyond. A caller reading a whole listing raises the
/// limit and asks for complete output.
fn git_command(
    dir: std::path::PathBuf,
    args: &[&str],
    env: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
) -> patchula_process::CommandSpec {
    patchula_process::CommandSpec {
        program: "git".into(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: dir,
        env,
        secrets: Vec::new(),
        timeout: GIT_TIMEOUT,
        output_limit: 1 << 16,
        complete_output: false,
    }
}

const CHECKOUT_HELP: &str =
    "name a repository as owner/repo, or pass --all-repos for every repository the token can reach";
const REMOTE_CHECKOUT_HELP: &str = "name a repository as owner/repo";

/// The current checkout's remote: `origin`, or the only remote when there is
/// no `origin`.
async fn git_remote(help: &'static str) -> Result<String, miette::Report> {
    let Some(remotes) = git(&["remote"]).await else {
        return Err(miette::miette!(
            help = help,
            "no repository named, and the current directory is not a Git checkout"
        ));
    };
    let remotes: Vec<&str> = remotes.lines().collect();
    match remotes.as_slice() {
        _ if remotes.contains(&"origin") => Ok("origin".into()),
        [only] => Ok((*only).to_owned()),
        [] => Err(miette::miette!(
            help = help,
            "no repository named, and this checkout has no Git remote"
        )),
        _ => Err(miette::miette!(
            help = help,
            "no repository named, and this checkout has several remotes but no origin"
        )),
    }
}

/// The `owner/name` of the current checkout's GitHub remote.
async fn current_repository(
    services: &Services,
    help: &'static str,
) -> Result<String, miette::Report> {
    #[cfg(test)]
    if let Some(repository) = &services.repository {
        return Ok(repository.clone());
    }
    let _ = services;
    let remote = git_remote(help).await?;
    git(&["remote", "get-url", &remote])
        .await
        .as_deref()
        .and_then(github_repository)
        .ok_or_else(|| {
            miette::miette!(
                help = help,
                "no repository named, and the {remote} remote is not a github.com repository"
            )
        })
}

/// `owner/name` from a github.com remote URL in HTTPS, SSH, Git or scp-like form.
fn github_repository(url: &str) -> Option<String> {
    let host_of = |authority: &str| {
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        host.split_once(':')
            .map_or(host, |(host, _)| host)
            .to_ascii_lowercase()
    };
    let (host, path) = match url.split_once("://") {
        Some((scheme, rest)) => {
            if !matches!(
                scheme,
                "https" | "http" | "ssh" | "git" | "git+ssh" | "ssh+git"
            ) {
                return None;
            }
            let (authority, path) = rest.split_once('/')?;
            (host_of(authority), path)
        }
        None => {
            let (authority, path) = url.split_once(':')?;
            (host_of(authority), path)
        }
    };
    if host != "github.com" && host != "ssh.github.com" {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    (!owner.is_empty() && !name.is_empty() && !name.contains('/'))
        .then(|| format!("{owner}/{name}"))
}

#[cfg(test)]
mod tests;

/// The working tree a batch read, and the config it applied when that was not
/// the tree's own `patchula.pkl`.
type Checkout = (std::path::PathBuf, Option<patchula_config::Config>);

/// What a local lookup read: the working tree here, or GitHub.
enum Read {
    Checkout(Box<Checkout>),
    GitHub,
}

/// Build the engine from lookup or run flags and run one local batch, with the
/// working tree it read, if it read one. Returns `None` when the user chose to
/// quit an interactive prompt.
async fn report(
    app: &App,
    batch: Batch<'_>,
    services: &Services,
    quiet_stderr: bool,
) -> Result<Option<(patchula_report::Report, Read)>, (u8, miette::Report)> {
    use patchula_engine::{Engine, Options};
    let scan = batch.scan();
    let run = batch.run();
    if let Some(concurrency) = scan.concurrency {
        patchula_engine::check_concurrency(concurrency).map_err(usage)?;
    }
    let (repositories, local, config) = match source(app, batch, services).await? {
        Source::GitHub(repositories) => {
            let config = scan
                .config
                .as_ref()
                .map(|path| patchula_config::load(path))
                .transpose()
                .map_err(|e| (USAGE, e))?;
            (repositories, None, config)
        }
        Source::Local(dir, config) => (Vec::new(), Some(dir), config.map(|config| *config)),
        Source::Quit => return Ok(None),
    };
    let settings = settings(scan)?;
    let concurrency = scan.concurrency.unwrap_or(settings.concurrency);
    let recheck = recheck(run, &settings)?;
    let (credentials, failed) = patchula_engine::settings::credentials(&settings, None);
    if let Some((prefix, reason)) = failed.first() {
        return Err(usage(format!(
            "cannot use the registry credentials for {prefix}: {reason}"
        )));
    }
    let token = services.token().await.ok_or_else(|| fail(TOKEN_HELP))?;
    let dir = cache_dir(scan.cache.as_deref()).map_err(|e| (FAILED, e))?;
    let cache = patchula_cache::Cache::open_dir(&dir, Default::default())
        .await
        .map_err(|e| fail(format!("cannot open the cache in {}: {e}", dir.display())))?;
    let opened = cache.opened();
    if !app.json
        && !quiet_stderr
        && (app.verbose > 0 || opened.cold() || !opened.superseded.is_empty())
    {
        eprintln!("patchula: cache {opened}");
    }
    let spinner = (!app.json)
        .then(|| progress::Spinner::start(app.color))
        .flatten();
    let transport = services.transport().map_err(fail)?;
    let mut engine = Engine::from_settings(
        &settings,
        credentials,
        patchula_engine::Auth::Token(token),
        concurrency,
        recheck,
        cache,
        transport,
    )
    .await
    .map_err(engine_failure)?;
    if let Some(spinner) = &spinner {
        engine = engine.with_progress(spinner.clone());
    }
    if let Some(mise_data) = user::mise_data() {
        engine = engine.with_tool_seed(mise_data);
    }
    let options = Options {
        repositories,
        config: config.clone(),
        config_dir: batch.config_dir().cloned(),
        local: local.clone(),
    };
    let report = if let Some(run) = run {
        engine
            .run(options, run.dry_run, run.allow_lockfile_pending)
            .await
    } else {
        engine.lookup(options).await
    }
    .map_err(engine_failure)?;
    Ok(Some((
        report,
        match local {
            Some(dir) => Read::Checkout(Box::new((dir, config))),
            None => Read::GitHub,
        },
    )))
}
