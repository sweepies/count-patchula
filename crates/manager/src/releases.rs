//! The registry releases a lockfile records, read back after a refresh to
//! check how old each release it newly locks is.
use crate::bundler::RUBYGEMS;
use crate::npm::NPM;
use crate::origins::{Named, Public};
use crate::pypi::PYPI;
use crate::*;

/// Each package a lockfile takes from a registry, and its locked versions.
/// Packages from git, a path or a plain archive are not in it.
pub struct Releases {
    scheme: Scheme,
    packages: BTreeMap<PackageId, BTreeMap<String, Option<String>>>,
}

impl Releases {
    /// The releases the lockfile at `path` records, or `None` when its
    /// format records no registry releases the Count can date. `Err` when
    /// the text is not the format its name says.
    pub fn read(path: &str, text: &str) -> Option<Result<Self, String>> {
        let (scheme, packages) = match crate::roles::leaf(path) {
            "Cargo.lock" => (Scheme::Semver, cargo(text)),
            "package-lock.json" | "npm-shrinkwrap.json" => (Scheme::Semver, npm(text)),
            "pnpm-lock.yaml" | "aube-lock.yaml" => (Scheme::Semver, pnpm(text)),
            "yarn.lock" => (Scheme::Semver, Some(yarn(text))),
            "bun.lock" => (Scheme::Semver, bun(text)),
            "uv.lock" => (Scheme::Pep440, uv(text)),
            "pylock.toml" => (Scheme::Pep440, pylock(text)),
            "Gemfile.lock" => (Scheme::Rubygems, Some(gemfile(text))),
            "composer.lock" => (Scheme::Composer, composer(text)),
            "Chart.lock" | "requirements.lock" => (Scheme::Semver, chart(text)),
            leaf if patchula_mise::paths::lockfile(leaf) => (Scheme::Loose, mise(text)),
            _ => return None,
        };
        Some(
            packages
                .map(|Packages(packages)| Self { scheme, packages })
                .ok_or_else(|| format!("{path}: the Count could not read this lockfile")),
        )
    }
    /// How the lockfile's versions are ordered.
    pub fn scheme(&self) -> Scheme {
        self.scheme
    }
    /// Each package to its locked versions, each with the publish date the
    /// lock records for it, in RFC 3339.
    pub fn packages(&self) -> &BTreeMap<PackageId, BTreeMap<String, Option<String>>> {
        &self.packages
    }
}

/// The packages one format's reader found.
#[derive(Default)]
struct Packages(BTreeMap<PackageId, BTreeMap<String, Option<String>>>);

impl Packages {
    fn add(&mut self, id: PackageId, version: &str, published: Option<String>) {
        self.0
            .entry(id)
            .or_default()
            .insert(version.to_owned(), published);
    }
}

/// The package `name` at the registry `url`, or `None` for a registry the
/// Count cannot request.
fn at(public: &Public, url: &str, name: &str) -> Option<PackageId> {
    match Named::parse(url, public) {
        Named::Public => Some(PackageId::public(public.source, name)),
        Named::Url(url) => Some(PackageId::new(
            public.source,
            Some(Registry::Named(url)),
            name,
        )),
        Named::Unusable(_) => None,
    }
}

fn document(text: &str) -> Option<toml_edit::Document<&str>> {
    toml_edit::Document::parse(text).ok()
}

fn cargo(text: &str) -> Option<Packages> {
    let lock = document(text)?;
    let mut out = Packages::default();
    let packages = lock.get("package").and_then(|p| p.as_array_of_tables());
    for package in packages.into_iter().flatten() {
        let field = |key: &str| package.get(key).and_then(|v| v.as_str());
        let (Some(name), Some(version), Some(source)) =
            (field("name"), field("version"), field("source"))
        else {
            continue;
        };
        let id = if crate::cargo::crates_io(source) {
            PackageId::public(Source::Crates, name)
        } else if let Some(url) = source.strip_prefix("sparse+").and_then(crate::registry_url) {
            let index = Registry::Named(format!("sparse+{url}/"));
            PackageId::new(Source::Crates, Some(index), name)
        } else {
            continue;
        };
        out.add(id, version, None);
    }
    Some(out)
}

