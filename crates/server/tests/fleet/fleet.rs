//! The synthetic fleet: packages across npm, an OCI registry, GitHub
//! actions and lockfile-only npm packages, and repositories whose
//! dependencies are drawn from a Zipf-like popularity over them.
use crate::rng::{Rng, Zipf};
use crate::world::{self, ACTIONS_OWNER, Kind, Package, REGISTRY, Version, World};
use std::collections::BTreeMap;

pub const OWNER: &str = "fleet";
const DAY_MS: i64 = 24 * 3_600_000;

/// What kind of repository it is, which decides its files and config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// npm, an image or two and a workflow; the Count writes PRs.
    Plain,
    /// Hundreds of npm dependencies.
    Heavy,
    /// npm with a `package-lock.json`, report-only: a lockfile change
    /// needs a lockfile tool, which an offline simulation has none of.
    Lockfile,
    /// No `patchula.pkl`: the Count only visits it.
    Unconfigured,
}

#[derive(Clone, Debug)]
pub struct Repo {
    pub name: String,
    pub shape: Shape,
    /// `defaults.waitHours`.
    pub wait: u32,
    /// Package index → the version the repository declares.
    pub deps: BTreeMap<usize, String>,
    /// Lockfile-only package index → locked version.
    pub locked: BTreeMap<usize, String>,
    /// Image and action package index → the digest the repository pins:
    /// the tag's digest when the repository was made. A person's push keeps
    /// it, so a tag that moves later leaves the pin behind.
    pub pins: BTreeMap<usize, String>,
    /// Pushes so far; each one changes the README and the head.
    pub pushes: u32,
    /// The App installation the repository belongs to.
    pub installation: u64,
    /// `prs.dashboard`: plain repositories at an index of 1 modulo 4 keep
    /// one, 17 of the 77 plain ones in every hundred.
    pub dashboard: bool,
    /// More config lines inside `prs { }` and `defaults { }`, for scenarios.
    pub extra: (String, String),
}

impl Repo {
    pub fn head(&self) -> String {
        world::digest(&format!("{}@{}", self.name, self.pushes), 40)
    }
    pub fn configured(&self) -> bool {
        self.shape != Shape::Unconfigured
    }
    /// Every package the repository's answer reads.
    pub fn reads(&self, package: usize) -> bool {
        self.deps.contains_key(&package) || self.locked.contains_key(&package)
    }
    pub fn files(&self, world: &World) -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        files.insert(
            "README.md".into(),
            format!("# {}\n\npush {}\n", self.name, self.pushes),
        );
        let of = |kind: Kind| {
            self.deps
                .iter()
                .filter(move |(index, _)| world.packages[**index].kind == kind)
                .map(|(index, version)| (&world.packages[*index], version.as_str()))
        };
        let npm: BTreeMap<&str, &str> = of(Kind::Npm).map(|(p, v)| (p.name.as_str(), v)).collect();
        files.insert(
            "package.json".into(),
            serde_json::to_string_pretty(&serde_json::json!({
                "name": self.name.replace('/', "-"), "version": "1.0.0", "private": true,
                "dependencies": npm,
            }))
            .unwrap()
                + "\n",
        );
        if self.shape == Shape::Lockfile {
            let mut packages = serde_json::Map::new();
            packages.insert(
                String::new(),
                serde_json::json!({"name": self.name.replace('/', "-"), "version": "1.0.0", "dependencies": npm}),
            );
            let locked =
                npm.iter()
                    .map(|(n, v)| (*n, *v))
                    .chain(self.locked.iter().map(|(index, version)| {
                        (world.packages[*index].name.as_str(), version.as_str())
                    }));
            for (name, version) in locked {
                packages.insert(
                    format!("node_modules/{name}"),
                    serde_json::json!({"version": version,
                        "resolved": format!("https://registry.npmjs.org/{name}/-/{name}-{version}.tgz"),
                        "integrity": format!("sha512-{}", world::digest(&format!("{name}@{version}"), 32))}),
                );
            }
            files.insert(
                "package-lock.json".into(),
                serde_json::to_string_pretty(&serde_json::json!({
                    "name": self.name.replace('/', "-"), "version": "1.0.0",
                    "lockfileVersion": 3, "requires": true, "packages": packages,
                }))
                .unwrap()
                    + "\n",
            );
        }
        let images: Vec<String> = of(Kind::Image)
            .enumerate()
            .zip(self.pins_of(world, Kind::Image))
            .map(|((stage, (p, tag)), digest)| {
                format!(
                    "FROM {REGISTRY}/{}:{tag}@{digest} AS stage{stage}\n",
                    p.name
                )
            })
            .collect();
        if !images.is_empty() {
            files.insert("Dockerfile".into(), images.concat());
        }
        let steps: Vec<String> = of(Kind::Action)
            .zip(self.pins_of(world, Kind::Action))
            .map(|((p, version), sha)| format!("      - uses: {}@{sha} # v{version}\n", p.name))
            .collect();
        if !steps.is_empty() {
            files.insert(
                ".github/workflows/ci.yml".into(),
                format!(
                    "on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n{}",
                    steps.concat()
                ),
            );
        }
        if let Some(config) = self.config() {
            files.insert("patchula.pkl".into(), config);
        }
        files
    }
    /// The pinned digests of the repository's packages of `kind`, in
    /// package index order.
    fn pins_of<'a>(&'a self, world: &'a World, kind: Kind) -> impl Iterator<Item = &'a String> {
        self.pins
            .iter()
            .filter(move |(index, _)| world.packages[**index].kind == kind)
            .map(|(_, digest)| digest)
    }
    fn config(&self) -> Option<String> {
        let active = if self.shape == Shape::Lockfile {
            "\n  active = false"
        } else {
            ""
        };
        self.configured().then(|| {
            format!(
                "amends \"PatchulaConfig.pkl\"\nuseVersionsHost = false\nprs {{ dashboard = {}{} }}\nsecurity {{ images = false }}\ndefaults {{\n  waitHours = {}\n  releaseNotes = false{active}{}\n}}\nmanagers = new Listing {{\n  \"npm\"\n  \"dockerfile\"\n  \"github-actions\"\n}}\n",
                self.dashboard, self.extra.0, self.wait, self.extra.1
            )
        })
    }
}

