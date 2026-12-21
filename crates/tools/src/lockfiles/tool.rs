//! What the driver needs to know about each lockfile ecosystem: the one
//! descriptor `descriptor()` maps every `Ecosystem` to, declared beside the
//! code that runs it.
#![deny(clippy::wildcard_enum_match_arm)]
use super::*;

/// How an ecosystem's pinned tools become mise install specs, for
/// `tools install` and `tools prune`.
pub(super) enum Install {
    /// Every `tools` entry installs as `name@version` from `defaults.toml`.
    Plain,
    /// Nothing installs through mise: Rust runs through rustup, and `mise
    /// lock` through the mise on `PATH` itself.
    None,
    /// PHP and Composer install through mise's http backend, not the
    /// registry's `php`/`composer` tools.
    Php,
    /// nix installs as a pinned static build, outside mise's registry.
    Nix,
    /// One tool installs as `name@version` from `defaults.toml`, and no
    /// repository pin overrides it.
    Fixed(&'static str),
}

/// How the pinned tools run the ecosystem's binary once `mise exec` has
/// them installed.
#[derive(Clone, Copy)]
pub(super) enum Run {
    /// The binary's program (`Bin::program`): `mise exec -- tools -- bin args`.
    Direct,
    /// Through rustup: the named tool's pin is the toolchain,
    /// `rustup run <version> bin`, with the run's own Cargo home.
    Rustup(&'static str),
    /// The mise on `PATH` itself, with the project configuration the outer
    /// `--no-config` turns off: `env -u MISE_NO_CONFIG mise args`. Like
    /// every mise of the Count, it runs no plugin backend
    /// (`patchula_mise_run::sandbox_env`).
    Mise,
    /// Through `/bin/sh -c`, for a tool whose exit status and streams the
    /// run must keep whole rather than letting the executor turn a nonzero
    /// exit into a bounded failure.
    Shell,
}

/// How far `validate_targets` proves this ecosystem moved a requested
/// target from the regenerated files.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Proof {
    /// The files are trusted as the tool wrote them.
    None,
    /// The manifest must still declare the requested value.
    Declared,
    /// The manifest declares it and the lock records it resolved.
    DeclaredAndResolved,
}

/// How much of a run's output the executor keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Output {
    /// The executor's default limit.
    Default,
    /// Everything, for a tool whose answer is JSON.
    Complete,
}

/// Where an ecosystem's runs happen, and so what they may read and change.
pub(super) enum Tree {
    /// The run's shared tree, which holds only the files the managers'
    /// roles name. A change there is accepted by its path's role.
    Shared,
    /// A Git work tree of its own, holding every regular file under each
    /// directory the ecosystem runs in. Its runs claim every change Git
    /// reports there, whatever the path.
    Own {
        /// The directories its tool leaves in a directory it runs in that
        /// never enter a commit.
        scratch: &'static [&'static str],
    },
}

/// What the lockfile driver needs to know about one ecosystem.
pub(super) struct Tool {
    /// The managers whose files steer this ecosystem's fetches, for the
    /// public-only verdict.
    pub steers: &'static [Manager],
    /// The tool versions its runs resolve through `versions`: every
    /// `defaults.toml` key its invocations ask for, which the repository's
    /// own pins override. Only these pins are read and checked; an
    /// ecosystem with none resolves no versions at all.
    pub tools: &'static [&'static str],
    /// How its pinned tools become mise install specs.
    pub install: Install,
    /// How its binary runs under the pinned tools.
    pub run: Run,
    /// How far `validate_targets` proves its targets from regenerated files.
    pub proof: Proof,
    /// How much of the ecosystem's tool output a run keeps.
    pub output: Output,
    /// The tree its runs happen in.
    pub tree: Tree,
}

impl Tool {
    /// The `(tool, version)` specs `tools install` and `tools prune` use
    /// for this ecosystem.
    pub(super) fn install_specs(
        &self,
        defaults: &toml_edit::Document<&'static str>,
    ) -> Vec<(String, String)> {
        match self.install {
            Install::Plain => self
                .tools
                .iter()
                .filter_map(|tool| {
                    Some((
                        (*tool).to_string(),
                        defaults["tools"][*tool].as_str()?.to_string(),
                    ))
                })
                .collect(),
            Install::Fixed(tool) => defaults["tools"][tool]
                .as_str()
                .map(|version| vec![(tool.to_string(), version.to_string())])
                .unwrap_or_default(),
            Install::None => Vec::new(),
            // The prebuilt static PHP and Composer's own download.
            Install::Php => match (
                defaults["tools"]["php"].as_str(),
                defaults["tools"]["composer"].as_str(),
            ) {
                (Some(php), Some(composer)) => super::php::tools(php, composer),
                _ => Vec::new(),
            },
            // Static nix exists for Linux only; elsewhere flake locks fail
            // clearly.
            Install::Nix => super::nix::tools().unwrap_or_default(),
        }
    }
}

/// The descriptor for `ecosystem`; the match is exhaustive, so a new
/// `Ecosystem` variant fails to compile until it has one.
pub(super) fn descriptor(ecosystem: Ecosystem) -> &'static Tool {
    match ecosystem {
        Ecosystem::Node => &super::node::DESCRIPTOR,
        Ecosystem::Cargo => &super::cargo::DESCRIPTOR,
        Ecosystem::Go => &super::go::DESCRIPTOR,
        Ecosystem::Terraform => &super::terraform::DESCRIPTOR,
        Ecosystem::Mise => &super::mise::DESCRIPTOR,
        Ecosystem::Python => &super::python::DESCRIPTOR,
        Ecosystem::GradleWrapper => &super::wrapper::DESCRIPTOR,
        Ecosystem::Dotnet => &super::dotnet::DESCRIPTOR,
        Ecosystem::Ruby => &super::ruby::DESCRIPTOR,
        Ecosystem::Php => &super::php::DESCRIPTOR,
        Ecosystem::Nix => &super::nix::DESCRIPTOR,
        Ecosystem::Apm => &super::apm::DESCRIPTOR,
        Ecosystem::Actions => &super::actions::DESCRIPTOR,
        Ecosystem::FluxBundle => &super::flux::DESCRIPTOR,
        Ecosystem::Helm => &super::helm::DESCRIPTOR,
        Ecosystem::Pkl => &super::pkl::DESCRIPTOR,
    }
}

/// Every descriptor, in `Ecosystem` order.
pub(super) fn descriptors() -> impl Iterator<Item = &'static Tool> {
    [
        Ecosystem::Node,
        Ecosystem::Cargo,
        Ecosystem::Go,
        Ecosystem::Terraform,
        Ecosystem::Mise,
        Ecosystem::Python,
        Ecosystem::GradleWrapper,
        Ecosystem::Dotnet,
        Ecosystem::Ruby,
        Ecosystem::Php,
        Ecosystem::Nix,
        Ecosystem::Apm,
        Ecosystem::Actions,
        Ecosystem::FluxBundle,
        Ecosystem::Helm,
        Ecosystem::Pkl,
    ]
    .into_iter()
    .map(descriptor)
}