/// The npm package a tarball `url` serves, by the registries' layout
/// `<registry>/<name>/-/<file>.tgz`. `None` for any other archive.
fn tarball(url: &str, name: &str) -> Option<PackageId> {
    let url = url.split(['#', '?']).next().unwrap_or(url);
    let encoded = name.replace('/', "%2f");
    let registry = [name, &encoded, &name.replace('/', "%2F")]
        .iter()
        .find_map(|name| Some(url.split_once(&format!("/{name}/-/"))?.0))?;
    at(&NPM, registry, name)
}
/// A version as every npm-family lock writes one a registry served.
fn released(version: &str) -> bool {
    version.starts_with(|c: char| c.is_ascii_digit())
}

fn npm(text: &str) -> Option<Packages> {
    let lock: serde_json::Value = serde_json::from_str(text).ok()?;
    let mut out = Packages::default();
    for (key, entry) in lock.get("packages")?.as_object()? {
        let field = |name: &str| entry.get(name).and_then(|v| v.as_str());
        let (Some((_, installed)), Some(version)) =
            (key.rsplit_once("node_modules/"), field("version"))
        else {
            continue;
        };
        // An alias is installed under one name and records the real one.
        let name = field("name").unwrap_or(installed);
        let id = match field("resolved") {
            Some(url) => tarball(url, name),
            None => Some(PackageId::public(Source::Npm, name)),
        };
        if let Some(id) = id {
            out.add(id, version, None);
        }
    }
    Some(out)
}

/// `pnpm-lock.yaml` and `aube-lock.yaml`: `packages` keyed `name@version`,
/// with a leading `/` before v9.
fn pnpm(text: &str) -> Option<Packages> {
    let lock: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).ok()?;
    let mut out = Packages::default();
    let packages = lock.get("packages").and_then(|v| v.as_mapping());
    for (key, entry) in packages.into_iter().flatten() {
        let Some((name, version)) = key
            .as_str()
            .and_then(|key| crate::via::split_key(key.strip_prefix('/').unwrap_or(key)))
        else {
            continue;
        };
        let Some(resolution) = entry.get("resolution") else {
            continue;
        };
        let id = match resolution.get("tarball").and_then(|v| v.as_str()) {
            Some(url) => tarball(url, name),
            None if resolution.get("integrity").is_some() => {
                Some(PackageId::public(Source::Npm, name))
            }
            None => None,
        };
        if let Some(id) = id {
            out.add(id, version, None);
        }
    }
    Some(out)
}

/// `yarn.lock` in both formats. Berry names a package and its version in
/// `resolution: "name@npm:version"`. Classic names a package by the
/// descriptors above its `version`, and its tarball in `resolved`.
fn yarn(text: &str) -> Packages {
    let mut out = Packages::default();
    let (mut name, mut version) = (None::<&str>, None::<&str>);
    for line in text.lines() {
        let unquoted = |value: &'_ str| -> String { value.trim().trim_matches('"').to_owned() };
        if let Some(resolution) = line.strip_prefix("  resolution: ") {
            let resolution = unquoted(resolution);
            let (locator, bindings) = resolution.split_once("::").unwrap_or((&resolution, ""));
            // The protocol follows the `@` after the name, whose own scope
            // may start with one.
            let Some((name, version)) = locator
                .rsplit_once("@npm:")
                .filter(|(name, _)| !name.get(1..).is_some_and(|rest| rest.contains('@')))
            else {
                continue;
            };
            let archive = bindings
                .split('&')
                .find_map(|binding| binding.strip_prefix("__archiveUrl="))
                .map(|url| percent_encoding::percent_decode_str(url).decode_utf8_lossy());
            let id = match archive {
                Some(url) => tarball(&url, name),
                None => Some(PackageId::public(Source::Npm, name)),
            };
            if let Some(id) = id {
                out.add(id, version, None);
            }
        } else if !line.starts_with([' ', '#']) && line.ends_with(':') {
            let descriptor = line.split([',', ':']).next().unwrap_or("");
            // `alias@npm:real@range` installs `real`.
            let real = line
                .split_once("@npm:")
                .map(|(_, real)| real.trim_start_matches('"'))
                .filter(|real| real.get(1..).is_some_and(|rest| rest.contains('@')));
            name = package_of(real.unwrap_or(descriptor));
            version = None;
        } else if let Some(value) = line.strip_prefix("  version ") {
            version = Some(value.trim_matches('"'));
        } else if let Some(url) = line.strip_prefix("  resolved ")
            && let (Some(name), Some(version)) = (name, version)
            && let Some(id) = tarball(&unquoted(url), name)
        {
            out.add(id, version, None);
        }
    }
    out
}
/// The package of a `name@range` descriptor.
pub(crate) fn package_of(descriptor: &str) -> Option<&str> {
    let descriptor = descriptor.trim().trim_matches('"');
    let (at, _) = descriptor.char_indices().skip(1).find(|(_, c)| *c == '@')?;
    Some(&descriptor[..at])
}