/// Each package a repository's files pin, by name: the version or tag, and
/// the digest an image or action pins. Reads the files [`Repo::files`]
/// writes, and the same lines with a rewritten version or digest.
pub fn pinned(files: &BTreeMap<String, String>) -> BTreeMap<String, (String, Option<String>)> {
    let mut found = BTreeMap::new();
    if let Some(manifest) = files.get("package.json")
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(manifest)
        && let Some(deps) = value["dependencies"].as_object()
    {
        for (name, version) in deps {
            if let Some(version) = version.as_str() {
                found.insert(name.clone(), (version.to_owned(), None));
            }
        }
    }
    for line in files.get("Dockerfile").map_or("", String::as_str).lines() {
        // FROM {REGISTRY}/{name}:{tag}@{digest} AS stageN
        let Some(image) = line
            .strip_prefix("FROM ")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|image| image.strip_prefix(&format!("{REGISTRY}/")))
        else {
            continue;
        };
        let (reference, digest) = image.split_once('@').unwrap_or((image, ""));
        if let Some((name, tag)) = reference.rsplit_once(':') {
            let digest = (!digest.is_empty()).then(|| digest.to_owned());
            found.insert(name.to_owned(), (tag.to_owned(), digest));
        }
    }
    for line in files
        .get(".github/workflows/ci.yml")
        .map_or("", String::as_str)
        .lines()
    {
        //       - uses: {name}@{sha} # v{version}
        let Some(rest) = line.trim().strip_prefix("- uses: ") else {
            continue;
        };
        let (pin, comment) = rest.split_once('#').unwrap_or((rest, ""));
        let Some((name, sha)) = pin.trim().split_once('@') else {
            continue;
        };
        let version = comment.trim().trim_start_matches('v').to_owned();
        found.insert(name.to_owned(), (version, Some(sha.to_owned())));
    }
    found
}

/// The fleet's size and shape.
#[derive(Clone, Debug)]
pub struct Size {
    /// Repositories per installation.
    pub repos: usize,
    /// App installations, each with its own repositories over the one
    /// package pool.
    pub installations: usize,
    pub packages: usize,
    /// Dependencies of the one heavy repository.
    pub heavy: usize,
}