/// `bun.lock`: each package an array of `name@version` and, for one from
/// a registry, that registry's URL or `""` for the default.
fn bun(text: &str) -> Option<Packages> {
    let lock = crate::npm::ast(text, true).ok()?;
    let mut out = Packages::default();
    let packages = lock.as_object()?.get_object("packages")?;
    for entry in &packages.properties {
        let Some(array) = entry.value.as_array() else {
            continue;
        };
        let text = |n: usize| array.elements.get(n).and_then(|v| v.as_string_lit());
        let (Some(spec), Some(registry)) = (text(0), text(1)) else {
            continue;
        };
        let Some((name, version)) = spec
            .value
            .rsplit_once('@')
            .filter(|(_, version)| released(version))
        else {
            continue;
        };
        let id = if registry.value.is_empty() {
            Some(PackageId::public(Source::Npm, name))
        } else if registry.value.contains("/-/") {
            tarball(&registry.value, name)
        } else {
            at(&NPM, &registry.value, name)
        };
        if let Some(id) = id {
            out.add(id, version, None);
        }
    }
    Some(out)
}

/// The earliest `upload-time` among a Python release's files, as the index
/// itself is read.
fn uploaded(package: &toml_edit::Table) -> Option<String> {
    let time = |file: &toml_edit::Value| {
        let time = file.as_inline_table()?.get("upload-time")?;
        time.as_str()
            .map(str::to_owned)
            .or_else(|| time.as_datetime().map(ToString::to_string))
    };
    let wheels = package.get("wheels").and_then(|w| w.as_array());
    package
        .get("sdist")
        .and_then(|sdist| sdist.as_value())
        .into_iter()
        .chain(wheels.into_iter().flatten())
        .filter_map(time)
        .min()
}
fn python(
    text: &str,
    key: &str,
    index: impl Fn(&toml_edit::Table) -> Option<String>,
) -> Option<Packages> {
    let lock = document(text)?;
    let mut out = Packages::default();
    let packages = lock.get(key).and_then(|p| p.as_array_of_tables());
    for package in packages.into_iter().flatten() {
        let field = |key: &str| package.get(key).and_then(|v| v.as_str());
        let (Some(name), Some(version), Some(index)) =
            (field("name"), field("version"), index(package))
        else {
            continue;
        };
        if let Some(id) = at(&PYPI, &index, name) {
            out.add(id, version, uploaded(package));
        }
    }
    Some(out)
}
fn uv(text: &str) -> Option<Packages> {
    python(text, "package", |package| {
        let registry = package.get("source")?.get("registry")?;
        registry.as_str().map(str::to_owned)
    })
}
fn pylock(text: &str) -> Option<Packages> {
    python(text, "packages", |package| {
        package.get("index")?.as_str().map(str::to_owned)
    })
}

/// `Gemfile.lock`: each `GEM` section names its `remote:` and, four spaces
/// in, `name (version)`, the version with a `-platform` for a built gem.
fn gemfile(text: &str) -> Packages {
    let mut out = Packages::default();
    let (mut gems, mut remote) = (false, "");
    for line in text.lines() {
        if !line.starts_with(' ') {
            gems = line == "GEM";
        } else if !gems {
            continue;
        } else if let Some(url) = line.strip_prefix("  remote: ") {
            remote = url;
        } else if let Some((name, version)) = line
            .strip_prefix("    ")
            .filter(|spec| !spec.starts_with(' '))
            .and_then(|spec| spec.strip_suffix(')')?.split_once(" ("))
        {
            let version = version.split('-').next().unwrap_or(version);
            if let Some(id) = at(&RUBYGEMS, remote, name) {
                out.add(id, version, None);
            }
        }
    }
    out
}

/// `composer.lock`. Composer 2.11 records when a release was published;
/// every version records the release's own `time`.
fn composer(text: &str) -> Option<Packages> {
    let lock: serde_json::Value = serde_json::from_str(text).ok()?;
    let mut out = Packages::default();
    let packages = ["packages", "packages-dev"]
        .iter()
        .filter_map(|key| lock.get(key)?.as_array())
        .flatten();
    for package in packages {
        let field = |key: &str| package.get(key).and_then(|v| v.as_str());
        let (Some(name), Some(version)) = (field("name"), field("version")) else {
            continue;
        };
        // A branch is not a release.
        if version.starts_with("dev-") || version.ends_with("-dev") {
            continue;
        }
        let published = field("published-time").or_else(|| field("time"));
        out.add(
            PackageId::public(Source::Packagist, name),
            version,
            published.map(str::to_owned),
        );
    }
    Some(out)
}

fn chart(text: &str) -> Option<Packages> {
    let mut out = Packages::default();
    for (package, version) in crate::helm::locked(text)? {
        // An OCI registry dates nothing.
        if patchula_config::split_package(&package).is_some() {
            out.add(PackageId::public(Source::Helm, package), &version, None);
        }
    }
    Some(out)
}