/// Packages and repositories, drawn from `rng`; every package's history
/// ends before `start`.
pub fn generate(rng: &mut Rng, size: &Size, start: i64) -> (World, Vec<Repo>) {
    let mut world = World::default();
    // Shares of the packages: mostly npm, then actions, images and
    // lockfile-only packages.
    let kinds = [
        (Kind::Npm, 0.6),
        (Kind::Action, 0.15),
        (Kind::Image, 0.12),
        (Kind::Lock, 0.13),
    ];
    let mut pools: BTreeMap<&'static str, Vec<usize>> = BTreeMap::new();
    for (kind, share) in kinds {
        let count = ((size.packages as f64 * share).round() as usize).max(4);
        for i in 0..count {
            let name = match kind {
                Kind::Npm => format!("pkg-{i}"),
                Kind::Lock => format!("lib-{i}"),
                Kind::Image => format!("img/image-{i}"),
                Kind::Action => format!("{ACTIONS_OWNER}/action-{i}"),
            };
            let index = world.add(history(rng, kind, &name, start));
            pools.entry(label(kind)).or_default().push(index);
        }
    }
    let zipf: BTreeMap<&str, Zipf> = pools
        .iter()
        .map(|(kind, pool)| (*kind, Zipf::new(pool.len(), 1.1)))
        .collect();
    let pick = |rng: &mut Rng, kind: Kind, k: usize| -> Vec<usize> {
        let pool = &pools[label(kind)];
        zipf[label(kind)]
            .distinct(rng, k)
            .into_iter()
            .map(|rank| pool[rank])
            .collect()
    };
    let mut repos = Vec::new();
    for i in 0..size.repos * size.installations {
        // Every installation gets the same mix of shapes.
        let shape = if i % size.repos == 0 {
            Shape::Heavy
        } else if i % size.repos % 10 == 3 {
            Shape::Unconfigured
        } else if i % size.repos % 7 == 2 {
            Shape::Lockfile
        } else {
            Shape::Plain
        };
        let wait = [0, 24, 24, 2][rng.below(4)];
        let mut deps = BTreeMap::new();
        let mut locked = BTreeMap::new();
        let npm = match shape {
            Shape::Heavy => size.heavy,
            _ => rng.between(3, 25),
        };
        let mut chosen = pick(rng, Kind::Npm, npm);
        if shape == Shape::Plain {
            let images = rng.between(1, 2);
            chosen.extend(pick(rng, Kind::Image, images));
            let actions = rng.between(2, 5);
            chosen.extend(pick(rng, Kind::Action, actions));
        }
        let mut pins = BTreeMap::new();
        for index in chosen {
            let package = &world.packages[index];
            let version = declared(rng, package);
            if matches!(package.kind, Kind::Image | Kind::Action) {
                let digest = &package.version(&version).expect("a declared tag").digest;
                pins.insert(index, digest.clone());
            }
            deps.insert(index, version);
        }
        if shape == Shape::Lockfile {
            let count = rng.between(5, 20);
            for index in pick(rng, Kind::Lock, count) {
                locked.insert(index, declared(rng, &world.packages[index]));
            }
        }
        repos.push(Repo {
            name: format!("{OWNER}/repo-{i:03}"),
            shape,
            wait,
            deps,
            locked,
            pins,
            pushes: 0,
            installation: 1 + (i / size.repos) as u64,
            dashboard: shape == Shape::Plain && i % 4 == 1,
            extra: Default::default(),
        });
    }
    (world, repos)
}

pub fn label(kind: Kind) -> &'static str {
    match kind {
        Kind::Npm => "npm",
        Kind::Lock => "lock",
        Kind::Image => "image",
        Kind::Action => "action",
    }
}

/// A repository mostly declares the newest release, sometimes one behind.
fn declared(rng: &mut Rng, package: &Package) -> String {
    let stable: Vec<&Version> = package.versions.iter().filter(|v| !v.prerelease).collect();
    let back = if rng.chance(0.15) && stable.len() > 1 {
        2
    } else {
        1
    };
    stable[stable.len() - back].version.clone()
}

/// A package's past: a few releases over the last year.
fn history(rng: &mut Rng, kind: Kind, name: &str, start: i64) -> Package {
    let count = rng.between(2, 6);
    let mut versions = Vec::new();
    let (mut major, mut minor, mut patch) = (rng.between(1, 4) as u64, 0u64, 0u64);
    for n in 0..count {
        let published =
            start - DAY_MS * (30 + 60 * (count - n) as i64) - rng.below(DAY_MS as usize) as i64;
        let version = format!("{major}.{minor}.{patch}");
        versions.push(Version {
            digest: initial_digest(kind, name, &version),
            version,
            published,
            prerelease: false,
            deprecated: false,
        });
        if rng.chance(0.3) {
            minor += 1;
            patch = 0;
        } else {
            patch += 1;
        }
        if rng.chance(0.05) {
            major += 1;
            minor = 0;
            patch = 0;
        }
    }
    Package {
        kind,
        name: name.into(),
        versions,
    }
}

pub fn initial_digest(kind: Kind, name: &str, version: &str) -> String {
    moved_digest(kind, name, version, 0)
}

/// The digest of `name`'s `version` after `moves` tag moves.
pub fn moved_digest(kind: Kind, name: &str, version: &str, moves: u32) -> String {
    let seed = format!("{name}:{version}:{moves}");
    match kind {
        Kind::Image => format!("sha256:{}", world::digest(&seed, 64)),
        _ => world::digest(&seed, 40),
    }
}