fn mise(text: &str) -> Option<Packages> {
    let lock = document(text)?;
    let mut out = Packages::default();
    let tools = lock.get("tools").and_then(|t| t.as_table_like());
    for (tool, entries) in tools.into_iter().flat_map(|t| t.iter()) {
        for entry in entries.as_array_of_tables().into_iter().flatten() {
            if let Some(version) = entry.get("version").and_then(|v| v.as_str()) {
                out.add(PackageId::public(Source::Mise, tool), version, None);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every release `path` records, as `source registry name version date`.
    fn read(path: &str, text: &str) -> Vec<String> {
        let releases = Releases::read(path, text).unwrap().unwrap();
        releases
            .packages()
            .iter()
            .flat_map(|(id, versions)| {
                versions.iter().map(|(version, date)| {
                    let registry = id.registry.as_ref().map_or("-", |r| r.recorded());
                    let date = date.as_deref().unwrap_or("-");
                    format!("{} {registry} {} {version} {date}", id.source, id.name)
                })
            })
            .collect()
    }

    #[test]
    fn a_cargo_lock_lists_registry_crates() {
        let lock = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"own\"\nversion = \"2.0.0\"\nsource = \"sparse+https://crates.example/index/\"\n\n[[package]]\nname = \"git\"\nversion = \"3.0.0\"\nsource = \"git+https://github.com/a/b#abc\"\n";
        assert_eq!(
            read("Cargo.lock", lock),
            [
                "crates - serde 1.0.0 -",
                "crates sparse+https://crates.example/index/ own 2.0.0 -"
            ]
        );
    }

    #[test]
    fn npm_locks_name_the_registry_a_tarball_comes_from() {
        let lock = serde_json::json!({"lockfileVersion": 3, "packages": {
            "": {"version": "1.0.0"},
            "node_modules/debug": {"version": "4.4.3", "resolved": "https://registry.npmjs.org/debug/-/debug-4.4.3.tgz"},
            "node_modules/a/node_modules/debug": {"version": "3.0.0", "resolved": "https://registry.npmjs.org/debug/-/debug-3.0.0.tgz"},
            "node_modules/alias": {"name": "@s/real", "version": "1.0.0", "resolved": "https://npm.example/repo/@s/real/-/real-1.0.0.tgz"},
            "node_modules/git": {"version": "1.0.0", "resolved": "git+ssh://git@github.com/a/b.git#abc"},
            "node_modules/ws": {"resolved": "packages/ws", "link": true}
        }})
        .to_string();
        assert_eq!(
            read("web/package-lock.json", &lock),
            [
                "npm - debug 3.0.0 -",
                "npm - debug 4.4.3 -",
                "npm https://npm.example/repo @s/real 1.0.0 -"
            ]
        );
    }

    #[test]
    fn pnpm_yarn_and_bun_locks_list_registry_packages() {
        let pnpm = "lockfileVersion: '9.0'\npackages:\n  '@s/a@1.0.0':\n    resolution: {integrity: sha512-x}\n  b@2.0.0:\n    resolution: {integrity: sha512-x, tarball: 'https://npm.example/b/-/b-2.0.0.tgz'}\n  c@https://codeload.github.com/x/c/tar.gz/abc:\n    resolution: {tarball: 'https://codeload.github.com/x/c/tar.gz/abc'}\n";
        let expected = ["npm - @s/a 1.0.0 -", "npm https://npm.example b 2.0.0 -"];
        assert_eq!(read("pnpm-lock.yaml", pnpm), expected);
        assert_eq!(read("aube-lock.yaml", pnpm), expected);
        let v6 = "lockfileVersion: '6.0'\npackages:\n  /@s/a@1.0.0(b@2.0.0):\n    resolution: {integrity: sha512-x}\n";
        assert_eq!(read("pnpm-lock.yaml", v6), expected[..1]);

        let classic = "# yarn lockfile v1\n\n\n\"@s/a@^1.0.0\", \"@s/a@^1.0.1\":\n  version \"1.0.0\"\n  resolved \"https://registry.yarnpkg.com/@s/a/-/a-1.0.0.tgz#abc\"\n  integrity sha512-x\n\n\"alias@npm:b@^2.0.0\":\n  version \"2.0.0\"\n  resolved \"https://npm.example/b/-/b-2.0.0.tgz#abc\"\n  dependencies:\n    \"@s/a\" \"^1.0.0\"\n\n\"c@github:x/c\":\n  version \"3.0.0\"\n  resolved \"https://codeload.github.com/x/c/tar.gz/abc\"\n";
        assert_eq!(read("yarn.lock", classic), expected);

        let berry = "__metadata:\n  version: 8\n\n\"@s/a@npm:^1.0.0\":\n  version: 1.0.0\n  resolution: \"@s/a@npm:1.0.0\"\n  languageName: node\n\n\"b@npm:^2.0.0\":\n  version: 2.0.0\n  resolution: \"b@npm:2.0.0::__archiveUrl=https%3A%2F%2Fnpm.example%2Fb%2F-%2Fb-2.0.0.tgz\"\n\n\"p@patch:p@npm%3A1.0.0#./p.patch\":\n  version: 1.0.0\n  resolution: \"p@patch:p@npm%3A1.0.0#./p.patch::version=1.0.0&hash=abc\"\n\n\"x@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"x@workspace:.\"\n";
        assert_eq!(read("yarn.lock", berry), expected);

        let bun = "{\n  \"packages\": {\n    \"@s/a\": [\"@s/a@1.0.0\", \"\", {}, \"sha512-x\"],\n    \"alias\": [\"b@2.0.0\", \"https://npm.example/\", {}, \"sha512-x\"],\n    \"ws\": [\"ws@workspace:packages/ws\"],\n    \"c\": [\"c@github:x/c#abc\", {}, \"x-c-abc\"],\n  }\n}\n";
        assert_eq!(read("bun.lock", bun), expected);
    }

    #[test]
    fn python_locks_carry_the_first_upload_of_a_release() {
        let uv = "version = 1\n\n[[package]]\nname = \"boto3\"\nversion = \"1.0\"\nsource = { registry = \"https://pypi.org/simple\" }\nsdist = { url = \"x\", upload-time = \"2026-05-29T19:33:30Z\" }\nwheels = [\n    { url = \"y\", upload-time = \"2026-05-29T19:33:27Z\" },\n]\n\n[[package]]\nname = \"own\"\nversion = \"2.0\"\nsource = { registry = \"https://py.example/simple\" }\n\n[[package]]\nname = \"app\"\nversion = \"0.1\"\nsource = { virtual = \".\" }\n";
        let expected = [
            "pypi - boto3 1.0 2026-05-29T19:33:27Z",
            "pypi https://py.example/simple own 2.0 -",
        ];
        assert_eq!(read("uv.lock", uv), expected);
        let pylock = "lock-version = \"1.0\"\n\n[[packages]]\nname = \"boto3\"\nversion = \"1.0\"\nindex = \"https://pypi.org/simple\"\nsdist = { url = \"x\", upload-time = 2026-05-29T19:33:30Z }\nwheels = [{ url = \"y\", upload-time = 2026-05-29T19:33:27Z }]\n\n[[packages]]\nname = \"own\"\nversion = \"2.0\"\nindex = \"https://py.example/simple\"\n";
        assert_eq!(read("pylock.toml", pylock), expected);
    }

    #[test]
    fn a_gemfile_lock_lists_each_remotes_gems_without_platforms() {
        let lock = "GIT\n  remote: https://github.com/a/b\n  specs:\n    git (1.0)\n\nGEM\n  remote: https://gems.example/\n  specs:\n    own (2.0)\n\nGEM\n  remote: https://rubygems.org/\n  specs:\n    nokogiri (1.18.0)\n      racc (~> 1.4)\n    nokogiri (1.18.0-x86_64-linux-gnu)\n\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n  nokogiri\n";
        assert_eq!(
            read("Gemfile.lock", lock),
            [
                "rubygems - nokogiri 1.18.0 -",
                "rubygems https://gems.example own 2.0 -"
            ]
        );
    }

    #[test]
    fn composer_chart_and_mise_locks_list_releases() {
        let composer = serde_json::json!({
            "packages": [
                {"name": "a/new", "version": "1.0.0", "time": "2026-01-01T00:00:00+00:00", "published-time": "2026-01-02T00:00:00+00:00"},
                {"name": "a/branch", "version": "dev-main", "time": "2026-01-01T00:00:00+00:00"}
            ],
            "packages-dev": [{"name": "a/old", "version": "v2.0.0", "time": "2026-01-01T00:00:00+00:00"}]
        })
        .to_string();
        assert_eq!(
            read("composer.lock", &composer),
            [
                "packagist - a/new 1.0.0 2026-01-02T00:00:00+00:00",
                "packagist - a/old v2.0.0 2026-01-01T00:00:00+00:00"
            ]
        );
        let chart = "dependencies:\n- name: redis\n  repository: https://charts.example/\n  version: 1.2.3\n- name: oci\n  repository: oci://ghcr.io/x\n  version: 1.0.0\n";
        assert_eq!(
            read("Chart.lock", chart),
            ["helm - https://charts.example|redis 1.2.3 -"]
        );
        let mise = "[[tools.node]]\nversion = \"24.1.0\"\nbackend = \"core:node\"\n\n[[tools.\"github:a/b\"]]\nversion = \"1.0.0\"\n";
        assert_eq!(
            read("mise.lock", mise),
            ["mise - github:a/b 1.0.0 -", "mise - node 24.1.0 -"]
        );
    }

    #[test]
    fn other_locks_are_not_read_and_a_broken_one_is_an_error() {
        assert!(Releases::read("flake.lock", "{}").is_none());
        assert!(Releases::read(".terraform.lock.hcl", "").is_none());
        assert!(Releases::read("package-lock.json", "{").unwrap().is_err());
    }
}
