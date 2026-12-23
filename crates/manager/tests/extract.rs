use patchula_manager::{Files, Scanner};
use patchula_words::{DependencyKind, Manager};

fn pats(values: &[&str]) -> patchula_config::Patterns {
    let values: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
    patchula_config::Patterns::compile(&values).unwrap()
}

fn re(text: &str) -> patchula_config::ConfigRegex {
    text.to_owned().try_into().unwrap()
}

/// Files from paths and texts the Count read.
#[allow(dead_code)]
fn read_files<const N: usize>(entries: [(String, String); N]) -> patchula_manager::Files {
    entries
        .into_iter()
        .map(|(path, text)| {
            let text = fixture(&text);
            (path, text)
        })
        .collect()
}
/// Fixture text that stands for a file the Count did not read.
const UNREAD: &str = "\u{0}unread";
/// Fixture text that stands for a file past the include chain's rounds.
const UNREAD_DEEP: &str = "\u{0}unread-deep";
/// A fixture's file: read, unless it is one of the stand-ins above.
fn fixture(text: &str) -> patchula_manager::Text {
    match text {
        UNREAD => patchula_manager::Text::Unread(patchula_manager::Unread::Failed),
        UNREAD_DEEP => patchula_manager::Text::Unread(patchula_manager::Unread::TooDeep),
        text => text.into(),
    }
}
/// The text of a file the test gave as read.
#[allow(dead_code)]
fn read<'a>(files: &'a patchula_manager::Files, path: &str) -> &'a str {
    files[path].read().expect("read in the test")
}
fn config() -> patchula_config::Config {
    patchula_config::load(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/renovate-migration.pkl"
    )))
    .unwrap()
}
#[test]
fn manifests_workspaces_aliases_overrides_and_lock_resolution() {
    let files=read_files([
        ("package.json".into(),r#"{"workspaces":["packages/*"],"dependencies":{"foo":"^1.0.0"},"devDependencies":{"alias":"npm:real@~2.0.0"},"peerDependencies":{"peer":"1.x"},"optionalDependencies":{"opt":"3.0.0"},"overrides":{"parent":{"foo":"4.0.0"}},"packageManager":"bun@1.2.3"}"#.into()),
        ("packages/a/package.json".into(),r#"{"dependencies":{"foo":"^1.0.0","local":"workspace:*"}}"#.into()),
        ("bun.lock".into(),r#"{// Bun JSONC
          "packages":{"foo":["foo@1.8.0", "", {}, "sha512-test"],"alias":["real@2.1.0", "", {}],},
        }"#.into()),
    ]);
    let scanner = Scanner::new(&config()).unwrap();
    assert!(scanner.needs("packages/a/package.json"));
    assert!(!scanner.needs("node_modules/foo/package.json"));
    let extraction = scanner.extract(&files).unwrap();
    assert_eq!(extraction.dependencies.len(), 7);
    let alias = extraction
        .dependencies
        .iter()
        .find(|d| d.name == "alias")
        .unwrap();
    assert_eq!(alias.package, "real");
    assert_eq!(alias.resolved.as_deref(), Some("2.1.0"));
    assert_eq!(alias.kind, DependencyKind::Development);
    for dep in &extraction.dependencies {
        let text = &read(&files, &dep.file);
        assert!(dep.location.start < dep.location.end);
        assert!(text[dep.location.start..dep.location.end].contains(&dep.current));
    }
    let workspace = extraction
        .dependencies
        .iter()
        .find(|d| d.file.starts_with("packages/"))
        .unwrap();
    assert_eq!(workspace.resolved.as_deref(), Some("1.8.0"));
}
#[test]
fn workflows_composites_pins_containers_and_local_refs() {
    let files = read_files([
        (
            ".github/workflows/test.yml".into(),
            r#"jobs:
  reusable:
    uses: org/repo/.github/workflows/build.yml@main
  build:
    container: node:22
    services:
      db:
        image: postgres:16
    steps:
      - uses: actions/checkout@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa # v4.2.0
      - uses: docker://alpine:3.20
      - uses: ./local
      - run: |
          echo 'uses: wrong/repo@v99'
"#
            .into(),
        ),
        (
            ".github/actions/local/action.yml".into(),
            "runs:\n  using: composite\n  steps:\n    - uses: org/action@v1\n".into(),
        ),
    ]);
    let deps = Scanner::new(&config())
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    assert_eq!(deps.len(), 6);
    assert!(!deps.iter().any(|d| d.package == "wrong/repo"));
    let pin = deps.iter().find(|d| d.name == "actions/checkout").unwrap();
    assert_eq!(pin.resolved.as_deref(), Some("v4.2.0"));
    assert_eq!(pin.current, "v4.2.0");
    assert_eq!(pin.digest.as_ref().unwrap().len(), 40);
    assert_eq!(
        deps.iter().find(|d| d.current == "main").unwrap().kind,
        DependencyKind::ReusableWorkflow
    );
}

#[test]
fn action_comment_digest_only_and_ref_models_keep_edit_format() {
    let text = "jobs:\n  a:\n    steps:\n      - uses: 'org/action/path@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' #  v1.2.3 trailing note\n      - uses: org/plain@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n      - uses: org/ref@main\n";
    let files = read_files([(".github/workflows/test.yml".into(), text.into())]);
    let deps = Scanner::new(&config())
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    assert_eq!(deps[0].current, "v1.2.3");
    assert_eq!(
        deps[0].digest.as_deref(),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    assert_eq!(
        patchula_manager::action_replacement(&deps[0], text, "v2.0.0", Some(&"c".repeat(40)))
            .unwrap(),
        format!(
            "'org/action/path@{}' #  v2.0.0 trailing note",
            "c".repeat(40)
        )
    );
    assert_eq!(deps[1].current, "b".repeat(40));
    assert!(deps[1].resolved.is_none());
    assert_eq!(deps[2].current, "main");
    assert!(deps[2].digest.is_none());
}

/// The first `@` ends an action's name, as the runner and gh-actions-lock
/// split a `uses:`: a branch named `release@2024` is the ref whole, and an
/// edit replaces all of it.
#[test]
fn an_action_ref_keeps_its_own_at_sign() {
    let text = "jobs:\n  a:\n    steps:\n      - uses: org/action/path@release@2024 # note\n";
    let files = read_files([(".github/workflows/test.yml".into(), text.into())]);
    let deps = Scanner::new(&config())
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0].package, "org/action");
    assert_eq!(deps[0].current, "release@2024");
    assert_eq!(
        patchula_manager::action_replacement(&deps[0], text, "release-2025", None).unwrap(),
        "org/action/path@release-2025 # note"
    );
}

/// An action in a subdirectory records its path, which names the monorepo
/// tags its releases may carry; a reusable workflow's path is a file and
/// names none. A pin's comment may write such a tag whole, and its edit
/// keeps the prefix.
#[test]
fn a_subdirectory_action_records_its_path_and_a_full_tag_comment() {
    let (sha, digest) = ("a".repeat(40), "c".repeat(40));
    let text = format!(
        "jobs:\n  a:\n    steps:\n      - uses: acme/shared/actions/deploy@{sha} # deploy/v0.3.1\n      - uses: acme/shared/actions/notify@{sha} # v1.3.1\n      - uses: acme/plain@{sha} # not/a tag\n      - uses: acme/shared/actions/lint@lint/v2.0.0\n  b:\n    uses: acme/shared/.github/workflows/build.yml@v1\n"
    );
    let files = read_files([(".github/workflows/test.yml".into(), text.clone())]);
    let deps = Scanner::new(&config())
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    let at = |path: &str| {
        deps.iter()
            .find(|d| text[d.location.start..d.location.end].starts_with(path))
            .unwrap()
    };
    let deploy = at("acme/shared/actions/deploy@");
    assert_eq!(deploy.package, "acme/shared");
    assert_eq!(deploy.subpath.as_deref(), Some("actions/deploy"));
    assert_eq!(deploy.resolved.as_deref(), Some("deploy/v0.3.1"));
    let notify = at("acme/shared/actions/notify@");
    assert_eq!(notify.subpath.as_deref(), Some("actions/notify"));
    assert_eq!(notify.resolved.as_deref(), Some("v1.3.1"));
    let plain = at("acme/plain@");
    assert!(plain.subpath.is_none());
    assert!(plain.resolved.is_none(), "{plain:?}");
    let workflow = deps
        .iter()
        .find(|d| d.kind == DependencyKind::ReusableWorkflow)
        .unwrap();
    assert!(workflow.subpath.is_none());
    assert_eq!(
        patchula_manager::action_replacement(deploy, &text, "deploy/v0.4.0", Some(&digest))
            .unwrap(),
        format!("acme/shared/actions/deploy@{digest} # deploy/v0.4.0")
    );
    assert_eq!(
        patchula_manager::action_replacement(notify, &text, "v1.3.2", Some(&digest)).unwrap(),
        format!("acme/shared/actions/notify@{digest} # v1.3.2")
    );
    // A ref spelled as a monorepo tag is pinned with it as the comment.
    let lint = at("acme/shared/actions/lint@");
    assert_eq!(
        patchula_manager::action_replacement(lint, &text, &lint.current, Some(&digest)).unwrap(),
        format!("acme/shared/actions/lint@{digest} # lint/v2.0.0")
    );
}

#[test]
fn hosted_runner_literals_preserve_families_and_skip_self_hosted_and_expressions() {
    let text = "jobs:\n  a:\n    runs-on: ubuntu-latest\n  b:\n    runs-on: [macos-15, windows-2025, ubuntu-24.04-arm]\n  c:\n    runs-on:\n      - macos-26-intel\n  d:\n    runs-on: [self-hosted, ubuntu-22.04]\n  e:\n    runs-on: ${{ matrix.os }}\n  f:\n    runs-on: custom-linux\n";
    let deps = Scanner::new(&config())
        .unwrap()
        .extract(&read_files([(
            ".github/workflows/test.yml".into(),
            text.into(),
        )]))
        .unwrap()
        .dependencies;
    assert_eq!(deps.len(), 5);
    assert!(deps.iter().all(|d| d.kind == DependencyKind::Runner));
    assert_eq!(deps[0].name, "ubuntu");
    assert_eq!(deps[0].current, "latest");
    assert!(deps[0].resolved.is_none());
    assert_eq!(deps[3].package, "ubuntu-arm");
    assert_eq!(deps[3].current, "24.04");
    assert_eq!(deps[4].package, "macos-intel");
    for dep in &deps {
        assert!(text[dep.location.start..dep.location.end].contains(&dep.current));
    }
}

#[test]
fn hosted_runner_locations_do_not_select_identical_self_hosted_labels_or_run_text() {
    let text = "'jobs': # workflows\n  own:\n    runs-on: [self-hosted, ubuntu-22.04]\n  hosted: # GitHub hosted job\n    steps:\n      - run: echo ubuntu-22.04\n    \"runs-on\": ubuntu-22.04\n";
    let deps = Scanner::new(&config())
        .unwrap()
        .extract(&read_files([(
            ".github/workflows/test.yml".into(),
            text.into(),
        )]))
        .unwrap()
        .dependencies;
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0].location.start, text.rfind("ubuntu-22.04").unwrap());
    assert_eq!(
        patchula_manager::runner_replacement(&deps[0], text, "24.04").unwrap(),
        "ubuntu-24.04"
    );
}
#[test]
fn mise_forms_and_custom_capture_locations() {
    let files=read_files([("mise.toml".into(),"[tools]\nbun = \"1.2.3\"\nnode = [\"20\", \"22\"]\n\"github:org/tool\" = { version = \"v2.0.0\", os = [\"linux\"] }\n".into()),(".tool-versions".into(),"bun 1.2.3 1.3.0 # comment\n".into()),("infra/versions.ts".into(),"// renovate: datasource=npm depName=renovate\nexport const RENOVATE_VERSION = \"44.0.0\";\n".into())]);
    let deps = Scanner::new(&config())
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    assert_eq!(deps.len(), 7);
    assert!(deps.iter().any(|d| d.manager == Manager::Regex));
    for dep in &deps {
        assert!(
            read(&files, &dep.file)[dep.location.start..dep.location.end].contains(&dep.current)
        );
    }
}

#[test]
fn npm_is_strict_json_and_bun_lock_is_jsonc() {
    let scanner = Scanner::new(&config()).unwrap();
    for text in [
        "{'dependencies':{'a':'1.0.0'}}",
        "{\"dependencies\":{\"a\":\"1.0.0\",}}",
        "{\"dependencies\":{\"a\":\"1.0.0\" \"b\":\"2.0.0\"}}",
    ] {
        let extraction = scanner
            .extract(&read_files([("package.json".into(), text.into())]))
            .unwrap();
        assert!(extraction.dependencies.is_empty());
        assert!(
            extraction.warnings[0]
                .message
                .starts_with("package.json: skipped:")
        );
        assert_eq!(
            extraction.warnings[0].scope,
            patchula_report::Scope::File {
                path: "package.json".into()
            }
        );
    }
}
/// A file that does not parse, such as an ERB-templated YAML config, is
/// skipped with a warning while the rest of the repository is extracted.
/// Kubernetes and Flux select every YAML file, but take nothing from a
/// YAML lockfile, and a workflow the YAML family and GitHub Actions both
/// read extracts the same through their shared parse.
#[test]
fn yaml_managers_share_a_parse_and_leave_lockfiles_alone() {
    let defaults = patchula_config::load_files(
        "/repo/patchula.pkl",
        std::collections::BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"".into(),
        )]),
    )
    .unwrap();
    let scanner = Scanner::new(&defaults).unwrap();
    let pod = "kind: Pod\nspec:\n  containers:\n    - name: app\n      image: nginx:1.27.0\n";
    let files = read_files([
        (
            ".github/workflows/ci.yml".into(),
            "on: push\njobs:\n  build:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@v4\n".into(),
        ),
        ("deploy/pod.yaml".into(), pod.into()),
        ("pnpm-lock.yaml".into(), format!("lockfileVersion: '9.0'\n{pod}")),
        ("aube-lock.yaml".into(), format!("lockfileVersion: '9.0'\n{pod}")),
    ]);
    assert!(scanner.needs("pnpm-lock.yaml"));
    let extraction = scanner.extract(&files).unwrap();
    assert!(extraction.warnings.is_empty(), "{:?}", extraction.warnings);
    let mut found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| (d.manager, d.file.as_str(), d.name.as_str(), d.location.line))
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            (
                Manager::GithubActions,
                ".github/workflows/ci.yml",
                "actions/checkout",
                6
            ),
            (
                Manager::GithubActions,
                ".github/workflows/ci.yml",
                "ubuntu",
                4
            ),
            (Manager::Kubernetes, "deploy/pod.yaml", "nginx", 5),
        ]
    );
}

/// A Compose service with `build` tags its own build with `image`, so that
/// name is skipped, whichever form `build` takes; a service without one, or
/// with an empty one, is looked up.
#[test]
fn compose_services_that_build_their_image_are_skipped() {
    let defaults = patchula_config::load_files(
        "/repo/patchula.pkl",
        std::collections::BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"".into(),
        )]),
    )
    .unwrap();
    let scanner = Scanner::new(&defaults).unwrap();
    let compose = "services:
  app:
    build: .
    image: sail-8.5/app
  proxy:
    build:
      context: ./proxy
      dockerfile: Dockerfile
    image: grafana-proxy:dev
  inline:
    build:
      dockerfile_inline: FROM scratch
    image: example/inline:1.0
  empty:
    build: \"\"
    image: redis:7.4.0
  db:
    image: postgres:16.4
";
    let files = read_files([("compose.yml".into(), compose.into())]);
    let extraction = scanner.extract(&files).unwrap();
    let mut found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    found.sort();
    assert_eq!(found, ["postgres", "redis"]);
    let mut skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.manager, s.file.as_str(), s.line, s.value.as_str()))
        .collect();
    skipped.sort();
    assert_eq!(
        skipped,
        [
            (Manager::Compose, "compose.yml", Some(4), "sail-8.5/app"),
            (
                Manager::Compose,
                "compose.yml",
                Some(9),
                "grafana-proxy:dev"
            ),
            (
                Manager::Compose,
                "compose.yml",
                Some(13),
                "example/inline:1.0"
            ),
        ]
    );
}

#[test]
fn unparseable_files_are_skipped_with_a_warning() {
    let defaults = patchula_config::load_files(
        "/repo/patchula.pkl",
        std::collections::BTreeMap::from([(
            "/repo/patchula.pkl".into(),
            "amends \"PatchulaConfig.pkl\"".into(),
        )]),
    )
    .unwrap();
    let scanner = Scanner::new(&defaults).unwrap();
    let files = read_files([
        (
            "config/email.yml".into(),
            "production:\n  smtp:\n    tls: <%= ENV.fetch('SMTP_TLS', false) == 'true' ? true : nil %>\n".into(),
        ),
        ("compose.yml".into(), "services:\n  db:\n    image: postgres:16.4\n".into()),
    ]);
    let extraction = scanner.extract(&files).unwrap();
    assert_eq!(
        extraction.dependencies.len(),
        1,
        "{:?}",
        extraction.dependencies
    );
    assert_eq!(extraction.dependencies[0].file, "compose.yml");
    assert_eq!(extraction.warnings.len(), 1, "{:?}", extraction.warnings);
    assert!(
        extraction.warnings[0]
            .message
            .starts_with("config/email.yml: skipped:")
    );
    // It leaves its own directory uncertain, nothing more.
    assert_eq!(
        extraction.warnings[0].scope,
        patchula_report::Scope::File {
            path: "config/email.yml".into()
        }
    );
    // Once a Flux release resolves its chart through a `HelmRepository`,
    // which any YAML file may hold, it leaves the whole repository
    // uncertain: the release's chart would drop out with no warning.
    let mut files = files;
    files.insert(
        "apps/release.yaml".into(),
        "apiVersion: helm.toolkit.fluxcd.io/v2\nkind: HelmRelease\nmetadata:\n  name: app\nspec:\n  chart:\n    spec:\n      chart: app\n      version: 1.0.0\n      sourceRef:\n        kind: HelmRepository\n        name: charts\n".into(),
    );
    let extraction = scanner.extract(&files).unwrap();
    assert_eq!(
        extraction.warnings[0].scope,
        patchula_report::Scope::Repository,
        "{:?}",
        extraction.warnings
    );
}
/// A Flux release resolves its chart through a `HelmRepository` in any
/// file, in any order, even one whose kind a double-quoted scalar spells
/// with an escape.
#[test]
fn a_flux_release_resolves_a_repository_whose_kind_is_escaped() {
    let mut config = config();
    config.managers = vec![Manager::Flux];
    let scanner = Scanner::new(&config).unwrap();
    let files = read_files([
        (
            "a/release.yaml".into(),
            "apiVersion: helm.toolkit.fluxcd.io/v2\nkind: HelmRelease\nmetadata:\n  name: app\n  namespace: demo\nspec:\n  chart:\n    spec:\n      chart: podinfo\n      version: 6.7.1\n      sourceRef:\n        kind: HelmRepository\n        name: charts\n".into(),
        ),
        (
            "b/source.yaml".into(),
            "apiVersion: source.toolkit.fluxcd.io/v1\nkind: \"Helm\\x52epository\"\nmetadata:\n  name: charts\n  namespace: demo\nspec:\n  url: https://stefanprodan.github.io/podinfo\n".into(),
        ),
    ]);
    let extraction = scanner.extract(&files).unwrap();
    assert!(extraction.warnings.is_empty(), "{:?}", extraction.warnings);
    let charts: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| (d.file.as_str(), d.name.as_str(), d.current.as_str()))
        .collect();
    assert_eq!(charts, [("a/release.yaml", "podinfo", "6.7.1")]);
    assert!(
        extraction.dependencies[0]
            .package
            .contains("stefanprodan.github.io/podinfo"),
        "{:?}",
        extraction.dependencies[0]
    );
}
#[test]
fn catalogs_and_node_version_files_are_npm_dependencies() {
    let mut config = config();
    config.managers = vec![Manager::Npm];
    let scanner = Scanner::new(&config).unwrap();
    for path in [
        "pnpm-workspace.yaml",
        ".yarnrc.yml",
        ".nvmrc",
        "web/.node-version",
    ] {
        assert!(scanner.needs(path), "{path}");
    }
    let files = read_files([
        (
            "pnpm-workspace.yaml".into(),
            "packages: [packages/*]\ncatalog:\n  zod: 3.23.8\n  local: link:../x\ncatalogs:\n  legacy:\n    hono: 4.6.0\n".into(),
        ),
        (".nvmrc".into(), "lts/iron\n".into()),
        ("web/.node-version".into(), "v22.1.0\n".into()),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let names: Vec<_> = deps
        .iter()
        .map(|d| (d.file.as_str(), d.name.as_str(), d.current.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            ("pnpm-workspace.yaml", "zod", "3.23.8"),
            ("pnpm-workspace.yaml", "hono", "4.6.0"),
            ("web/.node-version", "node", "22.1.0"),
        ],
        "aliases like lts/iron and local links are not registry versions"
    );
    let node = deps.iter().find(|d| d.name == "node").unwrap();
    assert_eq!(node.kind, DependencyKind::Toolchain);
    assert_eq!(node.resolved.as_deref(), Some("22.1.0"));
}
/// Specifiers in a local protocol — a portal, a patch, a link, an exec —
/// name no registry version, in manifests and catalogs alike; `npm:` still
/// aliases one.
#[test]
fn only_registry_specifiers_are_registry_versions() {
    let mut config = config();
    config.managers = vec![Manager::Npm];
    let scanner = Scanner::new(&config).unwrap();
    let files = read_files([
        (
            "package.json".into(),
            r#"{"dependencies":{
                "portal-dep":"portal:../local",
                "patch-dep":"patch:real@npm:1.0.0#./fixes/dep.patch",
                "exec-dep":"exec:./script.sh",
                "linked":"link:../x",
                "gitlab-dep":"gitlab:acme/foo",
                "bitbucket-dep":"bitbucket:acme/foo#v1",
                "gist-dep":"gist:11081aaa281",
                "hub-dep":"github:acme/foo",
                "git-dep":"git+ssh://git@example.com/acme/foo.git",
                "shorthand":"acme/foo",
                "shorthand-ref":"acme/foo#semver:^1.0",
                "home":"~/src/foo",
                "tarball":"foo-1.0.0.tgz",
                "url":"https://example.com/foo.tgz",
                "unknown":"jsr:@std/path@1",
                "bare-alias":"npm:@scope/real",
                "aliased":"npm:real@^2.0.0",
                "tilde":"~1.2.3",
                "tag":"latest",
                "plain":"^1.2.3"
            }}"#
            .into(),
        ),
        (
            "pnpm-workspace.yaml".into(),
            "catalog:\n  portaldep: \"portal:../x\"\n  patchdep: \"patch:a@1.0.0#./p.patch\"\n  realdep: 1.2.3\n".into(),
        ),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let names: Vec<_> = deps
        .iter()
        .map(|d| (d.file.as_str(), d.name.as_str(), d.current.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            ("package.json", "aliased", "^2.0.0"),
            ("package.json", "tilde", "~1.2.3"),
            ("package.json", "tag", "latest"),
            ("package.json", "plain", "^1.2.3"),
            ("pnpm-workspace.yaml", "realdep", "1.2.3"),
        ]
    );
}
#[test]
fn pyproject_tables_lock_resolutions_and_python_version() {
    let mut config = config();
    config.managers = vec![Manager::Pyproject];
    let scanner = Scanner::new(&config).unwrap();
    for path in [
        "pyproject.toml",
        "uv.lock",
        "poetry.lock",
        "svc/.python-version",
    ] {
        assert!(scanner.needs(path), "{path}");
    }
    let pyproject = r#"[project]
name = "demo"
dependencies = [
  "httpx>=0.27.0",
  "Pydantic_Core[email] (==2.8.0) ; python_version >= '3.12'",
  "local @ file:///tmp/x",
  "anyio",
  "escaped\u0020>=1",
]
[project.optional-dependencies]
cli = ['click~=8.1.0']
[dependency-groups]
dev = ["pytest>=8.0", {include-group = "lint"}]
lint = ["ruff==0.6.0"]
[tool.uv]
constraint-dependencies = ["idna<4"]
[tool.poetry.dependencies]
python = "^3.12"
rich = "^13.7"
attrs = { version = "~23.2", extras = ["x"] }
gitdep = { git = "https://example.test/x.git" }
any = "*"
[tool.poetry.group.test.dependencies]
coverage = "7.6.0"
"#;
    let lock = "version = 1\n[[package]]\nname = \"httpx\"\nversion = \"0.27.2\"\n[[package]]\nname = \"pydantic-core\"\nversion = \"2.8.0\"\n";
    let files = read_files([
        ("pyproject.toml".into(), pyproject.into()),
        ("uv.lock".into(), lock.into()),
        ("svc/.python-version".into(), "3.12.4\n".into()),
        ("web/.python-version".into(), "pypy3.10\n".into()),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let got: Vec<_> = deps
        .iter()
        .map(|d| {
            (
                d.package.as_str(),
                d.current.as_str(),
                d.resolved.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("httpx", ">=0.27.0", Some("0.27.2")),
            ("pydantic-core", "==2.8.0", Some("2.8.0")),
            ("click", "~=8.1.0", None),
            ("pytest", ">=8.0", None),
            ("ruff", "==0.6.0", None),
            ("idna", "<4", None),
            ("rich", "^13.7", None),
            ("attrs", "~23.2", None),
            ("coverage", "7.6.0", None),
            ("python", "3.12.4", Some("3.12.4")),
        ]
    );
    for dep in &deps {
        let text = &read(&files, &dep.file);
        let slice = &text[dep.location.start..dep.location.end];
        // Poetry constraints are whole TOML strings; PEP 508 locations are the
        // specifier inside a string.
        if dep.location.pointer.starts_with("/tool/poetry/") {
            assert_eq!(slice.trim_matches(['"', '\'']), dep.current, "{}", dep.name);
        } else {
            assert_eq!(slice, dep.current, "{}", dep.name);
        }
    }
    let poetry = deps.iter().find(|d| d.name == "rich").unwrap();
    assert_eq!(poetry.scheme, patchula_words::Scheme::Poetry);
    let groups = deps.iter().find(|d| d.name == "ruff").unwrap();
    assert_eq!(groups.kind, DependencyKind::Development);
}
#[test]
fn pre_commit_revs_use_github_or_forge_tags() {
    let mut config = config();
    config.managers = vec![Manager::PreCommit];
    let scanner = Scanner::new(&config).unwrap();
    assert!(scanner.needs(".pre-commit-config.yaml"));
    let text = r#"repos:
  - repo: https://github.com/pre-commit/pre-commit-hooks
    rev: v5.0.0
    hooks: [{id: trailing-whitespace}]
  - repo: https://gitlab.com/grp/sub/hooks.git
    rev: "1.2.0"
  - repo: https://codeberg.org/owner/hooks
    rev: v0.3
  - repo: https://github.com/frozen/hooks
    rev: 0123456789abcdef0123456789abcdef01234567
  - repo: https://git.example.com/a/b
    rev: v1.0.0
  - repo: local
    hooks: [{id: mine}]
"#;
    let files = read_files([(".pre-commit-config.yaml".into(), text.into())]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let got: Vec<_> = deps
        .iter()
        .map(|d| (d.source, d.package.as_str(), d.current.as_str()))
        .collect();
    use patchula_words::Source;
    assert_eq!(
        got,
        [
            (Source::GithubTags, "pre-commit/pre-commit-hooks", "v5.0.0"),
            (Source::ForgeTags, "gitlab.com/grp/sub/hooks", "1.2.0"),
            (Source::ForgeTags, "codeberg.org/owner/hooks", "v0.3"),
        ]
    );
    for dep in &deps {
        let slice = &text[dep.location.start..dep.location.end];
        assert_eq!(slice.trim_matches('"'), dep.current);
    }
}
/// A chart of `apiVersion: v1` lists its dependencies in
/// `requirements.yaml`, which is a chart's only beside its `Chart.yaml`.
#[test]
fn helm_requirements_beside_a_chart() {
    let mut config = config();
    config.managers = vec![Manager::Helm];
    let scanner = Scanner::new(&config).unwrap();
    assert!(scanner.needs("chart/requirements.yaml"));
    let requirements = "dependencies:\n  - name: redis\n    version: 1.2.3\n    repository: https://charts.example.test/stable\n";
    let files = read_files([
        (
            "chart/Chart.yaml".into(),
            "apiVersion: v1\nname: app\nversion: 0.1.0\n".into(),
        ),
        ("chart/requirements.yaml".into(), requirements.into()),
        ("ansible/requirements.yaml".into(), requirements.into()),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let got: Vec<_> = deps
        .iter()
        .map(|d| (d.file.as_str(), d.package.as_str(), d.current.as_str()))
        .collect();
    assert_eq!(
        got,
        [(
            "chart/requirements.yaml",
            "https://charts.example.test/stable|redis",
            "1.2.3"
        )]
    );
    let dep = &deps[0];
    assert_eq!(&requirements[dep.location.start..dep.location.end], "1.2.3");
}
#[test]
fn toolchain_files_charts_and_devcontainers() {
    let mut config = config();
    config.managers = vec![
        Manager::Cargo,
        Manager::Terraform,
        Manager::Helm,
        Manager::Devcontainer,
    ];
    let scanner = Scanner::new(&config).unwrap();
    let files = read_files([
        ("rust-toolchain.toml".into(), "[toolchain]\nchannel = \"1.82.0\"\ncomponents = [\"clippy\"]\n".into()),
        ("tools/rust-toolchain".into(), "nightly-2026-01-01\n".into()),
        (".terraform-version".into(), "v1.14.7\n".into()),
        ("infra/.terraform-version".into(), "latest\n".into()),
        (
            "chart/Chart.yaml".into(),
            "apiVersion: v2\nname: app\ndependencies:\n  - name: redis\n    version: \"^20.0.0\"\n    repository: https://charts.bitnami.com/bitnami\n  - name: pg\n    version: 1.2.3\n    repository: oci://registry-1.docker.io/bitnamicharts/\n  - name: local\n    version: 0.1.0\n    repository: file://../local\n".into(),
        ),
        (
            ".devcontainer/devcontainer.json".into(),
            "{\n  // comment\n  \"image\": \"mcr.microsoft.com/devcontainers/base:1.2-bookworm\",\n  \"features\": {\n    \"ghcr.io/devcontainers/features/node:1\": {\"version\": \"22\"},\n    \"./local-feature\": {},\n  },\n}\n".into(),
        ),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let got: Vec<_> = deps
        .iter()
        .map(|d| (d.file.as_str(), d.package.as_str(), d.current.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            (
                ".devcontainer/devcontainer.json",
                "mcr.microsoft.com/devcontainers/base",
                "1.2-bookworm"
            ),
            (
                ".devcontainer/devcontainer.json",
                "ghcr.io/devcontainers/features/node",
                "1"
            ),
            (".terraform-version", "terraform", "1.14.7"),
            (
                "chart/Chart.yaml",
                "https://charts.bitnami.com/bitnami|redis",
                "^20.0.0"
            ),
            (
                "chart/Chart.yaml",
                "registry-1.docker.io/bitnamicharts/pg",
                "1.2.3"
            ),
            ("rust-toolchain.toml", "rust", "1.82.0"),
        ]
    );
    for dep in &deps {
        let slice = &read(&files, &dep.file)[dep.location.start..dep.location.end];
        assert!(
            slice.trim_matches('"') == dep.current || slice.ends_with(&format!(":{}", dep.current)),
            "{} {slice:?}",
            dep.name
        );
    }
}
#[test]
fn maven_poms_and_gradle_catalogs_scripts_and_wrappers() {
    let mut config = config();
    config.managers = vec![Manager::Maven, Manager::Gradle];
    let scanner = Scanner::new(&config).unwrap();
    let pom = r#"<?xml version="1.0"?>
<project>
  <parent><groupId>org.springframework.boot</groupId><artifactId>spring-boot-starter-parent</artifactId><version>3.3.0</version></parent>
  <properties>
    <jackson.version>2.17.0</jackson.version>
  </properties>
  <!-- <dependency><groupId>x</groupId><artifactId>y</artifactId><version>9</version></dependency> -->
  <dependencies>
    <dependency>
      <groupId>com.fasterxml.jackson.core</groupId>
      <artifactId>jackson-databind</artifactId>
      <version>${jackson.version}</version>
      <exclusions><exclusion><groupId>a</groupId><artifactId>b</artifactId></exclusion></exclusions>
    </dependency>
    <dependency>
      <groupId>com.fasterxml.jackson.core</groupId>
      <artifactId>jackson-core</artifactId>
      <version>${jackson.version}</version>
    </dependency>
    <dependency><groupId>com.google.guava</groupId><artifactId>guava</artifactId><version> 33.4.8-jre </version></dependency>
    <dependency><groupId>org.slf4j</groupId><artifactId>slf4j-api</artifactId></dependency>
  </dependencies>
  <build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><version>3.13.0</version></plugin></plugins></build>
</project>
"#;
    let catalog = r#"[versions]
kotlin = "2.0.0"
agp = "8.5.0"
[libraries]
core = { module = "androidx.core:core-ktx", version = "1.13.1" }
okhttp = "com.squareup.okhttp3:okhttp:4.12.0"
stdlib = { group = "org.jetbrains.kotlin", name = "kotlin-stdlib", version.ref = "kotlin" }
reflect = { module = "org.jetbrains.kotlin:kotlin-reflect", version.ref = "kotlin" }
dynamic = "com.example:dyn:1.+"
[plugins]
android = { id = "com.android.application", version.ref = "agp" }
"#;
    let script = "plugins {\n    id(\"org.jetbrains.kotlin.jvm\") version \"2.0.0\"\n}\ndependencies {\n    implementation(\"io.ktor:ktor-client-core:2.3.12\")\n    implementation(\"x:y:$v\")\n}\n";
    let files = read_files([
        ("pom.xml".into(), pom.into()),
        ("gradle/libs.versions.toml".into(), catalog.into()),
        ("app/build.gradle.kts".into(), script.into()),
        (
            "gradle/wrapper/gradle-wrapper.properties".into(),
            "distributionUrl=https\\://services.gradle.org/distributions/gradle-8.10-bin.zip\n"
                .into(),
        ),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let got: Vec<_> = deps
        .iter()
        .map(|d| (d.file.as_str(), d.package.as_str(), d.current.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("app/build.gradle.kts", "io.ktor:ktor-client-core", "2.3.12"),
            (
                "app/build.gradle.kts",
                "https://plugins.gradle.org/m2|org.jetbrains.kotlin.jvm:org.jetbrains.kotlin.jvm.gradle.plugin",
                "2.0.0"
            ),
            (
                "gradle/libs.versions.toml",
                "androidx.core:core-ktx",
                "1.13.1"
            ),
            (
                "gradle/libs.versions.toml",
                "com.squareup.okhttp3:okhttp",
                "4.12.0"
            ),
            (
                "gradle/libs.versions.toml",
                "org.jetbrains.kotlin:kotlin-stdlib",
                "2.0.0"
            ),
            (
                "gradle/libs.versions.toml",
                "https://plugins.gradle.org/m2|com.android.application:com.android.application.gradle.plugin",
                "8.5.0"
            ),
            ("gradle/wrapper/gradle-wrapper.properties", "gradle", "8.10"),
            (
                "pom.xml",
                "org.springframework.boot:spring-boot-starter-parent",
                "3.3.0"
            ),
            (
                "pom.xml",
                "com.fasterxml.jackson.core:jackson-databind",
                "2.17.0"
            ),
            ("pom.xml", "com.google.guava:guava", "33.4.8-jre"),
            (
                "pom.xml",
                "org.apache.maven.plugins:maven-compiler-plugin",
                "3.13.0"
            ),
        ]
    );
    for dep in &deps {
        assert_eq!(
            &read(&files, &dep.file)[dep.location.start..dep.location.end],
            dep.current,
            "{}",
            dep.name
        );
    }
    // A pinned checksum is refreshed by the lockfile runner, not skipped.
    let pinned = read_files([(
        "gradle/wrapper/gradle-wrapper.properties".into(),
        "distributionSha256Sum=abc\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-8.10-bin.zip\n".into(),
    )]);
    assert_eq!(scanner.extract(&pinned).unwrap().dependencies.len(), 1);
}
#[test]
fn nuget_projects_central_versions_tools_and_sdk() {
    let mut config = config();
    config.managers = vec![Manager::Nuget];
    let scanner = Scanner::new(&config).unwrap();
    let project = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup>
    <PackageReference Include="Newtonsoft.Json" Version="13.0.3" />
    <PackageReference Include="Serilog">
      <Version>4.0.0</Version>
    </PackageReference>
    <PackageReference Include="FromProperty" Version="$(Shared)" />
    <PackageReference Include="Floating" Version="1.*" />
    <!-- <PackageReference Include="Commented" Version="1.0.0" /> -->
  </ItemGroup>
</Project>
"#;
    let files = read_files([
        ("src/App/App.csproj".into(), project.into()),
        (
            "Directory.Packages.props".into(),
            "<Project><ItemGroup><PackageVersion Include=\"xunit\" Version=\"[2.9.0,3.0)\" /></ItemGroup></Project>".into(),
        ),
        (".config/dotnet-tools.json".into(), "{\"version\":1,\"tools\":{\"dotnet-ef\":{\"version\":\"9.0.0\",\"commands\":[\"dotnet-ef\"]}}}".into()),
        ("global.json".into(), "{\n  \"sdk\": { \"version\": \"9.0.100\", \"rollForward\": \"latestFeature\" }\n}\n".into()),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let got: Vec<_> = deps
        .iter()
        .map(|d| (d.file.as_str(), d.name.as_str(), d.current.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            (".config/dotnet-tools.json", "dotnet-ef", "9.0.0"),
            ("Directory.Packages.props", "xunit", "[2.9.0,3.0)"),
            ("global.json", "dotnet-sdk", "9.0.100"),
            ("src/App/App.csproj", "Newtonsoft.Json", "13.0.3"),
            ("src/App/App.csproj", "Serilog", "4.0.0"),
        ]
    );
    for dep in &deps {
        assert_eq!(
            &read(&files, &dep.file)[dep.location.start..dep.location.end],
            dep.current,
            "{}",
            dep.name
        );
    }
}
#[test]
fn bundler_gems_lock_resolutions_and_ruby_pins() {
    let mut config = config();
    config.managers = vec![Manager::Bundler];
    let scanner = Scanner::new(&config).unwrap();
    let gemfile = r#"source "https://rubygems.org"
ruby "3.3.4"
gem "rails", "~> 7.1.0"
gem 'puma', '>= 6.0'
gem "pg", ">= 1.1", "< 2.0"
gem "mine", git: "https://example.test/mine.git"
gem "local", "1.0", path: "../local"
# gem "commented", "1.0"
group :test do
  gem "rspec-rails", "6.1.3"
end
"#;
    let lock = "GEM\n  remote: https://rubygems.org/\n  specs:\n    rails (7.1.3.4)\n      actionpack (= 7.1.3.4)\n    puma (6.4.2)\n    nokogiri (1.16.6-x86_64-linux)\n\nPLATFORMS\n  ruby\n";
    let files = read_files([
        ("Gemfile".into(), gemfile.into()),
        ("Gemfile.lock".into(), lock.into()),
        ("api/.ruby-version".into(), "ruby-3.3.4\n".into()),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let got: Vec<_> = deps
        .iter()
        .map(|d| {
            (
                d.file.as_str(),
                d.name.as_str(),
                d.current.as_str(),
                d.resolved.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("Gemfile", "rails", "~> 7.1.0", Some("7.1.3.4")),
            ("Gemfile", "puma", ">= 6.0", Some("6.4.2")),
            ("Gemfile", "rspec-rails", "6.1.3", None),
            ("Gemfile", "ruby", "3.3.4", Some("3.3.4")),
            ("api/.ruby-version", "ruby", "3.3.4", Some("3.3.4")),
        ]
    );
    for dep in &deps {
        assert_eq!(
            &read(&files, &dep.file)[dep.location.start..dep.location.end],
            dep.current,
            "{}",
            dep.name
        );
    }
}
#[test]
fn composer_requirements_and_lock_resolutions() {
    let mut config = config();
    config.managers = vec![Manager::Composer];
    let scanner = Scanner::new(&config).unwrap();
    let manifest = r#"{
    "require": {
        "php": "^8.2",
        "ext-json": "*",
        "composer-runtime-api": "^2.2",
        "laravel/framework": "^11.9",
        "Guzzlehttp/Guzzle": "~7.8.1",
        "acme/branch": "dev-main",
        "acme/any": "*"
    },
    "require-dev": {
        "phpunit/phpunit": "11.2.5"
    }
}
"#;
    let lock = r#"{"packages": [{"name": "laravel/framework", "version": "v11.14.0", "notification-url": "https://packagist.org/downloads/"}, {"name": "guzzlehttp/guzzle", "version": "7.8.1", "notification-url": "https://packagist.org/downloads/"}], "packages-dev": [{"name": "phpunit/phpunit", "version": "11.2.5", "notification-url": "https://packagist.org/downloads/"}]}"#;
    let files = read_files([
        ("composer.json".into(), manifest.into()),
        ("composer.lock".into(), lock.into()),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let got: Vec<_> = deps
        .iter()
        .map(|d| {
            (
                d.package.as_str(),
                d.current.as_str(),
                d.resolved.as_deref(),
                d.kind,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (
                "laravel/framework",
                "^11.9",
                Some("v11.14.0"),
                DependencyKind::Production
            ),
            (
                "guzzlehttp/guzzle",
                "~7.8.1",
                Some("7.8.1"),
                DependencyKind::Production
            ),
            (
                "phpunit/phpunit",
                "11.2.5",
                Some("11.2.5"),
                DependencyKind::Development
            ),
        ]
    );
    for dep in &deps {
        assert_eq!(&manifest[dep.location.start..dep.location.end], dep.current);
    }
}
/// Versions held in variables are found through their references and edited
/// at their single definition: ext blocks, def/val locals, extra properties,
/// map literals, indexed maps and gradle.properties.
#[test]
fn gradle_variables_resolve_to_their_definitions() {
    let mut config = config();
    config.managers = vec![Manager::Gradle];
    let scanner = Scanner::new(&config).unwrap();
    let root = r#"plugins {
  id 'org.owasp.dependencycheck' version '12.2.2'
  id "io.swagger.core.v3.swagger-gradle-plugin" version "${swaggerVersion}"
}
version = '4.5.0-SNAPSHOT'
ext {
    junitVersion = "4.13.2"
    guavaVersion = '33.7.2-jre'
}
def okioVersion = "3.9.0"
ext.set('slf4jVersion', '2.0.13')
// implementation "com.example:commented:$junitVersion"
/* implementation "com.example:block:1.0.0" */
dependencies {
    implementation "junit:junit:$junitVersion"
    implementation "com.google.guava:guava:${guavaVersion}"
    implementation "com.squareup.okio:okio:$okioVersion"
    implementation group: 'org.slf4j', name: 'slf4j-api', version: slf4jVersion
    implementation group: 'org.slf4j', name: 'slf4j-simple', version: '2.0.12'
    implementation "org.apache.kafka:kafka-clients:$version"
    implementation "io.swagger.core.v3:swagger-jaxrs2-jakarta:$swaggerVersion"
    implementation "com.example:twice:$twiceVersion"
    testImplementation "org.apache.kafka:kafka-streams:$versions.kafka_28"
    testImplementation "org.apache.kafka:kafka-streams:$versions.kafka_30"
    implementation "2020-07-01T12:34:56Z"
}
"#;
    let versions = r#"ext {
  versions = [:]
  libs = [:]
}
versions += [
  jackson: "2.15.0",
  checkstyle: project.hasProperty('checkstyleVersion') ? checkstyleVersion : "12.3.1",
  "jetty": '12.0.10',
  kafka_28: "2.8.2",
  kafka_30: "3.0.2",
]
versions["scala"] = "2.13.18"
libs += [
  jacksonDatabind: "com.fasterxml.jackson.core:jackson-databind:$versions.jackson",
  jacksonCore: "com.fasterxml.jackson.core:jackson-core:$versions.jackson",
  jetty: "org.eclipse.jetty:jetty-server:${versions.jetty}",
  scala: "org.scala-lang:scala-library:$versions.scala",
]
"#;
    let kotlin = r#"val ktorVersion = "2.3.12"
val twiceVersion = "1.0.0"
extra["coroutines"] = "1.8.1"
dependencies {
    implementation("io.ktor:ktor-client-core:$ktorVersion")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:${coroutines}")
    implementation("com.example:dotted:$ktorVersion.extra")
}
"#;
    let files = read_files([
        ("build.gradle".into(), root.into()),
        ("gradle/dependencies.gradle".into(), versions.into()),
        ("app/build.gradle.kts".into(), kotlin.into()),
        (
            "app/src/test/resources/fixture.gradle".into(),
            "dependencies { implementation 'com.example:fixture:1.0.0' }\n".into(),
        ),
        (
            "buildSrc/src/main/groovy/conventions.gradle".into(),
            "dependencies { implementation 'com.example:convention:2.0.0' }\n".into(),
        ),
        (
            "gradle.properties".into(),
            "org.gradle.jvmargs=-Xmx4g\nswaggerVersion=2.2.55\ntwiceVersion=1.0.0\n".into(),
        ),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let mut got: Vec<_> = deps
        .iter()
        .map(|d| (d.file.as_str(), d.name.as_str(), d.current.as_str()))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            ("app/build.gradle.kts", "io.ktor:ktor-client-core", "2.3.12"),
            (
                "app/build.gradle.kts",
                "org.jetbrains.kotlinx:kotlinx-coroutines-core",
                "1.8.1"
            ),
            ("build.gradle", "com.google.guava:guava", "33.7.2-jre"),
            ("build.gradle", "com.squareup.okio:okio", "3.9.0"),
            ("build.gradle", "junit:junit", "4.13.2"),
            (
                "build.gradle",
                "org.owasp.dependencycheck:org.owasp.dependencycheck.gradle.plugin",
                "12.2.2"
            ),
            ("build.gradle", "org.slf4j:slf4j-api", "2.0.13"),
            ("build.gradle", "org.slf4j:slf4j-simple", "2.0.12"),
            (
                "buildSrc/src/main/groovy/conventions.gradle",
                "com.example:convention",
                "2.0.0"
            ),
            (
                "gradle.properties",
                "io.swagger.core.v3.swagger-gradle-plugin:io.swagger.core.v3.swagger-gradle-plugin.gradle.plugin",
                "2.2.55"
            ),
            (
                "gradle/dependencies.gradle",
                "com.fasterxml.jackson.core:jackson-databind",
                "2.15.0"
            ),
            (
                "gradle/dependencies.gradle",
                "org.eclipse.jetty:jetty-server",
                "12.0.10"
            ),
            (
                "gradle/dependencies.gradle",
                "org.scala-lang:scala-library",
                "2.13.18"
            ),
        ]
    );
    for dep in &deps {
        assert_eq!(
            &read(&files, &dep.file)[dep.location.start..dep.location.end],
            dep.current,
            "{}",
            dep.name
        );
    }
}

#[test]
fn lockfile_only_registry_packages_are_listed_apart_from_dependencies() {
    let files = read_files([
        (
            "package.json".into(),
            r#"{"dependencies":{"foo":"^1.0.0"}}"#.into(),
        ),
        (
            "package-lock.json".into(),
            r#"{"lockfileVersion":3,"packages":{
                "":{"dependencies":{"foo":"^1.0.0"}},
                "node_modules/foo":{"version":"1.2.0","resolved":"https://registry.npmjs.org/foo/-/foo-1.2.0.tgz"},
                "node_modules/foo/node_modules/bar":{"version":"2.0.0","resolved":"https://registry.npmjs.org/bar/-/bar-2.0.0.tgz"},
                "node_modules/linked":{"resolved":"packages/linked","link":true},
                "node_modules/local":{"version":"3.0.0","resolved":"file:../local"}
            }}"#
            .into(),
        ),
    ]);
    let extraction = Scanner::new(&config()).unwrap().extract(&files).unwrap();
    assert_eq!(extraction.dependencies.len(), 1);
    let locked: Vec<_> = extraction
        .locked
        .iter()
        .map(|l| (l.manager, l.package.as_str(), l.version.as_str()))
        .collect();
    assert_eq!(locked, [(Manager::Npm, "bar", "2.0.0")]);
    let bar = &extraction.locked[0];
    let text = read(&files, "package-lock.json");
    assert_eq!(&text[bar.location.start..bar.location.end], "\"2.0.0\"");
    let dep = bar.dependency();
    assert_eq!(dep.kind, DependencyKind::Transitive);
    assert_eq!(dep.file, "package-lock.json");
}

/// A lockfile package is from a registry only when its `resolved` URL is
/// on the public registry or on the registry its `.npmrc` names for it: a
/// tarball elsewhere is not checked under its public name.
#[test]
fn lockfile_packages_resolved_off_their_registry_are_not_listed() {
    let files = read_files([
        (
            ".npmrc".into(),
            "@acme:registry=https://npm.acme.dev/repo/\n".into(),
        ),
        ("package.json".into(), r#"{"dependencies":{}}"#.into()),
        (
            "package-lock.json".into(),
            r#"{"lockfileVersion":3,"packages":{
                "":{},
                "node_modules/public":{"version":"1.0.0","resolved":"https://registry.npmjs.org/public/-/public-1.0.0.tgz"},
                "node_modules/mirror":{"version":"1.0.0","resolved":"https://registry.yarnpkg.com/mirror/-/mirror-1.0.0.tgz"},
                "node_modules/tarball":{"version":"1.0.0","resolved":"https://example.com/tarball-1.0.0.tgz"},
                "node_modules/@acme/ui":{"version":"2.0.0","resolved":"https://npm.acme.dev/repo/@acme/ui/-/ui-2.0.0.tgz"},
                "node_modules/@acme/beside":{"version":"2.0.0","resolved":"https://npm.acme.dev/other/@acme/beside/-/beside-2.0.0.tgz"},
                "node_modules/@acme/public":{"version":"2.0.0","resolved":"https://registry.npmjs.org/@acme/public/-/public-2.0.0.tgz"},
                "node_modules/dup":{"version":"3.0.0"},
                "node_modules/public/node_modules/dup":{"version":"3.0.0"}
            }}"#
            .into(),
        ),
    ]);
    let extraction = Scanner::new(&config()).unwrap().extract(&files).unwrap();
    let locked: Vec<_> = extraction
        .locked
        .iter()
        .map(|l| (l.package.as_str(), l.registry.is_some()))
        .collect();
    assert_eq!(
        locked,
        [
            ("public", false),
            ("mirror", false),
            ("@acme/ui", true),
            ("@acme/public", true),
            ("dup", false),
        ]
    );
}

/// A pnpm or Yarn lock gives each declaration the version it locked. pnpm
/// records one for each manifest, Yarn one for each `name@range`, in Berry's
/// spelling and Classic's; a catalog's entry takes what its references have,
/// and an override what the lock holds its package at.
#[test]
fn pnpm_and_yarn_locks_give_declared_versions() {
    let manifest = r#"{"dependencies":{"a":"^1.0.0","alias":"npm:real@^2.0.0","c":"catalog:"},"peerDependencies":{"p":"^5"},"overrides":{"o":"^3.0.0"}}"#;
    // The first document is pnpm's own, as pnpm 11 writes it.
    let pnpm = "lockfileVersion: '9.0'\nimporters:\n  .:\n    configDependencies: {}\n---\nlockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      a:\n        specifier: ^1.0.0\n        version: 1.2.0(p@5.0.0)\n      alias:\n        specifier: npm:real@^2.0.0\n        version: real@2.3.0\n      c:\n        specifier: 'catalog:'\n        version: 4.1.0\npackages:\n  o@3.4.0:\n    resolution: {integrity: sha512-o}\n";
    let berry = "__metadata:\n  version: 8\n\n\"a@npm:^1.0.0, a@npm:^1.1.0\":\n  version: 1.2.0\n  resolution: \"a@npm:1.2.0\"\n\n\"alias@npm:real@^2.0.0\":\n  version: 2.3.0\n  resolution: \"real@npm:2.3.0\"\n\n\"c@npm:^4.0.0\":\n  version: 4.1.0\n\n\"o@npm:^1.0.0\":\n  version: 3.4.0\n";
    let classic = "# yarn lockfile v1\n\n\na@^1.0.0, a@^1.1.0:\n  version \"1.2.0\"\n\n\"alias@npm:real@^2.0.0\":\n  version \"2.3.0\"\n\nc@^4.0.0:\n  version \"4.1.0\"\n\no@^1.0.0:\n  version \"3.4.0\"\n";
    let catalog = "catalog:\n  c: ^4.0.0\n";
    for (lock, text, declares) in [
        ("pnpm-lock.yaml", pnpm, "pnpm-workspace.yaml"),
        ("yarn.lock", berry, ".yarnrc.yml"),
        ("yarn.lock", classic, ".yarnrc.yml"),
    ] {
        let files = read_files([
            ("package.json".into(), manifest.into()),
            (declares.into(), catalog.into()),
            (lock.into(), text.into()),
        ]);
        let extraction = Scanner::new(&config()).unwrap().extract(&files).unwrap();
        let found: Vec<_> = extraction
            .dependencies
            .iter()
            .map(|dep| {
                (
                    dep.file.as_str(),
                    dep.name.as_str(),
                    dep.resolved.as_deref(),
                )
            })
            .collect();
        for expected in [
            ("package.json", "a", Some("1.2.0")),
            ("package.json", "alias", Some("2.3.0")),
            ("package.json", "c", Some("4.1.0")),
            (declares, "c", Some("4.1.0")),
            ("package.json", "o", Some("3.4.0")),
            ("package.json", "p", None),
        ] {
            assert!(
                found.contains(&expected),
                "{lock}: {expected:?} in {found:?}"
            );
        }
    }
}

/// `aube-lock.yaml` is pnpm's v9 format: `importers` give each manifest's
/// resolved versions, `packages` every registry package beneath them.
#[test]
fn aube_lock_yaml_gives_direct_versions_and_lists_transitive_packages() {
    let lock = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      foo:\n        specifier: ^1.0.0\n        version: 1.2.0(peer@3.0.0)\n      '@scope/baz':\n        specifier: 2.0.0\n        version: 2.0.0\n    devDependencies:\n      aliased:\n        specifier: npm:string-width@^4\n        version: string-width@4.2.3\n\n  packages/app:\n    dependencies:\n      foo:\n        specifier: ^1.0.0\n        version: 1.1.0\n      shared:\n        specifier: workspace:*\n        version: link:../shared\n\npackages:\n\n  '@scope/baz@2.0.0':\n    resolution: {integrity: sha512-aaa}\n\n  bar@2.0.0:\n    resolution: {integrity: sha512-bbb}\n\n  foo@1.1.0:\n    resolution: {integrity: sha512-ccc}\n\n  foo@1.2.0:\n    resolution: {integrity: sha512-ddd}\n\n  gitdep@1.0.0:\n    resolution: {tarball: https://example.invalid/gitdep.tgz}\n\nsnapshots: {}\n";
    let files = read_files([
        (
            "package.json".into(),
            r#"{"dependencies":{"foo":"^1.0.0","@scope/baz":"2.0.0"},"devDependencies":{"aliased":"npm:string-width@^4"}}"#.into(),
        ),
        (
            "packages/app/package.json".into(),
            r#"{"dependencies":{"foo":"^1.0.0","shared":"^1.0.0"}}"#.into(),
        ),
        ("aube-lock.yaml".into(), lock.into()),
    ]);
    // The engine reads only the files the scanner needs: the lock has to be one.
    let scanner = Scanner::new(&config()).unwrap();
    assert!(scanner.needs("aube-lock.yaml"));
    assert!(scanner.needs("docs/aube-lock.yaml"));
    let files: Files = files
        .into_iter()
        .filter(|(p, _)| scanner.needs(p))
        .collect();
    assert!(files.contains_key("aube-lock.yaml"));
    let extraction = scanner.extract(&files).unwrap();
    let resolved: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| (d.file.as_str(), d.name.as_str(), d.resolved.as_deref()))
        .collect();
    assert!(
        resolved.contains(&("package.json", "foo", Some("1.2.0"))),
        "{resolved:?}"
    );
    assert!(
        resolved.contains(&("package.json", "@scope/baz", Some("2.0.0"))),
        "{resolved:?}"
    );
    assert!(
        resolved.contains(&("package.json", "aliased", Some("4.2.3"))),
        "{resolved:?}"
    );
    assert!(
        resolved.contains(&("packages/app/package.json", "foo", Some("1.1.0"))),
        "{resolved:?}"
    );
    // A workspace link is no locked version.
    assert!(
        resolved.contains(&("packages/app/package.json", "shared", None)),
        "{resolved:?}"
    );
    // Only packages no manifest resolves to are transitive; a registry
    // tarball without an integrity hash from the registry is not one.
    let locked: Vec<_> = extraction
        .locked
        .iter()
        .map(|l| (l.package.as_str(), l.version.as_str()))
        .collect();
    assert_eq!(locked, [("bar", "2.0.0")]);
    let bar = &extraction.locked[0];
    assert_eq!(bar.file, "aube-lock.yaml");
    assert_eq!(&lock[bar.location.start..bar.location.end], "bar@2.0.0");
    assert_eq!(bar.dependency().kind, DependencyKind::Transitive);
}

#[test]
fn woodpecker_steps_services_clone_anchors_and_variables() {
    let mut config = config();
    config.managers = vec![Manager::Woodpecker];
    let scanner = Scanner::new(&config).unwrap();
    for (path, needed) in [
        (".woodpecker.yml", true),
        (".woodpecker.yaml", true),
        (".woodpecker/test.yaml", true),
        (".woodpecker/release.yml", true),
        (".woodpecker/nested/deep.yml", false),
        ("sub/.woodpecker.yml", false),
        (".woodpecker/README.md", false),
        (".woodpecker.json", false),
    ] {
        assert_eq!(scanner.needs(path), needed, "{path}");
    }
    let files = read_files([
        (
            ".woodpecker.yml".into(),
            "pipeline:\n  build:\n    image: golang:1.20\n  publish:\n    image: plugins/docker:20\nservices:\n  db:\n    image: postgres:15\n".into(),
        ),
        (
            ".woodpecker/list.yaml".into(),
            "clone:\n  git:\n    image: woodpeckerci/plugin-git:2.5.0\nmatrix:\n  GO: [\"1.21\", \"1.22\"]\nsteps:\n  - name: test\n    image: golang:${GO}\n  - name: env\n    image: ${REGISTRY}/tool:1.0\n  - name: pinned\n    image: alpine:3.19@sha256:6457d53fb065d6f250e1504b9bc42d5b6c65941d57532c072d929dd0628977d0\nservices:\n  - name: redis\n    image: redis:7\n".into(),
        ),
        (
            ".woodpecker/map.yml".into(),
            "variables:\n  - &golang 'docker.io/golang:1.22-alpine'\n  - &base\n    image: node:22\nsteps:\n  build:\n    image: *golang\n  vet:\n    image: *golang\n  web:\n    <<: *base\n    commands: [npm ci]\n  release:\n    image: woodpeckerci/plugin-release:0.2\n".into(),
        ),
    ]);
    let extraction = scanner.extract(&files).unwrap();
    let got: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            let text = &read(&files, &d.file);
            (
                d.file.as_str(),
                d.package.as_str(),
                d.current.as_str(),
                d.digest.is_some(),
                &text[d.location.start..d.location.end],
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (".woodpecker.yml", "golang", "1.20", false, "golang:1.20"),
            (
                ".woodpecker.yml",
                "plugins/docker",
                "20",
                false,
                "plugins/docker:20"
            ),
            (".woodpecker.yml", "postgres", "15", false, "postgres:15"),
            (
                ".woodpecker/list.yaml",
                "woodpeckerci/plugin-git",
                "2.5.0",
                false,
                "woodpeckerci/plugin-git:2.5.0"
            ),
            (
                ".woodpecker/list.yaml",
                "alpine",
                "3.19",
                true,
                "alpine:3.19@sha256:6457d53fb065d6f250e1504b9bc42d5b6c65941d57532c072d929dd0628977d0"
            ),
            (".woodpecker/list.yaml", "redis", "7", false, "redis:7"),
            (
                ".woodpecker/map.yml",
                "docker.io/golang",
                "1.22-alpine",
                false,
                "'docker.io/golang:1.22-alpine'"
            ),
            (".woodpecker/map.yml", "node", "22", false, "node:22"),
            (
                ".woodpecker/map.yml",
                "woodpeckerci/plugin-release",
                "0.2",
                false,
                "woodpeckerci/plugin-release:0.2"
            ),
        ]
    );
    assert!(
        extraction
            .dependencies
            .iter()
            .all(|d| d.kind == DependencyKind::ContainerImage)
    );
    assert!(extraction.warnings.is_empty(), "{:?}", extraction.warnings);
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (
                Some(8),
                "golang:${GO}",
                "the image varies with the matrix variable GO"
            ),
            (
                Some(10),
                "${REGISTRY}/tool:1.0",
                "the image contains a variable"
            ),
        ]
    );
}
#[test]
fn forgejo_and_gitea_workflows_resolve_bare_refs_on_their_default_action_host() {
    use patchula_words::Source;
    let mut config = config();
    config.managers = vec![Manager::GithubActions];
    let scanner = Scanner::new(&config).unwrap();
    for path in [
        ".forgejo/workflows/ci.yml",
        ".gitea/workflows/ci.yaml",
        ".forgejo/actions/x/action.yml",
    ] {
        assert!(scanner.needs(path), "{path}");
    }
    assert!(!scanner.needs("sub/.forgejo/workflows/ci.yml"));
    let text = r#"jobs:
  test:
    runs-on: ubuntu-22.04
    container: data.forgejo.org/oci/node:24-trixie
    steps:
      - uses: actions/checkout@v6.0.3
      - uses: https://code.forgejo.org/actions/setup-forgejo@0191c04814b526caf141138a5567000ab08ddae0 # v3.2.0
      - uses: https://github.com/actions/cache@v4
      - uses: https://data.forgejo.org/actions/setup-go@v6
        with:
          go-version: 1.25.1
      - uses: https://git.example.com/owner/action@v1
"#;
    let files = read_files([
        (".forgejo/workflows/ci.yml".into(), text.into()),
        (".gitea/workflows/ci.yml".into(), text.into()),
    ]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let got: Vec<_> = deps
        .iter()
        .map(|d| {
            (
                d.file.as_str(),
                d.source,
                d.name.as_str(),
                d.package.as_str(),
                d.current.as_str(),
                d.digest.is_some(),
            )
        })
        .collect();
    let forgejo = ".forgejo/workflows/ci.yml";
    let gitea = ".gitea/workflows/ci.yml";
    assert_eq!(
        got,
        [
            (
                forgejo,
                Source::ForgeTags,
                "actions/checkout",
                "data.forgejo.org/actions/checkout",
                "v6.0.3",
                false
            ),
            (
                forgejo,
                Source::ForgeTags,
                "code.forgejo.org/actions/setup-forgejo",
                "code.forgejo.org/actions/setup-forgejo",
                "v3.2.0",
                true
            ),
            (
                forgejo,
                Source::GithubTags,
                "actions/cache",
                "actions/cache",
                "v4",
                false
            ),
            (
                forgejo,
                Source::ForgeTags,
                "data.forgejo.org/actions/setup-go",
                "data.forgejo.org/actions/setup-go",
                "v6",
                false
            ),
            (
                forgejo,
                Source::Docker,
                "data.forgejo.org/oci/node",
                "data.forgejo.org/oci/node",
                "24-trixie",
                false
            ),
            (
                gitea,
                Source::GithubTags,
                "actions/checkout",
                "actions/checkout",
                "v6.0.3",
                false
            ),
            (
                gitea,
                Source::ForgeTags,
                "code.forgejo.org/actions/setup-forgejo",
                "code.forgejo.org/actions/setup-forgejo",
                "v3.2.0",
                true
            ),
            (
                gitea,
                Source::GithubTags,
                "actions/cache",
                "actions/cache",
                "v4",
                false
            ),
            (
                gitea,
                Source::ForgeTags,
                "data.forgejo.org/actions/setup-go",
                "data.forgejo.org/actions/setup-go",
                "v6",
                false
            ),
            (
                gitea,
                Source::Docker,
                "data.forgejo.org/oci/node",
                "data.forgejo.org/oci/node",
                "24-trixie",
                false
            ),
        ]
    );
    for dep in &deps {
        patchula_manager::edits(
            dep,
            read(&files, &dep.file),
            &dep.current,
            dep.digest.as_deref(),
        )
        .unwrap();
    }
    let pin = deps.iter().find(|d| d.name == "actions/checkout").unwrap();
    let edit =
        patchula_manager::action_replacement(pin, text, "v6.1.0", Some(&"d".repeat(40))).unwrap();
    assert_eq!(
        edit,
        format!("actions/checkout@{} # v6.1.0", "d".repeat(40))
    );
}
#[test]
fn gitlab_ci_images_services_components_and_project_includes() {
    use patchula_words::Source;
    let mut config = config();
    config.managers = vec![Manager::Gitlabci, Manager::GitlabciInclude];
    let scanner = Scanner::new(&config).unwrap();
    assert!(scanner.needs(".gitlab-ci.yml"));
    assert!(scanner.needs("ci/deploy.gitlab-ci.yaml"));
    assert!(!scanner.needs("ci/templates.yml"));
    let text = r#"spec:
  inputs:
    stage:
      default: test
---
include:
  - local: ci/lint.yml
  - project: my-group/my-project
    ref: v1.2.0
    file: /templates/build.yml
  - project: 'grp/sub/proj'
    ref: "2.0.1"
    file: [a.yml, b.yml]
  - project: grp/pinned
    ref: 0123456789abcdef0123456789abcdef01234567
  - project: grp/default-branch
    file: ci.yml
  - project: $TEMPLATES
    ref: v1
  - component: $CI_SERVER_FQDN/components/sast/sast@3.4.0
  - component: "gitlab.example.com/grp/tools/lint@1.0.0"
  - component: gitlab.com/components/opentofu/full-pipeline@~latest
  - component: $OTHER_HOST/grp/proj/name@1.0.0
  - remote: https://example.com/ci.yml
image: ruby:3.3
variables:
  image: not-an-image:1
default:
  services:
    - postgres:16.3
    - name: redis:7.2-alpine
      alias: cache
.base: &base
  image:
    name: node:22-slim
    entrypoint: [""]
build:
  <<: *base
  script: [make]
test/unit:
  image: $CI_REGISTRY_IMAGE:latest
  services:
    - name: ${CI_DEPENDENCY_PROXY_GROUP_IMAGE_PREFIX}/mysql:8
pinned:
  image: "alpine:3.20@sha256:0000000000000000000000000000000000000000000000000000000000000000"
"#;
    let files = read_files([(".gitlab-ci.yml".into(), text.into())]);
    let extraction = scanner.extract(&files).unwrap();
    assert!(extraction.warnings.is_empty(), "{:?}", extraction.warnings);
    let mut got: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            (
                d.manager,
                d.kind,
                d.source,
                d.package.as_str(),
                d.current.as_str(),
                d.digest.is_some(),
            )
        })
        .collect();
    got.sort_by(|a, b| a.3.cmp(b.3));
    use DependencyKind::{ContainerImage as Image, ReusableWorkflow as Include};
    use Manager::{Gitlabci as Ci, GitlabciInclude as Project};
    assert_eq!(
        got,
        [
            (Ci, Image, Source::Docker, "alpine", "3.20", true),
            (
                Ci,
                Include,
                Source::ForgeTags,
                "gitlab.com/components/sast",
                "3.4.0",
                false
            ),
            (
                Project,
                Include,
                Source::ForgeTags,
                "gitlab.com/grp/sub/proj",
                "2.0.1",
                false
            ),
            (
                Project,
                Include,
                Source::ForgeTags,
                "gitlab.com/my-group/my-project",
                "v1.2.0",
                false
            ),
            (
                Ci,
                Include,
                Source::ForgeTags,
                "gitlab.example.com/grp/tools",
                "1.0.0",
                false
            ),
            (Ci, Image, Source::Docker, "node", "22-slim", false),
            (Ci, Image, Source::Docker, "postgres", "16.3", false),
            (Ci, Image, Source::Docker, "redis", "7.2-alpine", false),
            (Ci, Image, Source::Docker, "ruby", "3.3", false),
        ]
    );
    for dep in &extraction.dependencies {
        let slice = text[dep.location.start..dep.location.end].trim_matches(['"', '\'']);
        if dep.kind == DependencyKind::ContainerImage {
            assert!(
                slice.starts_with(&format!("{}:{}", dep.package, dep.current)),
                "{slice}"
            );
        } else {
            assert_eq!(slice, dep.current);
        }
    }
    let sast = extraction
        .dependencies
        .iter()
        .find(|d| d.current == "3.4.0")
        .unwrap();
    assert_eq!(sast.name, "gitlab.com/components/sast/sast");
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.manager, s.line, s.value.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (
                Ci,
                Some(23),
                "$OTHER_HOST/grp/proj/name@1.0.0",
                "the component's host is a GitLab CI variable other than $CI_SERVER_FQDN"
            ),
            (
                Ci,
                Some(41),
                "$CI_REGISTRY_IMAGE:latest",
                "the image contains a GitLab CI variable"
            ),
            (
                Ci,
                Some(43),
                "${CI_DEPENDENCY_PROXY_GROUP_IMAGE_PREFIX}/mysql:8",
                "the image contains a GitLab CI variable"
            ),
            (
                Project,
                Some(19),
                "$TEMPLATES@v1",
                "the include contains a GitLab CI variable"
            ),
        ]
    );
}
#[test]
fn gitlab_include_projects_resolve_on_the_configured_host() {
    let mut config = config();
    config.managers = vec![Manager::Gitlabci, Manager::GitlabciInclude];
    config.gitlab.host = "gitlab.example.com".into();
    let scanner = Scanner::new(&config).unwrap();
    let text = "include:\n  project: grp/proj\n  ref: 1.0\n---\ninclude:\n  - component: $CI_SERVER_HOST/grp/comp/name@2.1.0\n";
    let files = read_files([("sub/.gitlab-ci.yaml".into(), text.into())]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let got: Vec<_> = deps
        .iter()
        .map(|d| {
            (
                d.package.as_str(),
                d.current.as_str(),
                d.location.pointer.as_str(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (
                "gitlab.example.com/grp/comp",
                "2.1.0",
                "/1/include/0/component"
            ),
            ("gitlab.example.com/grp/proj", "1.0", "/0/include/ref"),
        ]
    );
}
#[test]
fn gitlab_ci_aliased_images_build_metadata_and_numeric_refs() {
    let mut config = config();
    config.managers = vec![Manager::Gitlabci, Manager::GitlabciInclude];
    let scanner = Scanner::new(&config).unwrap();
    let text = "variables:\n  BASE: &base alpine:3.20\ninclude:\n  - component: gitlab.com/grp/proj/comp@1.2.3+build.1\n  - project: grp/proj\n    ref: 1.0\none:\n  image: *base\ntwo:\n  image: *base\n";
    let files = read_files([(".gitlab-ci.yml".into(), text.into())]);
    let deps = scanner.extract(&files).unwrap().dependencies;
    let mut got: Vec<_> = deps
        .iter()
        .map(|d| (d.package.as_str(), d.current.as_str(), d.location.line))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            ("alpine", "3.20", 2),
            ("gitlab.com/grp/proj", "1.0", 6),
            ("gitlab.com/grp/proj", "1.2.3+build.1", 4),
        ]
    );
}
#[test]
fn gitlab_refs_shared_through_an_anchor_are_skipped() {
    let mut config = config();
    config.managers = vec![Manager::GitlabciInclude];
    let scanner = Scanner::new(&config).unwrap();
    let text = "variables:\n  V: &v 1.0.0\ninclude:\n  - project: grp/a\n    ref: *v\n  - project: grp/b\n    ref: *v\n  - project: grp/c\n    ref: 2.0.0\n";
    let files = read_files([(".gitlab-ci.yml".into(), text.into())]);
    let extraction = scanner.extract(&files).unwrap();
    let got: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| d.package.as_str())
        .collect();
    assert_eq!(got, ["gitlab.com/grp/c"]);
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str()))
        .collect();
    assert_eq!(skipped, [(Some(2), "grp/a@1.0.0")]);
}

#[test]
fn copier_answers_read_template_and_tag_and_skip_what_cannot_be_looked_up() {
    let mut config = config();
    config.managers = vec![Manager::Copier];
    let scanner = Scanner::new(&config).unwrap();
    for (path, needed) in [
        (".copier-answers.yml", true),
        (".copier-answers.yaml", true),
        ("backend/.copier-answers.yml", true),
        (".copier-answers.ci.yml", true),
        (".copier-answers.docs.site.yaml", true),
        (".copier-answers..yml", false),
        ("copier-answers.yml", false),
        (".copier-answers.json", false),
        ("copier.yml", false),
    ] {
        assert_eq!(scanner.needs(path), needed, "{path}");
    }
    let answers = |src: &str, commit: &str| {
        format!(
            "# Changes here will be overwritten by Copier\n_commit: {commit}\n_src_path: {src}\nproject_name: demo\n"
        )
    };
    let files = read_files([
        (
            ".copier-answers.yml".into(),
            answers("gh:acme/python-template", "v1.4.0"),
        ),
        (
            "api/.copier-answers.yml".into(),
            answers("git@gitlab.com:group/sub/template.git", "2.0.1"),
        ),
        (
            "web/.copier-answers.web.yaml".into(),
            answers("https://codeberg.org/acme/web-template", "v0.3.0"),
        ),
        (
            "docs/.copier-answers.yml".into(),
            answers("gl:acme/docs-template", "'1.2'"),
        ),
        (
            "ssh/.copier-answers.yml".into(),
            answers("git+ssh://git@github.com/acme/ssh-template.git", "v3.0.0"),
        ),
        (
            "elsewhere/.copier-answers.yml".into(),
            answers("https://git.example.com/acme/template.git", "v1.0.0"),
        ),
        (
            "local/.copier-answers.yml".into(),
            answers("../templates/local", "v1.0.0"),
        ),
        (
            "untagged/.copier-answers.yml".into(),
            answers("gh:acme/untagged", "v1.4.0-5-g1a2b3c4"),
        ),
        (
            "nocommit/.copier-answers.yml".into(),
            "_src_path: gh:acme/nocommit\n".into(),
        ),
    ]);
    let extraction = scanner.extract(&files).unwrap();
    assert!(extraction.warnings.is_empty(), "{:?}", extraction.warnings);
    let got: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            assert_eq!(d.kind, DependencyKind::Template);
            assert_eq!(d.scheme, patchula_words::Scheme::Pep440);
            (
                d.file.as_str(),
                d.name.as_str(),
                d.package.as_str(),
                d.source.to_string(),
                d.current.as_str(),
                &read(&files, &d.file)[d.location.start..d.location.end],
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (
                ".copier-answers.yml",
                "gh:acme/python-template",
                "acme/python-template",
                "github-tags".into(),
                "v1.4.0",
                "v1.4.0"
            ),
            (
                "api/.copier-answers.yml",
                "git@gitlab.com:group/sub/template.git",
                "gitlab.com/group/sub/template",
                "forge-tags".into(),
                "2.0.1",
                "2.0.1"
            ),
            (
                "docs/.copier-answers.yml",
                "gl:acme/docs-template",
                "gitlab.com/acme/docs-template",
                "forge-tags".into(),
                "1.2",
                "'1.2'"
            ),
            (
                "ssh/.copier-answers.yml",
                "git+ssh://git@github.com/acme/ssh-template.git",
                "acme/ssh-template",
                "github-tags".into(),
                "v3.0.0",
                "v3.0.0"
            ),
            (
                "web/.copier-answers.web.yaml",
                "https://codeberg.org/acme/web-template",
                "codeberg.org/acme/web-template",
                "forge-tags".into(),
                "v0.3.0",
                "v0.3.0"
            ),
        ]
    );
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.file.as_str(), s.line, s.value.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (
                "elsewhere/.copier-answers.yml",
                Some(3),
                "https://git.example.com/acme/template.git",
                "no tag source for git.example.com/acme/template: the Count looks up templates in GitHub, GitLab, Gitea and Forgejo repositories"
            ),
            (
                "local/.copier-answers.yml",
                Some(3),
                "../templates/local",
                "a local template has no tags the Count can look up"
            ),
            (
                "nocommit/.copier-answers.yml",
                Some(1),
                "gh:acme/nocommit",
                "the answers file records no `_commit`"
            ),
            (
                "untagged/.copier-answers.yml",
                Some(3),
                "gh:acme/untagged",
                "`_commit` v1.4.0-5-g1a2b3c4 is not a release tag, so there is nothing to compare newer tags with"
            ),
        ]
    );
}

#[test]
fn flake_inputs_come_from_the_lock_beside_flake_nix() {
    let lock = r#"{
  "nodes": {
    "nixpkgs": {
      "locked": {"lastModified": 1790000000, "narHash": "sha256-a", "owner": "NixOS", "repo": "nixpkgs", "rev": "1111111111111111111111111111111111111111", "type": "github"},
      "original": {"owner": "NixOS", "ref": "nixos-unstable", "repo": "nixpkgs", "type": "github"}
    },
    "utils": {
      "locked": {"lastModified": 1, "narHash": "sha256-b", "owner": "numtide", "repo": "flake-utils", "rev": "2222222222222222222222222222222222222222", "type": "github"},
      "original": {"owner": "numtide", "ref": "v1.0.0", "repo": "flake-utils", "type": "github"}
    },
    "registry": {
      "locked": {"lastModified": 2, "narHash": "sha256-c", "owner": "NixOS", "repo": "nixpkgs", "rev": "3333333333333333333333333333333333333333", "type": "github"},
      "original": {"id": "nixpkgs", "type": "indirect"}
    },
    "lib": {
      "locked": {"lastModified": 3, "narHash": "sha256-d", "ref": "refs/heads/main", "rev": "4444444444444444444444444444444444444444", "type": "git", "url": "https://example.com/lib.git"},
      "original": {"ref": "main", "type": "git", "url": "https://example.com/lib.git"}
    },
    "archive": {
      "locked": {"narHash": "sha256-e", "type": "tarball", "url": "https://example.com/a.tar.gz"},
      "original": {"type": "tarball", "url": "https://example.com/a.tar.gz"}
    },
    "local": {
      "locked": {"path": "./sub", "type": "path"},
      "original": {"path": "./sub", "type": "path"},
      "parent": []
    },
    "escape": {
      "locked": {"lastModified": 4, "narHash": "sha256-f", "path": "/etc", "type": "path"},
      "original": {"path": "/etc", "type": "path"}
    },
    "private": {
      "locked": {"lastModified": 5, "narHash": "sha256-g", "rev": "5555555555555555555555555555555555555555", "type": "git", "url": "ssh://git@example.com/private.git"},
      "original": {"type": "git", "url": "ssh://git@example.com/private.git"}
    },
    "plain": {
      "locked": {"lastModified": 6, "narHash": "sha256-h", "type": "tarball", "url": "http://example.com/plain.tar.gz"},
      "original": {"type": "tarball", "url": "http://example.com/plain.tar.gz"}
    },
    "hg": {
      "locked": {"lastModified": 7, "narHash": "sha256-i", "rev": "6666666666666666666666666666666666666666", "type": "hg", "url": "https://hg.example.com/repo"},
      "original": {"type": "hg", "url": "https://hg.example.com/repo"}
    },
    "root": {
      "inputs": {"archive": "archive", "escape": "escape", "hg": "hg", "lib": "lib", "local": "local", "nixpkgs": "nixpkgs", "plain": "plain", "private": "private", "registry": "registry", "same": ["nixpkgs"], "utils": "utils"}
    }
  },
  "root": "root",
  "version": 7
}
"#;
    let mut config = config();
    config.managers.push(Manager::Nix);
    let scanner = Scanner::new(&config).unwrap();
    assert!(scanner.needs("dev/flake.lock") && scanner.needs("dev/flake.nix"));
    // A lock without its flake.nix is not a flake.
    let alone = scanner
        .extract(&read_files([("dev/flake.lock".into(), lock.into())]))
        .unwrap();
    assert!(alone.dependencies.is_empty());
    let files = read_files([
        ("dev/flake.lock".into(), lock.to_string()),
        (
            "dev/flake.nix".into(),
            "{ outputs = _: { }; }\n".to_string(),
        ),
    ]);
    let extraction = scanner.extract(&files).unwrap();
    let found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            assert_eq!(d.manager, Manager::Nix);
            assert_eq!(d.kind, DependencyKind::FlakeInput);
            assert_eq!(
                &read(&files, &d.file)[d.location.start..d.location.end],
                d.digest.as_deref().unwrap()
            );
            (d.name.as_str(), d.package.as_str(), d.current.as_str())
        })
        .collect();
    assert_eq!(
        found,
        [
            (
                "archive",
                "https://example.com/a.tar.gz",
                "tarball+https://example.com/a.tar.gz"
            ),
            (
                "lib",
                "https://example.com/lib.git",
                "git+https://example.com/lib.git?ref=main"
            ),
            (
                "nixpkgs",
                "https://github.com/NixOS/nixpkgs",
                "github:NixOS/nixpkgs/nixos-unstable"
            ),
            ("registry", "flake:nixpkgs", "flake:nixpkgs"),
            (
                "utils",
                "https://github.com/numtide/flake-utils",
                "github:numtide/flake-utils/v1.0.0"
            ),
        ]
    );
    let archive = &extraction.dependencies[0];
    assert_eq!(archive.digest.as_deref(), Some("sha256-e"));
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.value.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            ("path:/etc", "it resolves outside the repository"),
            (
                "hg+https://hg.example.com/repo",
                "nix fetches Mercurial inputs by running hg, which the Count's nix runs do not ship"
            ),
            ("path:./sub", "a path input changes with the repository"),
            (
                "tarball+http://example.com/plain.tar.gz",
                "plain http has no transport security, so anyone on the network path could swap what nix locks; fetch it over https"
            ),
            (
                "git+ssh://git@example.com/private.git",
                "ssh would authenticate with the machine's own keys, which no repository may use; fetch it over https"
            ),
        ]
    );
    assert!(extraction.skipped.iter().all(|s| s.line.is_some()));
}

#[test]
fn apm_git_tags_commit_pins_and_skipped_entries() {
    let mut config = config();
    config.managers = vec![Manager::Apm];
    let scanner = Scanner::new(&config).unwrap();
    for (path, needed) in [
        ("apm.yml", true),
        ("apm.yaml", false),
        ("packages/skill/apm.yml", true),
        ("apm.lock.yaml", false),
        ("myapm.yml", false),
    ] {
        assert_eq!(scanner.needs(path), needed, "{path}");
    }
    let text = "name: demo\nversion: 1.0.0\ndependencies:\n  apm:\n    - microsoft/apm-sample-package#v1.0.0  # Design standards\n    - gitlab.com/team/project#v2.3.0\n    - owner/repo/skills/review#fb2851683d0b49ef9e1e0c6d0a9a3e6a1f0e2b3c # v1.2.3 keep\n    - 'codeberg.org/forge/pack#1.4'\n    - owner/unpinned\n    - owner/branch#main\n    - owner/short#abc1234\n    - owner/bare#fb2851683d0b49ef9e1e0c6d0a9a3e6a1f0e2b3c\n    - bitbucket.org/team/repo#v1.0.0\n    - https://github.com/owner/url.git\n    - ./packages/local\n    - git: https://gitlab.com/acme/repo.git\n      ref: v2.0\n    - path: ./local\n  mcp:\n    - owner/mcp#v1.0.0\ndevDependencies:\n  apm:\n    - owner/dev-tools#v0.3.0\n".to_string();
    let files = read_files([("apm.yml".into(), text.clone())]);
    let extraction = scanner.extract(&files).unwrap();
    let got: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            (
                d.name.as_str(),
                d.package.as_str(),
                d.source,
                d.kind,
                d.current.as_str(),
                d.digest.is_some(),
                &text[d.location.start..d.location.end],
            )
        })
        .collect();
    use patchula_words::Source;
    assert_eq!(
        got,
        [
            (
                "microsoft/apm-sample-package",
                "microsoft/apm-sample-package",
                Source::GithubTags,
                DependencyKind::Production,
                "v1.0.0",
                false,
                "microsoft/apm-sample-package#v1.0.0  # Design standards"
            ),
            (
                "gitlab.com/team/project",
                "gitlab.com/team/project",
                Source::ForgeTags,
                DependencyKind::Production,
                "v2.3.0",
                false,
                "gitlab.com/team/project#v2.3.0"
            ),
            (
                "owner/repo/skills/review",
                "owner/repo",
                Source::GithubTags,
                DependencyKind::Production,
                "v1.2.3",
                true,
                "owner/repo/skills/review#fb2851683d0b49ef9e1e0c6d0a9a3e6a1f0e2b3c # v1.2.3 keep"
            ),
            (
                "codeberg.org/forge/pack",
                "codeberg.org/forge/pack",
                Source::ForgeTags,
                DependencyKind::Production,
                "1.4",
                false,
                "'codeberg.org/forge/pack#1.4'"
            ),
            (
                "owner/dev-tools",
                "owner/dev-tools",
                Source::GithubTags,
                DependencyKind::Development,
                "v0.3.0",
                false,
                "owner/dev-tools#v0.3.0"
            ),
        ]
    );
    assert!(
        extraction
            .dependencies
            .iter()
            .all(|d| d.manager == Manager::Apm)
    );
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (Some(9), "owner/unpinned"),
            (Some(10), "owner/branch#main"),
            (Some(11), "owner/short#abc1234"),
            (
                Some(12),
                "owner/bare#fb2851683d0b49ef9e1e0c6d0a9a3e6a1f0e2b3c"
            ),
            (Some(13), "bitbucket.org/team/repo#v1.0.0"),
            (Some(14), "https://github.com/owner/url.git"),
            (Some(16), "https://gitlab.com/acme/repo.git"),
        ]
    );
    assert!(extraction.skipped.iter().all(|s| !s.reason.is_empty()));
}

#[test]
fn apm_tab_separated_comments_and_flow_lists_are_left_alone() {
    let mut config = config();
    config.managers = vec![Manager::Apm];
    let text = "dependencies:\n  apm: [owner/flow#v1.0.0]\ndevDependencies:\n  apm:\n    - owner/tab#fb2851683d0b49ef9e1e0c6d0a9a3e6a1f0e2b3c\t# v1.0.0\n    - owner/tagged#v1.0.0\t# note\n";
    let files = read_files([("apm.yml".into(), text.to_string())]);
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let got: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| &text[d.location.start..d.location.end])
        .collect();
    assert_eq!(got, ["owner/tagged#v1.0.0"]);
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (Some(2), "owner/flow#v1.0.0"),
            (
                Some(5),
                "owner/tab#fb2851683d0b49ef9e1e0c6d0a9a3e6a1f0e2b3c"
            )
        ]
    );
}

#[test]
fn apm_block_entries_with_anchors_or_on_their_own_line_are_read() {
    let mut config = config();
    config.managers = vec![Manager::Apm];
    let text = "dependencies:\n  apm:\n    - &pkg owner/anchored#v1.0.0\n    -\n      owner/next-line#v2.0.0\n    - !!str owner/tagged#v3.0.0\n";
    let files = read_files([("apm.yml".into(), text.to_string())]);
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let got: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(got, ["owner/anchored", "owner/next-line", "owner/tagged"]);
    assert!(extraction.skipped.is_empty(), "{:?}", extraction.skipped);
}

#[test]
fn cargo_local_and_alternate_registry_dependencies_are_skipped() {
    let mut config = config();
    config.managers = vec![Manager::Cargo];
    let files = read_files([
        (
            "Cargo.toml".into(),
            r#"[workspace]
members = ["member"]

[workspace.dependencies]
shared = { version = "0.6.0", path = "shared" }
plain = "1.0.0"

[dependencies]
local = { version = "0.6.0", path = "../local" }
forked = { git = "https://github.com/acme/forked", version = "2.0.0" }
private = { version = "3.0.0", registry = "acme" }
path-only = { path = "../path-only" }
git-only = { git = "https://github.com/acme/git-only" }
serde = "1.0.0"
explicit = { version = "4.0.0", registry = "crates-io" }
"#
            .into(),
        ),
        (
            "member/Cargo.toml".into(),
            "[dependencies]\nshared = { workspace = true }\nplain = { workspace = true }\n".into(),
        ),
    ]);
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let emitted: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| (d.file.as_str(), d.name.as_str(), d.current.as_str()))
        .collect();
    assert_eq!(
        emitted,
        [
            ("Cargo.toml", "plain", "1.0.0"),
            ("Cargo.toml", "private", "3.0.0"),
            ("Cargo.toml", "serde", "1.0.0"),
            ("Cargo.toml", "explicit", "4.0.0"),
            ("member/Cargo.toml", "plain", "1.0.0"),
        ]
    );
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.file.as_str(), s.line, s.value.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (
                "Cargo.toml",
                Some(5),
                "shared",
                "a path dependency, not looked up on crates.io"
            ),
            (
                "Cargo.toml",
                Some(9),
                "local",
                "a path dependency, not looked up on crates.io"
            ),
            (
                "Cargo.toml",
                Some(10),
                "forked",
                "a git dependency, not looked up on crates.io"
            ),
            (
                "member/Cargo.toml",
                Some(2),
                "shared",
                "a path dependency, not looked up on crates.io"
            ),
        ]
    );
}

/// A crate a manifest takes from another registry is looked up in that
/// registry's sparse index, which a `[registries]` table in a Cargo
/// configuration that applies names, or `registry-index` gives outright;
/// its lock entry from that registry resolves it. A registry the repository
/// does not define, a Git index, and a replaced registry fail its lookup.
#[test]
fn cargo_crates_from_another_registry_follow_its_sparse_index() {
    const ACME: &str = "sparse+https://crates.acme.dev/index/";
    let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nprivate = { version = \"1.0\", registry = \"acme\" }\nindexed = { version = \"2.0\", registry-index = \"sparse+https://crates.acme.dev/index\" }\nserde = \"1.0\"\n";
    let lock = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"private\",\n \"serde\",\n]\n\n[[package]]\nname = \"private\"\nversion = \"1.4.0\"\nsource = \"sparse+https://crates.acme.dev/index/\"\n\n[[package]]\nname = \"private\"\nversion = \"1.9.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.200\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    let found = |cargo_config: Option<&str>| {
        let mut files = vec![("Cargo.toml", manifest), ("Cargo.lock", lock)];
        if let Some(cargo_config) = cargo_config {
            files.push((".cargo/config.toml", cargo_config));
        }
        let files: Files = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), fixture(text)))
            .collect();
        let mut config = config();
        config.managers = vec![Manager::Cargo];
        Scanner::new(&config)
            .unwrap()
            .extract(&files)
            .unwrap()
            .dependencies
            .into_iter()
            .filter(|d| d.file == "Cargo.toml")
            .map(|d| {
                (
                    d.name,
                    d.resolved,
                    d.registry.map(|r| r.recorded().to_owned()),
                )
            })
            .collect::<Vec<_>>()
    };
    let defined = "[registries.acme]\nindex = \"sparse+https://crates.acme.dev/index/\"\n";
    assert_eq!(
        found(Some(defined)),
        [
            // The lock's entry from the registry resolves it, not crates.io's
            // crate of the same name.
            (
                "private".to_owned(),
                Some("1.4.0".to_owned()),
                Some(ACME.to_owned())
            ),
            ("indexed".to_owned(), None, Some(ACME.to_owned())),
            ("serde".to_owned(), Some("1.0.200".to_owned()), None),
        ]
    );
    // crates.io named by its index is crates.io.
    let public = "[registries.acme]\nindex = \"sparse+https://index.crates.io/\"\n";
    assert_eq!(found(Some(public))[0].2, None);
    let failed = |config: Option<&str>| {
        let private = found(config).into_iter().next().unwrap();
        assert_eq!(private.0, "private");
        private.2.filter(|r| !r.starts_with("sparse+https://"))
    };
    for config in [
        None,
        Some("[registries.acme]\nindex = \"https://github.com/acme/crates-index\"\n"),
        Some("[registries.acme]\nindex = \"sparse+http://crates.acme.dev/index/\"\n"),
        Some("[registries.acme]\ntoken = \"x\"\n"),
        Some(
            "[registries.acme]\nindex = \"sparse+https://crates.acme.dev/index/\"\n\n[source.acme]\nreplace-with = \"vendored\"\n",
        ),
        Some("[registries\n"),
    ] {
        assert!(failed(config).is_some(), "{config:?}");
    }
    // Cargo reads the configurations in the folder it runs in and above, so
    // a member's registry table defines the registry for that member alone.
    let member = "[package]\nname = \"m\"\nversion = \"0.1.0\"\n\n[dependencies]\nprivate = { version = \"1.0\", registry = \"acme\" }\n";
    let files: Files = [
        ("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n"),
        ("a/Cargo.toml", member),
        ("b/Cargo.toml", member),
        ("b/.cargo/config.toml", defined),
    ]
    .iter()
    .map(|(path, text)| ((*path).to_owned(), fixture(text)))
    .collect();
    let mut config = config();
    config.managers = vec![Manager::Cargo];
    let registries: Vec<(String, Option<String>)> = Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies
        .into_iter()
        .filter(|d| d.name == "private")
        .map(|d| (d.file, d.registry.map(|r| r.recorded().to_owned())))
        .collect();
    assert_eq!(registries.len(), 2, "{registries:?}");
    for (file, registry) in registries {
        if file == "b/Cargo.toml" {
            assert_eq!(registry.as_deref(), Some(ACME));
        } else {
            // Undefined for a/, so its lookup fails rather than read b/'s
            // registry or crates.io.
            assert!(
                registry.is_some_and(|r| !r.starts_with("sparse+https://")),
                "{file}"
            );
        }
    }
}

#[test]
fn mise_http_and_s3_tools_are_skipped_because_they_list_no_versions() {
    let mut config = config();
    config.managers = vec![Manager::Mise];
    let files = read_files([
        (
            "mise.toml".into(),
            "[tools]\njq = \"1.7.1\"\n\"http:deepsource\" = { version = \"2.0.55\", url = \"https://example.com/{{ version }}.tar.gz\" }\n\"s3:internal\" = \"1.0.0\"\n\"github:org/tool\" = { version = \"v2.0.0\" }\n".into(),
        ),
        (".tool-versions".into(), "jq 1.7.1\nhttp:other 3.0.0\n".into()),
    ]);
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let emitted: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| (d.file.as_str(), d.name.as_str()))
        .collect();
    assert_eq!(
        emitted,
        [
            (".tool-versions", "jq"),
            ("mise.toml", "jq"),
            ("mise.toml", "github:org/tool"),
        ]
    );
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.file.as_str(), s.line, s.value.as_str(), s.reason.as_str()))
        .collect();
    let http = "mise's http backend lists versions only with version_list_url, which its entry does not set";
    let s3 = "mise's s3 backend lists versions only with version_list_url or version_prefix, which its entry does not set";
    assert_eq!(
        skipped,
        [
            (".tool-versions", Some(2), "http:other", http),
            ("mise.toml", Some(3), "http:deepsource", http),
            ("mise.toml", Some(4), "s3:internal", s3),
        ]
    );
}

/// mise installs a task's `tools` for that task only, in a config file under
/// `[tasks.<name>]` and in an included task file as a top-level `[<name>]`.
#[test]
fn mise_task_tools_are_extracted_from_config_and_included_task_files() {
    let mut config = config();
    config.managers = vec![Manager::Mise];
    config.files = vec![patchula_config::FileSet {
        manager: Manager::Mise,
        paths: pats(&["mise.toml", "tasks.toml"]),
    }];
    let files = read_files([
        (
            "mise.toml".into(),
            "[task_config]\nincludes = [\"tasks.toml\"]\n[tools]\njq = \"1.7.1\"\n[tasks.lint]\nrun = \"hk check\"\ntools.hk = \"1.2.0\"\n[tasks.test]\ntools = { python = \"3.14.8\", uv = { version = \"0.13.1\" } }\n[tasks.plain]\nrun = \"true\"\n[tasks]\nshort = \"echo hi\"\n".into(),
        ),
        (
            "tasks.toml".into(),
            "short = \"echo hi\"\n[build]\nrun = \"cargo build\"\n[\"test:tools\".tools]\naube = \"2.8.1\"\n\"http:php[url=https://example.com/{{version}}.tar.gz]\" = \"8.5.8\"\n".into(),
        ),
    ]);
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            (
                d.file.as_str(),
                d.name.as_str(),
                d.current.as_str(),
                d.location.pointer.as_str(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("mise.toml", "jq", "1.7.1", "/tools/jq"),
            ("mise.toml", "hk", "1.2.0", "/tasks/lint/tools/hk"),
            ("mise.toml", "python", "3.14.8", "/tasks/test/tools/python"),
            ("mise.toml", "uv", "0.13.1", "/tasks/test/tools/uv"),
            ("tasks.toml", "aube", "2.8.1", "/test:tools/tools/aube"),
        ]
    );
    for dep in &extraction.dependencies {
        assert_eq!(
            read(&files, &dep.file)[dep.location.start..dep.location.end].trim_matches('"'),
            dep.current
        );
    }
    assert_eq!(
        extraction
            .skipped
            .iter()
            .map(|s| (s.file.as_str(), s.line))
            .collect::<Vec<_>>(),
        [("tasks.toml", Some(6))]
    );
}

/// A file task's `#MISE tools` header names tools as a TOML task does, in
/// every header form mise reads, an entry folded over several lines and a
/// header after a byte order mark included; a tool given as a list, which
/// mise refuses, costs its header every tool. With no FileSet, the Count reads
/// mise's default task directories, which a config that includes nothing
/// reads, and a quoted key path starts an entry. A hidden file or folder, a
/// line after another keyword or a tab, prose after `#MISE`, a line inside a
/// multi-line string, and a script outside the task directories name none;
/// an entry a line of code cuts short makes mise refuse the task, which is
/// skipped whole.
#[test]
fn mise_file_task_headers_name_task_tools() {
    let mut config = config();
    config.managers = vec![Manager::Mise];
    let files = read_files([
        ("mise.toml".into(), "[tools]\njq = \"1.7.1\"\n".into()),
        (
            "mise-tasks/docs/preview".into(),
            "#!/usr/bin/env nu\n#MISE description=\"Preview\"\n#MISE tools={node=\"26.14.0\", aube=\"2.11.2\"}\n#USAGE flag \"--x\"\nprint hi\n".into(),
        ),
        (
            "mise-tasks/build.js".into(),
            "// MISE tools.bun = \"1.4.3\"\nconsole.log(1)\n".into(),
        ),
        (
            "mise-tasks/lint".into(),
            "#!/bin/sh\n# [MISE] tools={hk=\"1.2.0\"}\n# NOMISE tools={gh=\"2.0.0\"}\n#MISE\ttools={gh=\"2.0.0\"}\n".into(),
        ),
        (
            "mise-tasks/release".into(),
            "\u{feff}#MISE description=\"Release\"\n#MISE This task releases things\n#MISE depends=[\n#MISE   \"lint\",\n#MISE ]\n#MISE tools.uv=[\n#MISE   \"0.13.1\",\n#MISE ]\n".into(),
        ),
        (
            "mise-tasks/deploy".into(),
            "#MISE sources=[\necho deploy\n#MISE tools={gh=\"9.9.9\"}\n".into(),
        ),
        (
            "mise-tasks/notes".into(),
            "#MISE tools.\"github:acme/tool\".version = \"1.2.3\"\n#MISE description=\"\"\"\n#MISE tools={gh=\"9.9.9\"}\n#MISE \"\"\"\n".into(),
        ),
        ("mise-tasks/.hidden".into(), "#MISE tools={gh=\"2.0.0\"}\n".into()),
        ("mise-tasks/.private/x".into(), "#MISE tools={gh=\"2.0.0\"}\n".into()),
        ("scripts/loose".into(), "#MISE tools={gh=\"2.0.0\"}\n".into()),
    ]);
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let mut found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            (
                d.file.as_str(),
                d.name.as_str(),
                d.current.as_str(),
                d.lockfiles.first().map(String::as_str),
            )
        })
        .collect();
    found.sort_unstable();
    assert_eq!(
        found,
        [
            ("mise-tasks/build.js", "bun", "1.4.3", Some("mise.lock")),
            (
                "mise-tasks/docs/preview",
                "aube",
                "2.11.2",
                Some("mise.lock")
            ),
            (
                "mise-tasks/docs/preview",
                "node",
                "26.14.0",
                Some("mise.lock")
            ),
            ("mise-tasks/lint", "hk", "1.2.0", Some("mise.lock")),
            (
                "mise-tasks/notes",
                "github:acme/tool",
                "1.2.3",
                Some("mise.lock")
            ),
            ("mise.toml", "jq", "1.7.1", None),
        ]
    );
    assert_eq!(
        extraction
            .skipped
            .iter()
            .map(|s| (s.file.as_str(), s.value.as_str()))
            .collect::<Vec<_>>(),
        [("mise-tasks/release", "tools")]
    );
    // mise refuses every task when a header entry does not parse, so
    // `mise-tasks/deploy`, whose `sources=[` a line of code cuts short, is
    // skipped whole.
    assert_eq!(
        extraction
            .warnings
            .iter()
            .map(|w| match &w.scope {
                patchula_report::Scope::File { path } => path.as_str(),
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>(),
        ["mise-tasks/deploy"]
    );
    // Each location is the version in the header, which an update rewrites
    // in place.
    for dep in &extraction.dependencies {
        let text = read(&files, &dep.file);
        assert_eq!(
            text[dep.location.start..dep.location.end].trim_matches('"'),
            dep.current
        );
        let edited = patchula_manager::apply(
            text,
            patchula_manager::edits(dep, text, "9.9.9", None).unwrap(),
        )
        .unwrap();
        assert_eq!(
            edited,
            text.replacen(&format!("\"{}\"", dep.current), "\"9.9.9\"", 1),
            "{}",
            dep.file
        );
    }
}

/// mise reads a task's tool as a version or a table with exactly one of
/// `version`, `path`, `prefix` and `ref`. Any other, such as a list of
/// versions, costs a file task's header its whole `tools`, and makes mise
/// refuse a TOML task file or a configuration whole, so none of their tools
/// are extracted and the file is skipped with a warning.
#[test]
fn mise_task_tools_mise_refuses_name_nothing() {
    let mut config = config();
    config.managers = vec![Manager::Mise];
    let files = read_files([
        (
            "mise.toml".into(),
            "[tools]\njq = \"1.7.1\"\n[task_config]\nincludes = [\"tasks.toml\", \"mise-tasks\"]\n[tasks.ok]\ntools = { gh = { version = \"2.1.0\", os = \"linux\" } }\n".into(),
        ),
        (
            "mise-tasks/mixed".into(),
            "#MISE tools = { gh = \"2.0.0\", hk = { os = \"linux\" } }\n".into(),
        ),
        (
            "mise-tasks/dotted".into(),
            "#MISE tools.gh = \"2.0.0\"\n#MISE tools.uv = [\"0.13.1\", \"0.13.2\"]\n".into(),
        ),
        (
            "mise-tasks/both".into(),
            "#MISE tools = { gh = { version = \"2.0.0\", prefix = \"2\" } }\n".into(),
        ),
        ("mise-tasks/good".into(), "#MISE tools = { bun = \"1.4.3\" }\n".into()),
        (
            "tasks.toml".into(),
            "[a]\ntools = { node = \"26.14.0\" }\n[b]\ntools = { uv = [\"0.13.1\"] }\n".into(),
        ),
        (
            "sub/mise.toml".into(),
            "[tools]\njq = \"1.7.1\"\n[tasks.x]\ntools = { node = 26 }\n".into(),
        ),
    ]);
    config.files = vec![patchula_config::FileSet {
        manager: Manager::Mise,
        paths: patchula_config::Patterns::compile(&files.keys().cloned().collect::<Vec<_>>())
            .unwrap(),
    }];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let mut found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| (d.file.as_str(), d.name.as_str()))
        .collect();
    found.sort_unstable();
    assert_eq!(
        found,
        [
            ("mise-tasks/good", "bun"),
            ("mise.toml", "gh"),
            ("mise.toml", "jq")
        ]
    );
    let mut skipped: Vec<_> = extraction.skipped.iter().map(|s| s.file.as_str()).collect();
    skipped.sort_unstable();
    assert_eq!(
        skipped,
        ["mise-tasks/both", "mise-tasks/dotted", "mise-tasks/mixed"]
    );
    let mut warned: Vec<_> = extraction
        .warnings
        .iter()
        .map(|w| match &w.scope {
            patchula_report::Scope::File { path } => path.as_str(),
            other => panic!("{other:?}"),
        })
        .collect();
    warned.sort_unstable();
    assert_eq!(warned, ["sub/mise.toml", "tasks.toml"]);
}

/// A config's `task_config.includes` replaces mise's default task
/// directories: a file task in an included directory names its tools, one
/// left in `mise-tasks` names none.
#[test]
fn mise_includes_replace_the_default_task_directories() {
    let found = mise_extract(&[
        ("mise.toml", "[task_config]\nincludes = [\"ops\"]\n"),
        ("ops/deploy", "#MISE tools={gh=\"2.1.0\"}\n"),
        ("mise-tasks/old", "#MISE tools={gh=\"2.0.0\"}\n"),
    ]);
    let found: Vec<_> = found
        .iter()
        .map(|(file, name, package, _)| (file.as_str(), name.as_str(), package.as_str()))
        .collect();
    assert_eq!(found, [("ops/deploy", "gh", "gh")]);
}

/// A configuration in a folder reads the task directories of the folder it
/// configures; an include that names a script names nothing, as mise reads
/// file tasks only from included directories; and a file in a task
/// directory no configuration reads, a TOML one included, is nothing mise
/// reads, so it names no tools and warns of nothing.
#[test]
fn mise_task_files_are_the_ones_mise_reads() {
    let found = |files: &[(&str, &str)]| -> Vec<(String, String)> {
        let mut config = config();
        config.managers = vec![Manager::Mise];
        let files: patchula_manager::Files = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), fixture(text)))
            .collect();
        let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
        assert!(extraction.warnings.is_empty(), "{:?}", extraction.warnings);
        extraction
            .dependencies
            .into_iter()
            .map(|d| (d.file, d.name))
            .collect()
    };
    assert_eq!(
        found(&[
            (".config/mise/mise.toml", "[tools]\njq = \"1.7.1\"\n"),
            ("mise-tasks/build", "#MISE tools={gh=\"2.1.0\"}\n"),
        ]),
        [
            (".config/mise/mise.toml".to_owned(), "jq".to_owned()),
            ("mise-tasks/build".to_owned(), "gh".to_owned()),
        ]
    );
    assert_eq!(
        found(&[
            (
                "mise.toml",
                "[task_config]\nincludes = [\"mise-tasks/deploy\"]\n"
            ),
            ("mise-tasks/deploy", "#MISE tools={gh=\"2.1.0\"}\n"),
            ("mise-tasks/legacy.toml", "[tools]\nrun = \"echo hi\"\n"),
        ]),
        []
    );
}

fn mise_files(paths: &[&str]) -> patchula_config::Config {
    let mut config = config();
    config.managers = vec![Manager::Mise];
    config.files = vec![patchula_config::FileSet {
        manager: Manager::Mise,
        paths: pats(paths),
    }];
    config
}

#[test]
fn mise_fetch_matches_globs_and_directories_without_needing_sibling_files() {
    let mut config = mise_files(&[]);
    config.exclude = pats(&["tasks/build-skip.toml"]);
    let files = read_files([(
        "app/mise.toml".into(),
        r#"[task_config]
includes = ["../tasks/build-*.toml", "../scripts/", "../groups/*", "../one.toml"]
"#
        .into(),
    )]);
    let candidates = [
        "tasks/build-api.toml",
        "tasks/build-skip.toml",
        "tasks/build-api.txt",
        "tasks/unrelated.toml",
        "scripts/release",
        "scripts/.hidden",
        "scripts/sub/test.toml",
        "scripts/mise.toml",
        "groups/api/check.toml",
        "groups/api/check",
        "one.toml",
    ];
    assert_eq!(
        Scanner::new(&config).unwrap().more(&files, candidates),
        [
            "tasks/build-api.toml",
            "scripts/release",
            "scripts/sub/test.toml",
            "groups/api/check.toml",
            "one.toml"
        ]
    );
}

/// In a task file every top-level table is a task, whatever its name; a file no
/// config includes is read as a config.
#[test]
fn mise_task_files_are_found_by_what_includes_them_not_by_their_names() {
    let config = mise_files(&["mise.toml", "tasks/**/*.toml", "scripts/*.toml"]);
    let files = read_files([
        (
            "mise.toml".into(),
            "[task_config]\nincludes = [\"tasks/*.toml\", \"scripts\"]\n".into(),
        ),
        (
            "tasks/ci.toml".into(),
            "[tools]\nrun = \"echo\"\ntools = { jq = \"1.7.1\" }\n[lint]\ntools = { bun = \"1.4.3\" }\n".into(),
        ),
        (
            "scripts/more.toml".into(),
            "[tasks]\ntools = { go = \"1.27.2\" }\n".into(),
        ),
        // The glob stops at one level, so this file is nobody's task file.
        ("tasks/deep/own.toml".into(), "[tools]\nnode = \"26.0.0\"\n".into()),
    ]);
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            (
                d.file.as_str(),
                d.name.as_str(),
                d.location.pointer.as_str(),
                d.lockfiles.first().map(String::as_str),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            (
                "scripts/more.toml",
                "go",
                "/tasks/tools/go",
                Some("mise.lock")
            ),
            ("tasks/ci.toml", "jq", "/tools/tools/jq", Some("mise.lock")),
            ("tasks/ci.toml", "bun", "/lint/tools/bun", Some("mise.lock")),
            ("tasks/deep/own.toml", "node", "/tools/node", None),
        ]
    );
}

/// Task and tool names are JSON Pointer tokens, so `/` and `~` are escaped.
#[test]
fn mise_pointers_escape_slashes_and_tildes_in_names() {
    let config = mise_files(&["mise.toml"]);
    let files = read_files([(
        "mise.toml".into(),
        "[tools]\n\"github:org/tool\" = \"1.0.0\"\n[tasks.\"a/b~c\"]\ntools = { \"github:org/other\" = \"2.0.0\" }\n".into(),
    )]);
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let pointers: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| d.location.pointer.as_str())
        .collect();
    assert_eq!(
        pointers,
        [
            "/tools/github:org~1tool",
            "/tasks/a~1b~0c/tools/github:org~1other"
        ]
    );
}

#[test]
fn npm_dependencies_take_their_registry_from_the_nearest_npmrc_or_yarnrc() {
    let files = read_files([
        (
            ".npmrc".into(),
            "# project registries\nregistry=https://npm.acme.dev/\n@acme:registry=https://acme.jfrog.io/artifactory/api/npm/npm-local\n//acme.jfrog.io/:_authToken=${NPM_TOKEN}\n@env:registry=${PRIVATE_REGISTRY}\n@plain:registry=http://insecure.acme.dev\n"
                .into(),
        ),
        (
            "package.json".into(),
            r#"{"dependencies":{"react":"^18.0.0","@acme/ui":"^1.0.0","@env/x":"1.0.0","@plain/y":"1.0.0"},"packageManager":"pnpm@9.0.0"}"#.into(),
        ),
        ("tools/package.json".into(), r#"{"dependencies":{"@acme/cli":"2.0.0"}}"#.into()),
        // A file that names no registry does not hide the root's.
        ("tools/.npmrc".into(), "save-exact=true\nregistry=\n".into()),
        (
            "berry/.yarnrc.yml".into(),
            "npmRegistryServer: \"https://registry.yarnpkg.com\"\n".into(),
        ),
        ("berry/package.json".into(), r#"{"dependencies":{"left-pad":"1.0.0"}}"#.into()),
        // An old .npmrc may name public npm over plain http.
        ("legacy/.npmrc".into(), "registry=http://registry.npmjs.org/\n".into()),
        ("legacy/package.json".into(), r#"{"dependencies":{"is-odd":"1.0.0"}}"#.into()),
        (
            "package-lock.json".into(),
            r#"{"lockfileVersion":3,"packages":{"":{"dependencies":{"@acme/ui":"^1.0.0"}},"node_modules/@acme/ui":{"version":"1.0.0"},"node_modules/@acme/core":{"version":"0.5.0"}}}"#.into(),
        ),
        (
            "yarn/.yarnrc.yml".into(),
            "npmRegistryServer: \"https://registry.npmjs.org\"\nnpmScopes:\n  acme:\n    npmRegistryServer: \"https://yarn.acme.dev/npm\"\n".into(),
        ),
        ("yarn/package.json".into(), r#"{"dependencies":{"@acme/ui":"1.0.0","lodash":"4.0.0"}}"#.into()),
    ]);
    let scanner = Scanner::new(&config()).unwrap();
    assert!(scanner.needs(".npmrc"));
    let extraction = scanner.extract(&files).unwrap();
    let registry = |file: &str, name: &str| {
        extraction
            .dependencies
            .iter()
            .find(|d| d.file == file && d.name == name)
            .unwrap_or_else(|| panic!("{file} {name}"))
            .registry
            .as_ref()
            .map(|r| r.recorded().to_owned())
    };
    let acme = Some("https://acme.jfrog.io/artifactory/api/npm/npm-local".to_owned());
    assert_eq!(
        registry("package.json", "react").as_deref(),
        Some("https://npm.acme.dev")
    );
    assert_eq!(registry("package.json", "@acme/ui"), acme);
    // Values the Count cannot read from are kept, in brackets, so those
    // lookups fail instead of reading the public package of the name.
    assert_eq!(
        registry("package.json", "@env/x").as_deref(),
        Some("[${PRIVATE_REGISTRY}]")
    );
    assert_eq!(
        registry("package.json", "@plain/y").as_deref(),
        Some("[http://insecure.acme.dev]")
    );
    // Yarn's registry serves the public packages.
    assert_eq!(registry("berry/package.json", "left-pad"), None);
    assert_eq!(registry("legacy/package.json", "is-odd"), None);
    // A package only the lockfile records is looked up where its scope is.
    let core = extraction
        .locked
        .iter()
        .find(|l| l.package == "@acme/core")
        .unwrap();
    assert_eq!(
        core.registry.as_ref().map(|r| r.recorded().to_owned()),
        acme
    );
    assert_eq!(
        core.dependency()
            .registry
            .as_ref()
            .map(|r| r.recorded().to_owned()),
        acme
    );
    // Corepack does not read .npmrc.
    assert_eq!(registry("package.json", "pnpm"), None);
    // A manifest below reads the nearest .npmrc above it.
    assert_eq!(registry("tools/package.json", "@acme/cli"), acme);
    // Yarn's scopes, and npm's public registry, which is none of its own.
    assert_eq!(
        registry("yarn/package.json", "@acme/ui").as_deref(),
        Some("https://yarn.acme.dev/npm")
    );
    assert_eq!(registry("yarn/package.json", "lodash"), None);
}

#[test]
fn extractors_can_name_a_registry_from_a_capture() {
    let mut config = config();
    config.extractors.push(patchula_config::Extractor {
        note: String::new(),
        paths: pats(&["deploy/versions.txt"]),
        patterns: vec![re(
            r"(?<dependency>@[\w./-]+)=(?<current>\S+)(?: registry=(?<registry>\S+))?",
        )],
        source: "npm".into(),
        dependency: "{dependency}".into(),
        package: "{dependency}".into(),
        scheme: "semver".into(),
        extract: None,
        registry: Some("{registry}".into()),
    });
    let files = read_files([(
        "deploy/versions.txt".into(),
        "@acme/ui=1.2.3 registry=https://npm.acme.dev/\n@acme/cli=2.0.0\n@acme/old=1.0.0 registry=http://old.acme.dev\n".into(),
    )]);
    let deps = Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    let registry = |name: &str| {
        deps.iter()
            .find(|d| d.name == name)
            .unwrap()
            .registry
            .as_ref()
            .map(|r| r.recorded().to_owned())
    };
    assert_eq!(
        registry("@acme/ui").as_deref(),
        Some("https://npm.acme.dev")
    );
    // An empty capture means the source's public registry.
    assert_eq!(registry("@acme/cli"), None);
    // A value the Count cannot read from is kept, so its lookup fails
    // instead of the whole extraction.
    assert_eq!(
        registry("@acme/old").as_deref(),
        Some("[http://old.acme.dev]")
    );
}

/// A registry template that resolves to the public registry is an explicit
/// public answer: `.npmrc` does not apply to it. Only an extractor that
/// names no registry follows `.npmrc`.
#[test]
fn extractor_registries_that_name_the_public_registry_stay_public() {
    let mut config = config();
    config.extractors.push(patchula_config::Extractor {
        note: String::new(),
        paths: pats(&["deploy/versions.txt"]),
        patterns: vec![re(
            r"(?<dependency>@[\w./-]+)=(?<current>\S+)(?: registry=(?<registry>\S+))?",
        )],
        source: "npm".into(),
        dependency: "{dependency}".into(),
        package: "{dependency}".into(),
        scheme: "semver".into(),
        extract: None,
        registry: Some("{registry}".into()),
    });
    let files = read_files([
        (
            ".npmrc".into(),
            "@acme:registry=https://npm.acme.dev\n".into(),
        ),
        (
            "deploy/versions.txt".into(),
            "@acme/ui=1.2.3 registry=https://registry.npmjs.org\n@acme/cli=2.0.0\n@acme/priv=3.0.0 registry=https://priv.acme.dev\n".into(),
        ),
    ]);
    let deps = Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    let registry = |name: &str| {
        deps.iter()
            .find(|d| d.name == name)
            .unwrap()
            .registry
            .as_ref()
            .map(|r| r.recorded().to_owned())
    };
    // The template resolved to the public registry.
    assert_eq!(registry("@acme/ui"), None);
    // An unmatched optional capture is the same explicit public answer.
    assert_eq!(registry("@acme/cli"), None);
    // A template naming another registry keeps it, whatever `.npmrc` says.
    assert_eq!(
        registry("@acme/priv").as_deref(),
        Some("https://priv.acme.dev")
    );
}

#[test]
fn npm_registry_files_are_read_whatever_files_and_exclude_select() {
    let mut config = config();
    config.files = vec![patchula_config::FileSet {
        manager: Manager::Npm,
        paths: pats(&["**/package.json"]),
    }];
    let mut exclude: Vec<&str> = config.exclude.iter().map(|p| p.as_str()).collect();
    exclude.push("config/**");
    config.exclude = pats(&exclude);
    let scanner = Scanner::new(&config).unwrap();
    for path in [".npmrc", "config/.npmrc", "apps/web/.yarnrc.yml"] {
        assert!(scanner.needs(path), "{path}");
    }
    // With only the regex manager, an npm extractor still needs them.
    let mut regex_only = self::config();
    regex_only.managers = vec![Manager::Regex];
    regex_only.extractors.push(patchula_config::Extractor {
        note: String::new(),
        paths: pats(&["deploy/versions.txt"]),
        patterns: vec![re(r"(?<dependency>@[\w./-]+)=(?<current>\S+)")],
        source: "npm".into(),
        dependency: "{dependency}".into(),
        package: "{dependency}".into(),
        scheme: "semver".into(),
        extract: None,
        registry: None,
    });
    assert!(Scanner::new(&regex_only).unwrap().needs(".npmrc"));
    // An npm extractor without a registry template follows .npmrc too.
    let mut config = self::config();
    config.extractors.push(patchula_config::Extractor {
        note: String::new(),
        paths: pats(&["deploy/versions.txt"]),
        patterns: vec![re(r"(?<dependency>@[\w./-]+)=(?<current>\S+)")],
        source: "npm".into(),
        dependency: "{dependency}".into(),
        package: "{dependency}".into(),
        scheme: "semver".into(),
        extract: None,
        registry: None,
    });
    let files = read_files([
        (
            ".npmrc".into(),
            "@acme:registry=https://npm.acme.dev\n".into(),
        ),
        ("deploy/versions.txt".into(), "@acme/ui=1.2.3\n".into()),
    ]);
    let deps = Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    let ui = deps.iter().find(|d| d.name == "@acme/ui").unwrap();
    assert_eq!(
        ui.registry.as_ref().map(|r| r.recorded()),
        Some("https://npm.acme.dev")
    );
}

/// The registry of `name` in `file`, failing the test when it is missing.
fn python_registry(
    extraction: &patchula_manager::Extraction,
    file: &str,
    name: &str,
) -> Option<String> {
    extraction
        .dependencies
        .iter()
        .find(|d| d.file == file && d.name == name)
        .unwrap_or_else(|| panic!("{file} {name}"))
        .registry
        .as_ref()
        .map(|r| r.recorded().to_owned())
}

fn python_scan(files: &Files) -> patchula_manager::Extraction {
    let mut config = config();
    config.managers = vec![Manager::Pyproject];
    Scanner::new(&config).unwrap().extract(files).unwrap()
}

fn ambiguous(found: Option<String>) -> bool {
    found.is_some_and(|r| r.starts_with("ambiguous: "))
}

/// Whether a lookup for this registry fails: ambiguous, or something the
/// Count cannot read from rather than an index URL.
fn fails(found: Option<String>) -> bool {
    found.is_some_and(|r| !r.starts_with("https://"))
}

const ACME: &str = "https://pypi.acme.dev/simple";

fn uv_lock(package: &str, source: &str) -> String {
    format!(
        "version = 1\n[[package]]\nname = \"{package}\"\nversion = \"1.0.0\"\nsource = {source}\n"
    )
}

fn project(extra: &str) -> String {
    format!("[project]\nname = \"p\"\ndependencies = [\"acme-a>=1\"]\n{extra}")
}

#[test]
fn python_packages_come_from_what_their_lockfile_records() {
    let acme = "{ registry = \"https://pypi.acme.dev/simple\" }";
    let pypi = "{ registry = \"https://pypi.org/simple\" }";
    let files = read_files([
        // No index configured: PyPI, locked or not.
        ("plain/pyproject.toml".into(), project("")),
        ("plain-locked/pyproject.toml".into(), project("")),
        ("plain-locked/uv.lock".into(), uv_lock("acme-a", pypi)),
        // An index configured and no lockfile: PyPI or it, never a guess.
        (
            "unlocked/pyproject.toml".into(),
            project("[tool.uv]\nindex-url = \"https://pypi.acme.dev/simple\"\n"),
        ),
        // The lockfile decides, whatever the settings say.
        (
            "locked/pyproject.toml".into(),
            project("[tool.uv]\nextra-index-url = [\"https://pypi.acme.dev/simple\"]\n"),
        ),
        ("locked/uv.lock".into(), uv_lock("acme-a", acme)),
        // PyPI listed as an extra index configures nothing else.
        (
            "public/pyproject.toml".into(),
            project("[tool.uv]\nextra-index-url = [\"https://pypi.org/simple\"]\n"),
        ),
        // Inline arrays of tables are read like [[...]] ones.
        (
            "inline/pyproject.toml".into(),
            project("[tool.uv]\nindex = [{ name = \"acme\", url = \"https://pypi.acme.dev/simple\", default = true }]\n"),
        ),
        // uv pip's table and an override naming a URL configure too.
        (
            "uvpip/pyproject.toml".into(),
            project("[tool.uv.pip]\nindex-url = \"https://pypi.acme.dev/simple\"\n"),
        ),
        (
            "override/pyproject.toml".into(),
            project("[tool.uv]\noverride-dependencies = [\"acme-b @ https://files.acme.dev/acme_b-1.0-py3-none-any.whl\"]\n"),
        ),
        // A source from git, recorded so in the lockfile, is not looked up.
        (
            "git/pyproject.toml".into(),
            project("[tool.uv.sources]\nacme-a = { git = \"https://github.com/acme/a\" }\n"),
        ),
        (
            "git/uv.lock".into(),
            uv_lock("acme-a", "{ git = \"https://github.com/acme/a?rev=abc#abc\" }"),
        ),
        // A forked resolution recording two indexes is ambiguous.
        ("forked/pyproject.toml".into(), project("")),
        (
            "forked/uv.lock".into(),
            format!("{}[[package]]\nname = \"acme-a\"\nversion = \"1.0.0\"\nsource = {acme}\n", uv_lock("acme-a", pypi)),
        ),
        // Poetry: a legacy source in poetry.lock, and no source for PyPI.
        (
            "poetry/pyproject.toml".into(),
            "[tool.poetry.dependencies]\nacme-a = \"^1\"\nrequests = \"^2\"\n[[tool.poetry.source]]\nname = \"acme\"\nurl = \"https://pypi.acme.dev/simple\"\npriority = \"supplemental\"\n".into(),
        ),
        (
            "poetry/poetry.lock".into(),
            "[[package]]\nname = \"acme-a\"\nversion = \"1.0.0\"\n[package.source]\ntype = \"legacy\"\nurl = \"https://pypi.acme.dev/simple\"\nreference = \"acme\"\n[[package]]\nname = \"requests\"\nversion = \"2.31.0\"\n".into(),
        ),
        // Two lockfiles that disagree.
        (
            "both/pyproject.toml".into(),
            "[project]\nname = \"p\"\ndependencies = [\"acme-a>=1\"]\n[tool.poetry]\npackage-mode = false\n".into(),
        ),
        ("both/uv.lock".into(), uv_lock("acme-a", pypi)),
        (
            "both/poetry.lock".into(),
            "[[package]]\nname = \"acme-a\"\nversion = \"1.0.0\"\n[package.source]\ntype = \"legacy\"\nurl = \"https://pypi.acme.dev/simple\"\n".into(),
        ),
        // uv locks a workspace at its root; a member's own lock is stale.
        (
            "ws/pyproject.toml".into(),
            "[tool.uv.workspace]\nmembers = [\"./packages/*/\"]\n[tool.uv]\nindex-url = \"https://pypi.acme.dev/simple\"\n".into(),
        ),
        ("ws/uv.lock".into(), uv_lock("acme-a", acme)),
        ("ws/packages/lib/pyproject.toml".into(), project("")),
        ("ws/packages/lib/uv.lock".into(), uv_lock("acme-a", pypi)),
        // A lock above that belongs to another project is not this one's.
        ("other/uv.lock".into(), uv_lock("acme-a", pypi)),
        (
            "other/sub/pyproject.toml".into(),
            project("[tool.uv]\nindex-url = \"https://pypi.acme.dev/simple\"\n"),
        ),
    ]);
    let extraction = python_scan(&files);
    let registry = |file: &str, name: &str| python_registry(&extraction, file, name);
    let acme = Some(ACME.to_owned());
    assert_eq!(registry("plain/pyproject.toml", "acme-a"), None);
    assert_eq!(registry("plain-locked/pyproject.toml", "acme-a"), None);
    let unlocked = registry("unlocked/pyproject.toml", "acme-a");
    assert!(
        ambiguous(unlocked.clone()) && unlocked.is_some_and(|r| r.contains(ACME)),
        "unlocked"
    );
    assert_eq!(registry("locked/pyproject.toml", "acme-a"), acme);
    assert_eq!(registry("public/pyproject.toml", "acme-a"), None);
    for file in [
        "inline/pyproject.toml",
        "uvpip/pyproject.toml",
        "override/pyproject.toml",
        "forked/pyproject.toml",
        "both/pyproject.toml",
        "other/sub/pyproject.toml",
    ] {
        assert!(
            ambiguous(registry(file, "acme-a")),
            "{file}: {:?}",
            registry(file, "acme-a")
        );
    }
    assert!(
        extraction
            .dependencies
            .iter()
            .all(|d| d.file != "git/pyproject.toml")
    );
    assert!(
        extraction
            .skipped
            .iter()
            .any(|s| s.file == "git/pyproject.toml" && s.reason.contains("not a package index"))
    );
    assert_eq!(registry("poetry/pyproject.toml", "acme-a"), acme);
    assert_eq!(registry("poetry/pyproject.toml", "requests"), None);
    assert_eq!(registry("ws/packages/lib/pyproject.toml", "acme-a"), acme);
}

#[test]
fn python_settings_the_count_cannot_read_fail_every_lookup() {
    let lock = uv_lock("acme-a", "{ registry = \"https://pypi.acme.dev/simple\" }");
    let mut files = Files::new();
    for (dir, pyproject, extra) in [
        ("toml", project(""), Some(("uv.toml", "index-url = [\n"))),
        ("key", project("[tool.uv]\nsome-new-setting = true\n"), None),
        (
            "indexkey",
            project("[[tool.uv.index]]\nname = \"acme\"\nurl = \"https://pypi.acme.dev/simple\"\nsome-new-key = 1\n"),
            None,
        ),
        (
            "poetry",
            "[project]\nname = \"p\"\ndependencies = [\"acme-a>=1\"]\n[[tool.poetry.source]]\nname = \"acme\"\nurl = \"https://pypi.acme.dev/simple\"\npriority = \"some-new-priority\"\n".to_owned(),
            None,
        ),
        ("braces", "[tool.uv.workspace]\nmembers = [\"libs/{core,old}\"]\n".to_owned(), None),
        ("badlock", project(""), Some(("uv.lock", "version = [\n"))),
    ] {
        files.insert(format!("{dir}/pyproject.toml"), pyproject.into());
        if let Some((leaf, text)) = extra {
            files.insert(format!("{dir}/{leaf}"), text.into());
        }
        // A lockfile recording the package does not help either.
        files
            .entry(format!("{dir}/uv.lock"))
            .or_insert_with(|| lock.clone().into());
    }
    files.insert("braces/libs/core/pyproject.toml".into(), project("").into());
    let extraction = python_scan(&files);
    for dir in ["toml", "key", "indexkey", "poetry"] {
        let file = format!("{dir}/pyproject.toml");
        assert!(
            fails(python_registry(&extraction, &file, "acme-a")),
            "{dir}: {:?}",
            python_registry(&extraction, &file, "acme-a")
        );
    }
    assert!(fails(python_registry(
        &extraction,
        "braces/libs/core/pyproject.toml",
        "acme-a"
    )));
    // A lockfile that does not parse fails its manifest, with a warning.
    assert!(
        extraction
            .dependencies
            .iter()
            .all(|d| !d.file.starts_with("badlock/"))
    );
    assert!(
        extraction
            .warnings
            .iter()
            .any(|w| w.message.contains("badlock/pyproject.toml"))
    );
}

#[test]
fn python_index_files_are_read_and_secrets_never_recorded() {
    let mut config = config();
    config.managers = vec![Manager::Pyproject];
    // Only some manifests are selected; index files are read anyway.
    config.files = vec![patchula_config::FileSet {
        manager: Manager::Pyproject,
        paths: pats(&["services/**/pyproject.toml"]),
    }];
    let scanner = Scanner::new(&config).unwrap();
    for path in ["pyproject.toml", "uv.toml", "uv.lock", "poetry.lock"] {
        assert!(scanner.needs(path), "{path}");
    }
    let with_index = |url: &str| project(&format!("[tool.uv]\nindex-url = \"{url}\"\n"));
    let files = read_files([
        (
            "services/token/pyproject.toml".into(),
            with_index("https://ci:s3cret@pypi.acme.dev/simple?token=x"), // betterleaks:allow
        ),
        (
            "services/slash/pyproject.toml".into(),
            with_index("https://ci:pa/ss@pypi.acme.dev/simple"), // betterleaks:allow
        ),
        (
            "services/query/pyproject.toml".into(),
            with_index("https://pypi.acme.dev?token=s3cret"),
        ),
        (
            "services/links/pyproject.toml".into(),
            project("[tool.uv]\nfind-links = [\"wheels.acme.dev/x?token=s3cret\"]\n"),
        ),
        // A lockfile recording a URL with credentials.
        ("services/locked/pyproject.toml".into(), project("")),
        (
            "services/locked/uv.lock".into(),
            uv_lock(
                "acme-a",
                &format!(
                    "{{ registry = \"https://ci:{}@pypi.acme.dev/simple\" }}",
                    "s3".to_owned() + "cret"
                ),
            ),
        ),
    ]);
    let extraction = scanner.extract(&files).unwrap();
    for dep in &extraction.dependencies {
        let recorded = dep.registry.as_ref().map(|r| r.recorded()).unwrap_or("");
        for secret in ["s3cret", "token", "pa/ss", "ci:"] {
            assert!(!recorded.contains(secret), "{recorded}");
        }
    }
    let locked = python_registry(&extraction, "services/locked/pyproject.toml", "acme-a").unwrap();
    assert!(locked.contains("pypi.acme.dev"), "{locked}");
}

#[test]
fn python_packages_from_outside_an_index_are_skipped_with_a_reason() {
    let files = read_files([
        (
            "pyproject.toml".into(),
            "[project]\nname = \"app\"\ndependencies = [\"acme-wheel @ https://files.acme.dev/acme_wheel-1.0-py3-none-any.whl\"]\n[tool.poetry.dependencies]\ninternal = { git = \"https://github.com/acme/internal.git\" }\n".into(),
        ),
    ]);
    let extraction = python_scan(&files);
    for name in ["acme-wheel", "internal"] {
        assert!(
            extraction.dependencies.iter().all(|d| d.name != name),
            "{name}"
        );
        let skipped = extraction
            .skipped
            .iter()
            .find(|s| s.value == name)
            .unwrap_or_else(|| panic!("{name} not skipped"));
        assert!(
            skipped.reason.contains("not a package index"),
            "{}",
            skipped.reason
        );
    }
}

#[test]
fn a_toml_error_does_not_quote_the_line_it_is_on() {
    let files = read_files([(
        "pyproject.toml".into(),
        "[project]\nname = \"p\"\n[[tool.uv.index]]\nurl = \"https://ci:s3c\\qret@pypi.acme.dev/simple\"\n".into(), // betterleaks:allow
    )]);
    let extraction = python_scan(&files);
    assert!(!extraction.warnings.is_empty());
    for warning in &extraction.warnings {
        assert!(!warning.message.contains("s3c"), "{warning}");
    }
}

#[test]
fn pip_requirements_files_are_not_maintained_and_the_count_says_why() {
    let mut config = config();
    config.managers = vec![Manager::Pyproject];
    config.exclude = pats(&["vendor/**"]);
    let scanner = Scanner::new(&config).unwrap();
    assert!(!scanner.needs("requirements.txt"));
    let paths = [
        "requirements.txt",
        "app/requirements-dev.txt",
        "requirements/base.in",
        "vendor/requirements.txt",
        "pyproject.toml",
        "notes.txt",
    ];
    // Skipped, each with the reason, rather than a warning that would hold
    // back branch cleanup and automerge.
    let skipped = scanner.unsupported(paths);
    let files: Vec<&str> = skipped.iter().map(|s| s.file.as_str()).collect();
    assert_eq!(
        files,
        [
            "requirements.txt",
            "app/requirements-dev.txt",
            "requirements/base.in"
        ]
    );
    assert!(
        skipped[0].reason.contains("uv add -r requirements.txt"),
        "{}",
        skipped[0].reason
    );
    assert!(scanner.unsupported(["vendor/requirements.txt"]).is_empty());
    // Nothing is extracted from them, and nothing warns.
    let files = read_files([("requirements.txt".into(), "requests==2.31.0\n".into())]);
    let extraction = scanner.extract(&files).unwrap();
    assert!(extraction.dependencies.is_empty() && extraction.warnings.is_empty());
    // Without Python projects enabled, there is nothing to say.
    config.managers = vec![Manager::Npm];
    assert!(Scanner::new(&config).unwrap().unsupported(paths).is_empty());
}

#[test]
fn gems_come_from_their_gemfile_when_it_is_plain_else_their_lockfile() {
    let gemfile = |body: &str| format!("source \"https://rubygems.org\"\n{body}");
    let lock =
        |sections: &str| format!("{sections}\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n  acme-a\n");
    let acme_lock = lock(
        "GEM\n  remote: https://gems.acme.dev/\n  specs:\n    acme-a (1.0.0)\n\nGEM\n  remote: https://rubygems.org/\n  specs:\n    rake (13.0.0)\n",
    );
    let blocks = gemfile(
        "source \"https://gems.acme.dev\" do\n  gem \"acme-a\", \"~> 1.0\"\nend\ngem \"acme-b\", \"~> 1.0\", source: \"https://gems.acme.dev\"\ngem \"rake\", \"~> 13.0\"\n",
    );
    let files = read_files([
        // Plain lines and RubyGems alone: an unrecorded gem is RubyGems'.
        (
            "public/Gemfile".into(),
            gemfile(
                "gemspec\ngem \"rails\", \"~> 7.1\"\ngroup :test do\n  gem \"rspec\", \"~> 3.0\", require: false\nend\n",
            ),
        ),
        ("public/.bundle/config".into(), "---\nBUNDLE_PATH: \"vendor/bundle\"\nBUNDLE_BUILD__NOKOGIRI: \"--use-system-libraries\"\n".into()),
        // A plain Gemfile says where each gem comes from; a lock that
        // disagrees makes the gem's lookup fail.
        ("locked/Gemfile".into(), blocks.clone()),
        ("locked/Gemfile.lock".into(), acme_lock.clone()),
        ("unlocked/Gemfile".into(), blocks.clone()),
        ("stale/Gemfile".into(), blocks),
        (
            "stale/Gemfile.lock".into(),
            lock("GEM\n  remote: https://rubygems.org/\n  specs:\n    acme-a (1.0.0)\n"),
        ),
        // Two top-level sources: the lockfile decides; unrecorded gems fail.
        (
            "second/Gemfile".into(),
            gemfile(
                "source \"https://gems.acme.dev\"\ngem \"acme-a\", \"~> 1.0\"\ngem \"acme-b\", \"~> 1.0\"\ngem \"rake\", \"~> 13.0\"\n",
            ),
        ),
        ("second/Gemfile.lock".into(), acme_lock.clone()),
        // No source at all: Bundler fetches nothing.
        ("nosource/Gemfile".into(), "gem \"rake\", \"~> 13.0\"\n".into()),
        // A line the Count cannot read: the same.
        (
            "unread/Gemfile".into(),
            gemfile(
                "if ENV[\"CI\"]\n  gem \"acme-a\", \"~> 1.0\"\nend\ngem \"rake\", \"~> 13.0\"\ngem \"rails\", \"~> 7.1\"\n",
            ),
        ),
        ("unread/Gemfile.lock".into(), acme_lock.clone()),
        // A source a read line names still counts against a stale lock.
        (
            "unread-stale/Gemfile".into(),
            gemfile(
                "git_source(:acme) { |repo| \"https://git.acme.dev/#{repo}\" }\ngem \"acme-a\", \"~> 1.0\", source: \"https://gems.acme.dev\"\n",
            ),
        ),
        (
            "unread-stale/Gemfile.lock".into(),
            lock("GEM\n  remote: https://rubygems.org/\n  specs:\n    acme-a (1.0.0)\n"),
        ),
        (
            "env/Gemfile".into(),
            "source ENV.fetch(\"GEM_SOURCE\")\ngem \"rails\", \"~> 7.1\"\n".into(),
        ),
        // A credential in a source never reaches a report.
        (
            "secret/Gemfile".into(),
            gemfile("source \"https://bot:s3cr3t@gems.acme.dev\"\ngem \"acme-a\", \"~> 1.0\"\n"),
        ),
        // Bundler settings that could move any gem fail every lookup.
        ("mirror/Gemfile".into(), gemfile("gem \"rake\", \"~> 13.0\"\n")),
        ("mirror/Gemfile.lock".into(), acme_lock.clone()),
        (
            "mirror/.bundle/config".into(),
            "---\nBUNDLE_MIRROR__HTTPS://RUBYGEMS__ORG/: \"https://gems.acme.dev\"\n".into(),
        ),
        ("symlink/Gemfile".into(), gemfile("gem \"rake\", \"~> 13.0\"\n")),
        (
            "symlink/.bundle/config".into(),
            UNREAD.into(),
        ),
        // From git, by option or as the lockfile records.
        (
            "git/Gemfile".into(),
            gemfile(
                "gem \"acme-a\", \"~> 1.0\", git: \"https://github.com/acme/a\"\ngem \"acme-b\", \"~> 1.0\"\n",
            ),
        ),
        (
            "git/Gemfile.lock".into(),
            lock(
                "GIT\n  remote: https://github.com/acme/b\n  revision: abc\n  specs:\n    acme-b (1.0.0)\n",
            ),
        ),
    ]);
    let mut config = config();
    config.managers = vec![Manager::Bundler];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let registry = |file: &str, name: &str| {
        extraction
            .dependencies
            .iter()
            .find(|d| d.file == file && d.name == name)
            .unwrap_or_else(|| panic!("{file} {name}"))
            .registry
            .as_ref()
            .map(|r| r.recorded().to_owned())
    };
    let acme = Some("https://gems.acme.dev".to_owned());
    let ambiguous = |found: Option<String>| found.is_some_and(|r| r.starts_with("ambiguous: "));
    assert_eq!(registry("public/Gemfile", "rails"), None);
    assert_eq!(registry("public/Gemfile", "rspec"), None);
    assert!(ambiguous(registry("stale/Gemfile", "acme-a")));
    assert_eq!(registry("stale/Gemfile", "acme-b"), acme);
    for file in ["locked/Gemfile", "unlocked/Gemfile"] {
        assert_eq!(registry(file, "acme-a"), acme, "{file}");
        assert_eq!(registry(file, "acme-b"), acme, "{file}");
        assert_eq!(registry(file, "rake"), None, "{file}");
    }
    assert_eq!(registry("second/Gemfile", "acme-a"), acme);
    assert_eq!(registry("second/Gemfile", "rake"), None);
    assert!(ambiguous(registry("second/Gemfile", "acme-b")));
    assert!(fails(registry("nosource/Gemfile", "rake")));
    assert_eq!(registry("unread/Gemfile", "acme-a"), acme);
    assert_eq!(registry("unread/Gemfile", "rake"), None);
    assert!(registry("unread/Gemfile", "rails").is_some_and(|r| r.contains("cannot read")));
    assert!(ambiguous(registry("unread-stale/Gemfile", "acme-a")));
    assert!(registry("env/Gemfile", "rails").is_some_and(|r| r.contains("cannot read")));
    let secret = registry("secret/Gemfile", "acme-a").unwrap();
    assert!(
        ambiguous(Some(secret.clone())) && !secret.contains("s3cr3t"),
        "{secret}"
    );
    assert!(fails(registry("mirror/Gemfile", "rake")));
    assert!(registry("mirror/Gemfile", "rake").is_some_and(|r| r.contains("does not follow")));
    assert!(registry("symlink/Gemfile", "rake").is_some_and(|r| r.contains("cannot read")));
    for name in ["acme-a", "acme-b"] {
        assert!(
            extraction
                .dependencies
                .iter()
                .all(|d| !(d.file == "git/Gemfile" && d.name == name))
        );
        assert!(
            extraction
                .skipped
                .iter()
                .any(|s| s.file == "git/Gemfile" && s.value == name)
        );
    }
}

#[test]
fn composer_packages_come_from_their_lockfile_or_their_repositories_in_order() {
    let manifest = |extra: &str| {
        format!(
            "{{\n  \"require\": {{\n    \"psr/log\": \"^3.0\",\n    \"acme/a\": \"^1.0\",\n    \"acme/b\": \"^1.0\",\n    \"acme/c\": \"^1.0\",\n    \"acme/d\": \"^1.0\"\n  }}{extra}\n}}\n"
        )
    };
    let package =
        |name: &str, rest: &str| format!("{{\"name\": \"{name}\", \"version\": \"1.0.0\"{rest}}}");
    let packagist = ", \"notification-url\": \"https://packagist.org/downloads/\"";
    let lock = format!(
        "{{\"packages\": [{}, {}, {}, {}]}}",
        package("psr/log", packagist),
        package(
            "acme/a",
            ", \"notification-url\": \"https://bot:s3cr3t@repo.acme.dev/downloads/\""
        ),
        package(
            "acme/c",
            ", \"source\": {\"type\": \"git\", \"url\": \"https://github.com/acme/c.git\"}"
        ),
        package(
            "acme/d",
            ", \"dist\": {\"type\": \"path\", \"url\": \"packages/d\"}"
        ),
    );
    let private = ",\n  \"repositories\": [{\"type\": \"composer\", \"url\": \"https://bot:s3cr3t@repo.acme.dev\"}]";
    let files = read_files([
        ("plain/composer.json".into(), manifest("")),
        // Composer's schema refuses an entry without a type.
        (
            "enabled/composer.json".into(),
            manifest(",\n  \"repositories\": [{\"packagist.org\": true}]"),
        ),
        // An object's repositories in the file's order, whatever their keys.
        (
            "keyed/composer.json".into(),
            manifest(
                ",\n  \"repositories\": {\"zeta\": {\"type\": \"composer\", \"url\": \"https://z.acme.dev\"}, \"alpha\": {\"type\": \"composer\", \"url\": \"https://a.acme.dev\"}}",
            ),
        ),
        // `"name": false` turns off only an entry of that name after it.
        (
            "disabled-after/composer.json".into(),
            manifest(
                ",\n  \"repositories\": {\"off\": {\"zeta\": false}, \"zeta\": {\"type\": \"composer\", \"url\": \"https://z.acme.dev\"}, \"alpha\": {\"type\": \"composer\", \"url\": \"https://a.acme.dev\"}}",
            ),
        ),
        (
            "disabled-before/composer.json".into(),
            manifest(
                ",\n  \"repositories\": {\"zeta\": {\"type\": \"composer\", \"url\": \"https://z.acme.dev\"}, \"off\": {\"zeta\": false}}",
            ),
        ),
        // Of a field given twice the last counts, as `json_decode` reads it;
        // Composer's schema refuses a field that is not a list or an object.
        (
            "repeated/composer.json".into(),
            manifest(
                ",\n  \"repositories\": null,\n  \"repositories\": [{\"type\": \"composer\", \"url\": \"https://z.acme.dev\"}]",
            ),
        ),
        (
            "repeated-null/composer.json".into(),
            manifest(
                ",\n  \"repositories\": [{\"type\": \"composer\", \"url\": \"https://z.acme.dev\"}],\n  \"repositories\": null",
            ),
        ),
        (
            "scalar/composer.json".into(),
            manifest(",\n  \"repositories\": \"https://z.acme.dev\""),
        ),
        // A repository on a packagist.org subdomain turns the default off.
        (
            "subdomain/composer.json".into(),
            manifest(
                ",\n  \"repositories\": [{\"type\": \"composer\", \"url\": \"https://mirror.packagist.org\"}]",
            ),
        ),
        // A note naming a path never reads as a list of repositories.
        (
            "composer: https:/repo.acme.dev/composer.json".into(),
            manifest(",\n  // a comment\n  \"name\": \"acme/app\""),
        ),
        ("private/composer.json".into(), manifest(private)),
        ("private/composer.lock".into(), lock.clone()),
        (
            "off/composer.json".into(),
            manifest(",\n  \"repositories\": {\"packagist.org\": false}"),
        ),
        ("off/composer.lock".into(), lock.clone()),
        // Composer reads strict JSON.
        (
            "comments/composer.json".into(),
            manifest(",\n  // a comment\n  \"name\": \"acme/app\""),
        ),
        ("broken/composer.json".into(), manifest("")),
        ("broken/composer.lock".into(), "{\"packages\": {}}".into()),
        // `--no-dev` writes a null packages-dev.
        ("nodev/composer.json".into(), manifest("")),
        (
            "nodev/composer.lock".into(),
            format!(
                "{{\"packages\": [{}], \"packages-dev\": null}}",
                package("psr/log", packagist)
            ),
        ),
        // An inline package, even one whose data claims Packagist, and an
        // artifact are not looked up.
        (
            "inline/composer.json".into(),
            manifest(
                ",\n  \"repositories\": [{\"type\": \"package\", \"package\": {\"name\": \"Acme/A\", \"version\": \"1.0.0\"}}]",
            ),
        ),
        (
            "inline/composer.lock".into(),
            format!(
                "{{\"packages\": [{}, {}]}}",
                package("acme/a", packagist),
                package(
                    "acme/b",
                    ", \"dist\": {\"type\": \"zip\", \"url\": \"/srv/artifacts/b.zip\"}, \"notification-url\": \"https://packagist.org/downloads/\""
                ),
            ),
        ),
        // Packagist with a filter takes the default's place; a Composer
        // plugin and the merge plugin leave unrecorded packages to the lock.
        (
            "filtered/composer.json".into(),
            manifest(
                ",\n  \"repositories\": [{\"type\": \"composer\", \"url\": \"https://repo.packagist.org\", \"exclude\": [\"acme/*\"]}]",
            ),
        ),
        ("plugin/composer.json".into(), manifest("")),
        (
            "plugin/composer.lock".into(),
            format!(
                "{{\"packages\": [{}]}}",
                package(
                    "acme/plugin",
                    ", \"type\": \"composer-plugin\", \"notification-url\": \"https://packagist.org/downloads/\""
                )
            ),
        ),
        (
            "merge/composer.json".into(),
            manifest(
                ",\n  \"extra\": {\"merge-plugin\": {\"include\": [\"modules/*/composer.json\"]}}",
            ),
        ),
        // Repositories in order, filtered, canonical or not.
        (
            "only/composer.json".into(),
            manifest(
                ",\n  \"repositories\": [{\"type\": \"composer\", \"url\": \"https://repo.acme.dev/\", \"only\": [\"acme/*\"]}]",
            ),
        ),
        (
            "merging/composer.json".into(),
            manifest(
                ",\n  \"repositories\": [{\"type\": \"composer\", \"url\": \"https://repo.acme.dev\", \"canonical\": false}]",
            ),
        ),
        (
            "alone/composer.json".into(),
            manifest(
                ",\n  \"repositories\": {\"acme\": {\"type\": \"composer\", \"url\": \"https://repo.acme.dev\"}, \"packagist.org\": false}",
            ),
        ),
        (
            "packagist-first/composer.json".into(),
            manifest(
                ",\n  \"repositories\": [{\"type\": \"composer\", \"url\": \"https://repo.packagist.org\"}, {\"type\": \"composer\", \"url\": \"https://repo.acme.dev\"}]",
            ),
        ),
        // A VCS repository may provide any package the filters let it.
        (
            "vcs/composer.json".into(),
            manifest(
                ",\n  \"repositories\": [{\"type\": \"vcs\", \"url\": \"https://github.com/acme/a\", \"only\": [\"acme/a\"]}]",
            ),
        ),
        // A path repository provides the packages its folders name.
        (
            "path/composer.json".into(),
            manifest(",\n  \"repositories\": [{\"type\": \"path\", \"url\": \"packages/*\"}]"),
        ),
        (
            "path/packages/d/composer.json".into(),
            "{\"name\": \"Acme/D\"}\n".into(),
        ),
        // A package the lock records from another registry is looked up in
        // the project's repositories, Packagist left out.
        (
            "recorded/composer.json".into(),
            manifest(
                ",\n  \"repositories\": [{\"type\": \"composer\", \"url\": \"https://repo.acme.dev\"}]",
            ),
        ),
        (
            "recorded/composer.lock".into(),
            format!(
                "{{\"packages\": [{}]}}",
                package(
                    "acme/a",
                    ", \"notification-url\": \"https://repo.acme.dev/downloads/\""
                )
            ),
        ),
        // Composer ignores a lock its config turns off.
        (
            "lockoff/composer.json".into(),
            manifest(",\n  \"config\": {\"lock\": false}"),
        ),
        ("lockoff/composer.lock".into(), "not json".into()),
    ]);
    let mut config = config();
    config.managers = vec![Manager::Composer];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let found = |file: &str, name: &str| {
        extraction
            .dependencies
            .iter()
            .find(|d| d.file == file && d.name == name)
            .map(|d| d.registry.as_ref().map(|r| r.recorded().to_owned()))
    };
    let registry =
        |file: &str, name: &str| found(file, name).unwrap_or_else(|| panic!("{file} {name}"));
    for name in ["psr/log", "acme/a", "acme/b"] {
        assert_eq!(registry("plain/composer.json", name), None, "{name}");
        assert!(fails(registry("enabled/composer.json", name)), "{name}");
    }
    let packagist = "https://repo.packagist.org";
    assert_eq!(
        registry("keyed/composer.json", "psr/log").as_deref(),
        Some(format!("composer: https://z.acme.dev, https://a.acme.dev, {packagist}").as_str())
    );
    assert_eq!(
        registry("disabled-after/composer.json", "psr/log").as_deref(),
        Some(format!("composer: https://a.acme.dev, {packagist}").as_str())
    );
    assert_eq!(
        registry("disabled-before/composer.json", "psr/log").as_deref(),
        Some(format!("composer: https://z.acme.dev, {packagist}").as_str())
    );
    assert_eq!(
        registry("repeated/composer.json", "psr/log").as_deref(),
        Some(format!("composer: https://z.acme.dev, {packagist}").as_str())
    );
    for file in ["repeated-null/composer.json", "scalar/composer.json"] {
        assert!(fails(registry(file, "psr/log")), "{file}");
    }
    assert_eq!(
        registry("subdomain/composer.json", "psr/log").as_deref(),
        Some("https://mirror.packagist.org")
    );
    let note = registry("composer: https:/repo.acme.dev/composer.json", "psr/log").unwrap();
    assert!(
        !note.starts_with(patchula_config::COMPOSER) && fails(Some(note.clone())),
        "{note}"
    );
    for file in ["private/composer.json", "off/composer.json"] {
        // The lock says Packagist.
        assert_eq!(registry(file, "psr/log"), None, "{file}");
        // A repository the Count cannot read comes first.
        for name in ["acme/a", "acme/b"] {
            let found = registry(file, name).unwrap();
            assert!(
                fails(Some(found.clone())) && !found.contains("s3cr3t"),
                "{found}"
            );
        }
        for name in ["acme/c", "acme/d"] {
            assert!(found(file, name).is_none(), "{file} {name}");
            assert!(
                extraction
                    .skipped
                    .iter()
                    .any(|s| s.file == file && s.value == name),
                "{file} {name}"
            );
        }
    }
    assert_eq!(registry("nodev/composer.json", "psr/log"), None);
    for name in ["acme/a", "acme/b"] {
        assert!(found("inline/composer.json", name).is_none(), "{name}");
    }
    // Packagist excludes it, and nothing else may provide it.
    assert_eq!(registry("filtered/composer.json", "psr/log"), None);
    assert!(fails(registry("filtered/composer.json", "acme/a")));
    for file in ["plugin/composer.json", "merge/composer.json"] {
        assert!(fails(registry(file, "acme/a")), "{file}");
    }
    let acme = "https://repo.acme.dev";
    assert_eq!(registry("only/composer.json", "psr/log"), None);
    assert_eq!(
        registry("only/composer.json", "acme/a").as_deref(),
        Some(format!("composer: {acme}, https://repo.packagist.org").as_str())
    );
    assert_eq!(
        registry("merging/composer.json", "psr/log").as_deref(),
        Some(format!("composer: {acme} (not canonical), https://repo.packagist.org").as_str())
    );
    assert_eq!(
        registry("alone/composer.json", "psr/log").as_deref(),
        Some(acme)
    );
    // The packagist.org repository replaces the default one, in its place.
    assert_eq!(
        registry("packagist-first/composer.json", "acme/a").as_deref(),
        Some(format!("composer: https://repo.packagist.org, {acme}").as_str())
    );
    assert!(fails(registry("vcs/composer.json", "acme/a")));
    assert_eq!(registry("vcs/composer.json", "acme/b"), None);
    assert!(found("path/composer.json", "acme/d").is_none());
    assert_eq!(registry("path/composer.json", "acme/a"), None);
    assert_eq!(
        registry("recorded/composer.json", "acme/a").as_deref(),
        Some(acme)
    );
    assert_eq!(
        registry("recorded/composer.json", "acme/b").as_deref(),
        Some(format!("composer: {acme}, https://repo.packagist.org").as_str())
    );
    assert_eq!(registry("lockoff/composer.json", "acme/a"), None);
    for file in ["comments/composer.json", "broken/composer.json"] {
        for name in ["psr/log", "acme/a"] {
            assert!(
                registry(file, name).is_some_and(|r| r.contains("cannot read")),
                "{file} {name}"
            );
        }
    }
}

#[test]
fn nuget_packages_come_from_every_enabled_source_or_as_source_mapping_says() {
    let project = |packages: &[&str]| {
        let items: String = packages
            .iter()
            .map(|p| format!("    <PackageReference Include=\"{p}\" Version=\"1.0.0\" />\n"))
            .collect();
        format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n{items}  </ItemGroup>\n</Project>\n"
        )
    };
    let nuget_config = |body: &str| {
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<configuration>\n{body}\n</configuration>\n"
        )
    };
    let sources = |extra: &str| {
        format!(
            "<packageSources>\n<clear />\n<add key=\"nuget.org\" value=\"https://api.nuget.org/v3/index.json\" />\n{extra}</packageSources>"
        )
    };
    let acme = "<add key=\"Acme\" value=\"https://nuget.acme.dev/v3/index.json\" />\n";
    let mapping = "<packageSourceMapping>\n<packageSource key=\"nuget.org\"><package pattern=\"*\" /><package pattern=\"Acme.Public\" /></packageSource>\n<packageSource key=\"Acme\"><package pattern=\"Acme.*\" /></packageSource>\n</packageSourceMapping>";
    let packages = ["Newtonsoft.Json", "Acme.Lib", "Acme.Public"];
    let files = read_files([
        ("none/App.csproj".into(), project(&packages)),
        ("public/nuget.config".into(), nuget_config(&sources(""))),
        ("public/App.csproj".into(), project(&packages)),
        ("unmapped/NuGet.Config".into(), nuget_config(&sources(acme))),
        ("unmapped/App.csproj".into(), project(&packages)),
        (
            "mapped/nuget.config".into(),
            nuget_config(&format!("{}\n{mapping}", sources(acme))),
        ),
        ("mapped/App.csproj".into(), project(&packages)),
        // A closer config's clear drops the sources above it; the mapping
        // above still holds, so a package mapped to a dropped source has
        // none.
        ("mapped/cleared/nuget.config".into(), nuget_config(&sources(""))),
        ("mapped/cleared/App.csproj".into(), project(&packages)),
        (
            "disabled/nuget.config".into(),
            nuget_config(&format!(
                "{}\n<disabledPackageSources><add key=\"acme\" value=\"true\" /></disabledPackageSources>",
                sources(acme)
            )),
        ),
        ("disabled/App.csproj".into(), project(&packages)),
        // Central versions above a project whose config adds a source.
        (
            "central/Directory.Packages.props".into(),
            "<Project>\n  <ItemGroup>\n    <PackageVersion Include=\"Newtonsoft.Json\" Version=\"13.0.1\" />\n  </ItemGroup>\n</Project>\n".into(),
        ),
        ("central/app/nuget.config".into(), nuget_config(&sources(acme))),
        ("central/app/App.csproj".into(), project(&[])),
        // A config below a central props joins its sources even where the
        // projects under it opt out of central package management, as
        // Arcade's eng/common/internal does: the opt-out cannot be proven
        // to keep every restore there off the shared file.
        (
            "opted/Directory.Packages.props".into(),
            "<Project>\n  <ItemGroup>\n    <PackageVersion Include=\"Newtonsoft.Json\" Version=\"13.0.1\" />\n  </ItemGroup>\n</Project>\n".into(),
        ),
        ("opted/eng/common/internal/nuget.config".into(), nuget_config(&sources(acme))),
        (
            "opted/eng/common/internal/Directory.Build.props".into(),
            "<Project>\n  <PropertyGroup>\n    <ImportDirectoryPackagesProps>false</ImportDirectoryPackagesProps>\n  </PropertyGroup>\n</Project>\n".into(),
        ),
        ("opted/eng/common/internal/Sub.csproj".into(), project(&[])),
        // Sections and names the Count does not know.
        (
            "fallback/nuget.config".into(),
            nuget_config("<fallbackPackageFolders><add key=\"f\" value=\"/packages\" /></fallbackPackageFolders>"),
        ),
        ("fallback/App.csproj".into(), project(&packages)),
        ("spelled/NUGET.CONFIG".into(), nuget_config(&sources(""))),
        ("spelled/App.csproj".into(), project(&packages)),
        // A private default with nuget.org for some prefixes, in one config.
        (
            "private-default/nuget.config".into(),
            nuget_config(&format!(
                "{}\n<packageSourceMapping><packageSource key=\"Acme\"><package pattern=\"*\" /></packageSource><packageSource key=\"nuget.org\"><package pattern=\"Newtonsoft.*\" /></packageSource></packageSourceMapping>",
                sources(acme)
            )),
        ),
        ("private-default/App.csproj".into(), project(&packages)),
        // Mappings in two configs are not merged.
        (
            "two-mappings/nuget.config".into(),
            nuget_config(&format!("{}\n{mapping}", sources(acme))),
        ),
        (
            "two-mappings/app/nuget.config".into(),
            nuget_config("<packageSourceMapping><packageSource key=\"nuget.org\"><package pattern=\"Acme.Lib\" /></packageSource></packageSourceMapping>"),
        ),
        ("two-mappings/app/App.csproj".into(), project(&packages)),
        // A clear in a closer mapping can turn NuGet's mapping off.
        (
            "mapping-clear/nuget.config".into(),
            nuget_config(&format!(
                "{}\n<packageSourceMapping><packageSource key=\"nuget.org\"><package pattern=\"*\" /></packageSource></packageSourceMapping>",
                sources(acme)
            )),
        ),
        (
            "mapping-clear/app/nuget.config".into(),
            nuget_config("<packageSourceMapping><clear /></packageSourceMapping>"),
        ),
        ("mapping-clear/app/App.csproj".into(), project(&packages)),
        // What NuGet reads differently from the Count fails.
        (
            "removed/nuget.config".into(),
            nuget_config("<packageSources><remove key=\"Acme\" /></packageSources>"),
        ),
        ("removed/App.csproj".into(), project(&packages)),
        (
            "star/nuget.config".into(),
            nuget_config(&format!(
                "{}\n<packageSourceMapping><packageSource key=\"nuget.org\"><package pattern=\"*\" /></packageSource><packageSource key=\"Acme\"><package pattern=\"Acme*Internal\" /></packageSource></packageSourceMapping>",
                sources(acme)
            )),
        ),
        ("star/App.csproj".into(), project(&packages)),
        (
            "collision/nuget.config".into(),
            nuget_config(&format!(
                "{}\n<packageSourceMapping><packageSource key=\"nuget.org\"><package pattern=\"*\" /><package pattern=\"Acme.Lib\" /></packageSource><packageSource key=\"Acme\"><package pattern=\"Acme.Lib*\" /></packageSource></packageSourceMapping>",
                sources(acme)
            )),
        ),
        ("collision/App.csproj".into(), project(&packages)),
        // A source with credentials in its URL, a v2 feed, and a v3 feed
        // its protocol version marks.
        (
            "secret/nuget.config".into(),
            nuget_config(&sources(
                "<add key=\"Acme\" value=\"https://bot:s3cr3t@nuget.acme.dev/v3/index.json\" />\n",
            )),
        ),
        ("secret/App.csproj".into(), project(&packages)),
        (
            "v2/nuget.config".into(),
            nuget_config(&sources("<add key=\"Acme\" value=\"https://nuget.acme.dev/api/v2\" />\n")),
        ),
        ("v2/App.csproj".into(), project(&packages)),
        (
            "v3/nuget.config".into(),
            nuget_config(
                "<packageSources>\n<clear />\n<add key=\"Acme\" value=\"https://nuget.acme.dev/feed\" protocolVersion=\"3\" />\n</packageSources>",
            ),
        ),
        ("v3/App.csproj".into(), project(&packages)),
        // A key added again in a closer config takes its value.
        ("rekeyed/nuget.config".into(), nuget_config(&sources(acme))),
        (
            "rekeyed/app/nuget.config".into(),
            nuget_config(
                "<packageSources><add key=\"acme\" value=\"https://nuget.acme.dev/other/index.json\" /></packageSources>",
            ),
        ),
        ("rekeyed/app/App.csproj".into(), project(&packages)),
        // A tool manifest restores from any folder below its own.
        (
            "tools/.config/dotnet-tools.json".into(),
            "{\"version\": 1, \"isRoot\": true, \"tools\": {\"dotnet-ef\": {\"version\": \"8.0.0\", \"commands\": [\"dotnet-ef\"]}}}".into(),
        ),
        ("tools/src/nuget.config".into(), nuget_config(&sources(acme))),
    ]);
    let mut config = config();
    config.managers = vec![Manager::Nuget];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let registry = |file: &str, name: &str| {
        extraction
            .dependencies
            .iter()
            .find(|d| d.file == file && d.name == name)
            .unwrap_or_else(|| panic!("{file} {name}"))
            .registry
            .as_ref()
            .map(|r| r.recorded().to_owned())
    };
    for file in ["none/App.csproj", "public/App.csproj"] {
        for name in packages {
            assert_eq!(registry(file, name), None, "{file} {name}");
        }
    }
    let org = "https://api.nuget.org/v3/index.json";
    let feed = "https://nuget.acme.dev/v3/index.json";
    let merged = format!("merged: {org}, {feed}");
    for name in packages {
        assert_eq!(
            registry("unmapped/App.csproj", name).as_deref(),
            Some(merged.as_str()),
            "{name}"
        );
        // The disabled source does not count.
        assert_eq!(registry("disabled/App.csproj", name), None, "{name}");
        assert_eq!(
            registry("v3/App.csproj", name).as_deref(),
            Some("https://nuget.acme.dev/feed"),
            "{name}"
        );
        assert_eq!(
            registry("rekeyed/app/App.csproj", name).as_deref(),
            Some(format!("merged: {org}, https://nuget.acme.dev/other/index.json").as_str()),
            "{name}"
        );
        for file in [
            "secret/App.csproj",
            "v2/App.csproj",
            "two-mappings/app/App.csproj",
            "mapping-clear/app/App.csproj",
            "removed/App.csproj",
            "star/App.csproj",
            "collision/App.csproj",
        ] {
            let found = registry(file, name);
            assert!(
                fails(found.clone()) && !found.as_deref().unwrap().contains("s3cr3t"),
                "{file} {name} {found:?}"
            );
        }
    }
    assert_eq!(registry("mapped/App.csproj", "Newtonsoft.Json"), None);
    assert_eq!(registry("mapped/App.csproj", "Acme.Public"), None);
    assert_eq!(
        registry("mapped/App.csproj", "Acme.Lib").as_deref(),
        Some(feed)
    );
    assert_eq!(
        registry("mapped/cleared/App.csproj", "Newtonsoft.Json"),
        None
    );
    assert!(fails(registry("mapped/cleared/App.csproj", "Acme.Lib")));
    assert_eq!(
        registry("private-default/App.csproj", "Newtonsoft.Json"),
        None
    );
    for name in ["Acme.Lib", "Acme.Public"] {
        assert_eq!(
            registry("private-default/App.csproj", name).as_deref(),
            Some(feed),
            "{name}"
        );
    }
    // A shared file or tool manifest restores where the sources differ.
    assert!(fails(registry(
        "central/Directory.Packages.props",
        "Newtonsoft.Json"
    )));
    // The internal config's private source joins.
    assert!(fails(registry(
        "opted/Directory.Packages.props",
        "Newtonsoft.Json"
    )));
    assert!(fails(registry(
        "tools/.config/dotnet-tools.json",
        "dotnet-ef"
    )));
    for file in ["fallback/App.csproj", "spelled/App.csproj"] {
        assert!(fails(registry(file, "Newtonsoft.Json")), "{file}");
    }

    // An MSBuild property that sets restore sources fails every lookup.
    let mut overridden = files.clone();
    overridden.insert(
        "Directory.Build.props".into(),
        // Written with a character reference, as an attribute value.
        "<Project><Target Name=\"T\"><CreateProperty Value=\"https://nuget.acme.dev/v3/index.json\"><Output TaskParameter=\"Value\" PropertyName=\"Restore&#83;ources\" /></CreateProperty></Target></Project>\n".into(),
    );
    let extraction = Scanner::new(&config).unwrap().extract(&overridden).unwrap();
    let dep = extraction
        .dependencies
        .iter()
        .find(|d| d.file == "public/App.csproj" && d.name == "Newtonsoft.Json")
        .unwrap();
    assert!(
        fails(dep.registry.as_ref().map(|r| r.recorded().to_owned())),
        "{:?}",
        dep.registry
    );
}

/// The registry the Count gives `name` from `file` when a repository holds
/// `files`.
fn registry_of(manager: Manager, files: &[(&str, &str)], file: &str, name: &str) -> Option<String> {
    let files: Files = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), fixture(text)))
        .collect();
    let mut config = config();
    config.managers = vec![manager];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    extraction
        .dependencies
        .iter()
        .find(|d| d.file == file && d.name == name)
        .unwrap_or_else(|| panic!("{file} {name}"))
        .registry
        .as_ref()
        .map(|r| r.recorded().to_owned())
}

#[test]
fn maven_lookups_fail_when_any_build_file_names_another_repository() {
    let pom = |extra: &str| {
        format!(
            "<project><modelVersion>4.0.0</modelVersion>{extra}<dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>"
        )
    };
    let lookup =
        |files: &[(&str, &str)]| registry_of(Manager::Maven, files, "pom.xml", "com.acme:lib");
    let plain = pom("");
    assert_eq!(lookup(&[("pom.xml", &plain)]), None);
    let central = pom(
        "<repositories><repository><id>central</id><url>https://repo1.maven.org/maven2/</url></repository></repositories>",
    );
    assert_eq!(lookup(&[("pom.xml", &central)]), None);
    let deploys = pom(
        "<distributionManagement><repository><id>acme</id><url>https://repo.acme.dev/releases</url></repository></distributionManagement>",
    );
    assert_eq!(lookup(&[("pom.xml", &deploys)]), None);
    // A plugin's setting named repository is not a repository.
    let configured = pom(
        "<build><plugins><plugin><groupId>org.acme</groupId><artifactId>release</artifactId><version>1</version><configuration><repository>releases</repository></configuration></plugin></plugins></build>",
    );
    assert_eq!(lookup(&[("pom.xml", &configured)]), None);
    let private = pom(
        "<repositories><repository><id>acme</id><url>https://bot:s3cr3t@repo.acme.dev/maven</url></repository></repositories>", // betterleaks:allow
    );
    let profile = pom(
        "<profiles><profile><id>ci</id><repositories><repository><id>acme</id><url>https://repo.acme.dev/maven</url></repository></repositories></profile></profiles>",
    );
    let property = pom(
        "<repositories><repository><id>acme</id><url>${acme.url}</url></repository></repositories>",
    );
    let modules = pom("<modules><module>alt/build-pom.xml</module></modules>");
    let relative_parent = pom(
        "<parent><groupId>com.acme</groupId><artifactId>base</artifactId><version>1</version><relativePath>base.pom</relativePath></parent>",
    );
    let mirror = "<settings><mirrors><mirror><id>acme</id><mirrorOf>*</mirrorOf><url>https://repo.acme.dev/maven</url></mirror></mirrors></settings>";
    // A template or test POM, such as an archetype's, is no build POM: its
    // repository does not count and its dependencies are not extracted.
    for template in [
        "streams/quickstart/java/src/main/resources/archetype-resources/pom.xml",
        "src/test/resources/projects/basic/pom.xml",
        "plugin/src/it/simple/pom.xml",
        "src/test/pom.xml",
        "src/integration-test/pom.xml",
    ] {
        let files: Files = [("pom.xml", plain.as_str()), (template, private.as_str())]
            .into_iter()
            .map(|(path, text)| (path.to_owned(), fixture(text)))
            .collect();
        let mut config = config();
        config.managers = vec![Manager::Maven];
        let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
        let mut found: Vec<_> = extraction
            .dependencies
            .iter()
            .map(|d| (d.file.as_str(), d.registry.is_some()))
            .collect();
        found.sort();
        assert_eq!(found, [("pom.xml", false)], "{template}");
    }
    // One that the build names as a module is one of its POMs after all.
    let template_module = pom("<modules><module>src/it/simple</module></modules>");
    let files: Files = [
        ("pom.xml", template_module.as_str()),
        ("src/it/simple/pom.xml", private.as_str()),
    ]
    .into_iter()
    .map(|(path, text)| (path.to_owned(), fixture(text)))
    .collect();
    let mut config = config();
    config.managers = vec![Manager::Maven];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let mut found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            (
                d.file.as_str(),
                fails(d.registry.as_ref().map(|r| r.recorded().to_owned())),
            )
        })
        .collect();
    found.sort();
    assert_eq!(found, [("pom.xml", true), ("src/it/simple/pom.xml", true)]);
    // So is the parent such a module finds at Maven's default `../pom.xml`
    // when its `<parent>` names no `<relativePath>`: its repository fails the
    // build's lookups. (`test` folders are excluded from extraction by
    // default, so only the root POM's dependencies are listed.)
    let test_module = pom("<modules><module>src/test/app</module></modules>");
    let child = pom(
        "<parent><groupId>com.acme</groupId><artifactId>base</artifactId><version>1</version></parent>",
    );
    let files: Files = [
        ("pom.xml", test_module.as_str()),
        ("src/test/app/pom.xml", child.as_str()),
        ("src/test/pom.xml", private.as_str()),
    ]
    .into_iter()
    .map(|(path, text)| (path.to_owned(), fixture(text)))
    .collect();
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let mut found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            (
                d.file.as_str(),
                fails(d.registry.as_ref().map(|r| r.recorded().to_owned())),
            )
        })
        .collect();
    found.sort();
    assert_eq!(found, [("pom.xml", true)]);
    // The scanner asks for that parent once the module is read.
    let scanner = Scanner::new(&config).unwrap();
    let read: Files = [
        ("pom.xml", test_module.as_str()),
        ("src/test/app/pom.xml", child.as_str()),
    ]
    .into_iter()
    .map(|(path, text)| (path.to_owned(), fixture(text)))
    .collect();
    assert_eq!(
        scanner.more(&read, ["src/test/pom.xml", "src/test/other/pom.xml"]),
        ["src/test/pom.xml"]
    );
    for files in [
        vec![("pom.xml", private.as_str())],
        vec![("pom.xml", profile.as_str())],
        vec![("pom.xml", property.as_str())],
        // Another module's repository counts too.
        vec![
            ("pom.xml", plain.as_str()),
            ("tools/pom.xml", private.as_str()),
        ],
        vec![
            ("pom.xml", plain.as_str()),
            ("ci/maven-settings.xml", mirror),
        ],
        vec![
            ("pom.xml", plain.as_str()),
            (".mvn/maven.config", "-s ci/elsewhere.xml"),
        ],
        vec![
            ("pom.xml", plain.as_str()),
            ("lib/pom.xml", UNREAD),
        ],
        vec![
            ("pom.xml", relative_parent.as_str()),
            ("base.pom", private.as_str()),
        ],
        vec![(
            "pom.xml",
            pom("<repositories><repository><id>x</id><url>https://repo.maven.apache.org<!-- -->.evil.example/</url></repository></repositories>").as_str(),
        )],
        vec![("pom.xml", plain.as_str()), (".mvn/maven.config", "-Bs ci/elsewhere.xml")],
        vec![(
            "pom.xml",
            pom("<subprojects><subproject>missing</subproject></subprojects>").as_str(),
        )],
        vec![
            ("pom.xml", plain.as_str()),
            (".mvn/maven.config", "-sci/elsewhere.xml"),
        ],
        vec![
            ("pom.xml", plain.as_str()),
            (".mvn/maven.config", "--sett ci/elsewhere.xml"),
        ],
        vec![
            ("pom.xml", plain.as_str()),
            (
                "settings.xml",
                "<settings><mirrors><mirror><name>a&nbsp;b</name><url>https://repo.acme.dev</url></mirror></mirrors></settings>",
            ),
        ],
        vec![
            ("pom.xml", modules.as_str()),
            ("alt/build-pom.xml", private.as_str()),
        ],
        vec![("pom.xml", modules.as_str())],
    ] {
        let found = lookup(&files);
        assert!(fails(found.clone()), "{files:?}: {found:?}");
        assert!(!found.unwrap().contains("s3cr3t"));
    }
}

#[test]
fn gradle_lookups_fail_when_build_logic_could_add_another_repository() {
    let build = |extra: &str| {
        format!(
            "plugins {{ java }}\n// maven {{ url = uri(\"https://old.acme.dev\") }}\nrepositories {{\n    mavenCentral()\n    google()\n}}\n{extra}\ndependencies {{\n    implementation(\"org.apache.maven:maven-core:3.9.0\")\n}}\n"
        )
    };
    let lookup = |files: &[(&str, &str)]| {
        registry_of(
            Manager::Gradle,
            files,
            "build.gradle.kts",
            "org.apache.maven:maven-core",
        )
    };
    let plain = build("");
    assert_eq!(lookup(&[("build.gradle.kts", &plain)]), None);
    let publishes = build(
        "publishing {\n    repositories {\n        maven { url = uri(\"https://repo.acme.dev/releases\") }\n    }\n}",
    );
    assert_eq!(lookup(&[("build.gradle.kts", &publishes)]), None);
    // An included build is read like buildSrc.
    let included = [
        ("build.gradle.kts", plain.as_str()),
        (
            "settings.gradle.kts",
            "pluginManagement { includeBuild(\"tools/logic\") }\n",
        ),
        (
            "tools/logic/build.gradle.kts",
            "plugins { `kotlin-dsl` }\nrepositories { gradlePluginPortal() }\n",
        ),
        (
            "tools/logic/src/main/kotlin/Conventions.kt",
            "class Conventions : Plugin<Project> { override fun apply(p: Project) {} }\n",
        ),
    ];
    assert_eq!(lookup(&included), None);
    // An included build's packages, imports and qualified names that hold
    // a repository word are names, not calls, and its tests are not build
    // logic.
    let names = [
        ("build.gradle.kts", plain.as_str()),
        ("settings.gradle", "includeBuild 'api-checker'\n"),
        (
            "api-checker/build.gradle",
            "plugins { id 'java' }\nrepositories { mavenCentral() }\n",
        ),
        (
            "api-checker/src/main/java/org/apache/kafka/maven/CheckerMojo.java",
            "package org.apache.kafka.maven;\n\nimport org.apache.maven.plugin.AbstractMojo;\nimport static org.apache.maven.plugins.annotations.LifecyclePhase.*;\n\nclass CheckerMojo extends AbstractMojo {\n    org.apache.maven.project.MavenProject project;\n    Object o = org.apache.ivy.Ivy.class;\n}\n",
        ),
        (
            "api-checker/src/main/kotlin/Names.kt",
            "package org.example.maven\nimport org.apache.maven.model.Model as M\nval x = 1\n",
        ),
        (
            "api-checker/src/test/java/org/apache/kafka/maven/ParityTest.java",
            "package org.apache.kafka.maven;\nclass ParityTest { void f(R r) { r.maven(x); } }\n",
        ),
        (
            "api-checker/src/integration-test/java/org/apache/kafka/maven/ItTest.java",
            "class ItTest { void f(R r) { r.maven(x); } }\n",
        ),
        (
            "api-checker/src/integration-test/resources/sample/build.gradle",
            "repositories { maven { url 'https://repo.acme.dev' } }\n",
        ),
    ];
    assert_eq!(lookup(&names), None);
    // A plugin id in backticks, and a script applied by name, are read.
    let applied = [
        ("build.gradle.kts", plain.as_str()),
        (
            "other.gradle.kts",
            "plugins { `maven-publish` }\napply(from = \"gradle/deps.gradle\")\n",
        ),
        ("gradle/deps.gradle", "ext { junit = '5.10.0' }\n"),
    ];
    assert_eq!(lookup(&applied), None);
    // A build script in a test fixture is not the build's own.
    let fixture = [
        ("build.gradle.kts", plain.as_str()),
        (
            "src/test/resources/sample/build.gradle",
            "repositories { maven { url 'https://repo.acme.dev' } }\n",
        ),
    ];
    assert_eq!(lookup(&fixture), None);
    // A Kotlin `.apply { from(…) }` is not Gradle's apply.
    let copy = [
        ("build.gradle.kts", plain.as_str()),
        (
            "other.gradle.kts",
            "tasks.register<Copy>(\"c\").apply { from(layout.projectDirectory) }\n",
        ),
    ];
    assert_eq!(lookup(&copy), None);
    let private = build("repositories { maven { url = uri(\"https://repo.acme.dev/maven\") } }");
    for files in [
        vec![("build.gradle.kts", private.as_str())],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "settings.gradle.kts",
                "dependencyResolutionManagement {\n    repositories { maven(\"https://repo.acme.dev\") }\n}\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "buildSrc/src/main/kotlin/Conventions.kt",
                "fun configure(p: Project) { p.repositories.mavenLocal() }\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            ("settings.gradle.kts", "includeBuild(\"tools/logic\")\n"),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "other.gradle",
                "apply from: 'https://acme.dev/repos.gradle'\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            ("other.gradle", "repositories {\n"),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "other.gradle",
                "def x = \"${repositories.maven { url 'x' }}\"\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            ("lib/build.gradle", UNREAD),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "src/adservice/build.gradle",
                "repositories { maven { url 'https://repo.acme.dev' } }\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "other.gradle.kts",
                "repositories { `maven` { url = uri(\"https://repo.acme.dev\") } }\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "other.gradle",
                "repositories { 'maven' { url 'https://repo.acme.dev' } }\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "other.gradle.kts",
                "apply(mapOf(\"from\" to \"gradle/repos.gradle\"))\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "other.gradle",
                "def a = ä\nfrom 'x'\nrepositories { mavenLocal() }\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "buildSrc/src/main/java/Repos.java",
                "class Repos { String s = \"${\"; void f(R r) { r.maven(x); } String t = \"}\"; }\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            ("gradle/composite.gradle", "includeBuild 'tools'\n"),
        ],
        // Calls after a `.`, and calls beside package and import statements,
        // still count.
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "other.gradle",
                "repositories.maven { url 'https://repo.acme.dev' }\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            ("other.gradle", "project.repositories.flatDir dirs: 'lib'\n"),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            ("other.gradle", "repositories { flatDir dirs: 'lib' }\n"),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "other.gradle",
                "repositories { ivy { url 'https://ivy.acme.dev' } }\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "other.gradle.kts",
                "import org.gradle.api.Project\nrepositories { maven(\"https://repo.acme.dev\") }\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            ("settings.gradle", "includeBuild 'logic'\n"),
            (
                "logic/src/main/java/org/acme/maven/Repos.java",
                "package org.acme.maven; import org.gradle.api.Project;\nclass Repos { void f(Project p) { p.getRepositories().maven(r -> {}); } }\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            (
                "other.gradle.kts",
                "import(repositories.maven(\"https://repo.acme.dev\"))\n",
            ),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            ("other.gradle", "apply from: \"$corp/repos.gradle\"\n"),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            ("other.gradle", "apply from: 'gradle/missing.gradle'\n"),
        ],
        vec![
            ("build.gradle.kts", plain.as_str()),
            ("other.gradle", "apply from: 'gradle/repos.txt'\n"),
            (
                "gradle/repos.txt",
                "repositories { maven { url 'https://repo.acme.dev' } }\n",
            ),
        ],
    ] {
        let found = lookup(&files);
        assert!(fails(found.clone()), "{files:?}: {found:?}");
    }
}

#[test]
fn crates_io_lookups_fail_where_cargo_configuration_replaces_crates_io() {
    let manifest =
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\n";
    let lookup =
        |files: &[(&str, &str)]| registry_of(Manager::Cargo, files, "app/Cargo.toml", "serde");
    assert_eq!(lookup(&[("app/Cargo.toml", manifest)]), None);
    let vendored = "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n[source.vendored-sources]\ndirectory = \"vendor\"\n";
    assert_eq!(
        lookup(&[
            ("app/Cargo.toml", manifest),
            (".cargo/config.toml", vendored)
        ]),
        None
    );
    // A configuration for another folder does not apply.
    let mirror = "[source.crates-io]\nreplace-with = \"acme\"\n\n[source.acme]\nregistry = \"sparse+https://bot:s3cr3t@crates.acme.dev/index/\"\n"; // betterleaks:allow
    assert_eq!(
        lookup(&[
            ("app/Cargo.toml", manifest),
            ("tools/.cargo/config.toml", mirror)
        ]),
        None
    );
    for files in [
        vec![("app/Cargo.toml", manifest), (".cargo/config.toml", mirror)],
        vec![("app/Cargo.toml", manifest), ("app/.cargo/config", mirror)],
        vec![
            ("app/Cargo.toml", manifest),
            (
                ".cargo/config.toml",
                "[source.crates-io]\nreplace-with = \"elsewhere\"\n",
            ),
        ],
        // A vendored source a closer configuration redefines still counts.
        vec![
            ("app/Cargo.toml", manifest),
            (".cargo/config.toml", vendored),
            (
                "app/.cargo/config.toml",
                "[source.vendored-sources]\nregistry = \"https://crates.acme.dev/index\"\n",
            ),
        ],
        vec![
            ("app/Cargo.toml", manifest),
            (".cargo/config.toml", "[source\n"),
        ],
        vec![("app/Cargo.toml", manifest), (".cargo/config.toml", UNREAD)],
    ] {
        let found = lookup(&files);
        assert!(fails(found.clone()), "{files:?}: {found:?}");
        assert!(!found.unwrap().contains("s3cr3t"));
    }
}

#[test]
fn crates_patched_or_included_from_elsewhere_fail_their_lookups() {
    let manifest = |extra: &str| {
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\nlog = \"0.4\"\n{extra}"
        )
    };
    let lookup = |files: &[(&str, &str)], name: &str| {
        registry_of(Manager::Cargo, files, "app/Cargo.toml", name)
    };
    let patched = manifest(
        "\n[patch.crates-io]\nserde = { version = \"1.0\", registry = \"acme\" }\nlog = { git = \"https://github.com/acme/log\" }\n",
    );
    // A patch from another registry can stand for any crate under any
    // name Cargo takes for it, so every lookup fails; one from git does not.
    assert!(fails(lookup(&[("app/Cargo.toml", &patched)], "serde")));
    assert!(fails(lookup(&[("app/Cargo.toml", &patched)], "log")));
    let git = manifest("\n[patch.crates-io]\nlog = { git = \"https://github.com/acme/log\" }\n");
    assert_eq!(lookup(&[("app/Cargo.toml", &git)], "serde"), None);
    let by_url = manifest(
        "\n[patch.\"https://github.com/rust-lang/crates.io-index\"]\nserde_json = { version = \"1.0\", registry = \"acme\" }\n",
    );
    assert!(fails(lookup(&[("app/Cargo.toml", &by_url)], "serde")));
    // So does one in the workspace's root manifest.
    let root = [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\"]\n\n[patch.crates-io]\nserde = { version = \"1.0\", registry-index = \"https://crates.acme.dev/index\" }\n",
        ),
        ("app/Cargo.toml", git.as_str()),
    ];
    assert!(fails(lookup(&root, "serde")));
    let unreadable = [("Cargo.toml", UNREAD), ("app/Cargo.toml", git.as_str())];
    assert!(fails(lookup(&unreadable, "serde")));
    let plain = manifest("");
    let include = [
        ("app/Cargo.toml", plain.as_str()),
        (".cargo/config.toml", "include = [\"mirror.toml\"]\n"),
    ];
    assert!(fails(lookup(&include, "serde")));
    // A member's configuration applies to the whole workspace.
    let workspace = "[workspace]\nmembers = [\"app\", \"tool\"]\n";
    let mirror = "[source.crates-io]\nreplace-with = \"acme\"\n\n[source.acme]\nregistry = \"https://crates.acme.dev/index\"\n";
    let member = [
        ("Cargo.toml", workspace),
        ("app/Cargo.toml", plain.as_str()),
        ("tool/.cargo/config.toml", mirror),
    ];
    assert!(fails(lookup(&member, "serde")));
}

/// The dependency `name` in `file` as extraction over `files` produces it,
/// so tests read the committed cooldown it was marked with.
fn cargo_dep(files: &[(&str, &str)], file: &str, name: &str) -> patchula_manager::Dependency {
    let files: Files = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), fixture(text)))
        .collect();
    let mut config = config();
    config.managers = vec![Manager::Cargo];
    Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies
        .into_iter()
        .find(|d| d.file == file && d.name == name)
        .unwrap_or_else(|| panic!("{file} {name}"))
}

#[test]
fn a_committed_cargo_cooldown_is_read_in_cargos_own_grammar() {
    let manifest =
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\n";
    let at = |path: &'static str, value: &str| {
        vec![
            ("app/Cargo.toml", manifest),
            (
                path,
                format!("[registry]\nglobal-min-publish-age = \"{value}\"\n").leak()
                    as &'static str,
            ),
        ]
    };
    // Cargo 1.100's grammar, as its sparse-registry texts pin it: digits, an
    // optional single space and one of six lowercase units, singular or
    // plural, or a bare `0` — converted to whole hours rounded up.
    for (value, hours) in [
        ("14 days", 336),
        ("14 day", 336),
        ("14days", 336),
        ("1 week", 168),
        ("1 weeks", 168),
        ("5 hours", 5),
        ("5hours", 5),
        ("15 minutes", 1),
        ("3 seconds", 1),
        ("0", 0),
        ("0 days", 0),
        ("0 months", 0),
        // Cargo's month is 2 629 746 seconds, a little over 30 days.
        ("1 month", 731),
        ("2 months", 1461),
        ("90 days", 2160),
    ] {
        for path in [".cargo/config.toml", ".cargo/config"] {
            let dep = cargo_dep(&at(path, value), "app/Cargo.toml", "serde");
            assert_eq!(
                dep.cooldown
                    .as_ref()
                    .map(|c| (c.hours, c.value.as_str(), c.file.as_str())),
                Some((hours, value, path)),
                "{value:?} in {path}"
            );
            assert_eq!(dep.registry, None, "{value:?}");
        }
    }
    // What Cargo rejects, the Count cannot read either: the manifest's
    // crates.io lookups fail, naming the file and the key.
    for value in [
        "14  days",
        "14 Days",
        "14 DAYS",
        "1 year",
        "2 years",
        "fortnight",
        "abc",
        "-5 days",
        "+5 days",
        "1.5 days",
        "1.0 days",
        "days",
        " 14 days",
        "  5 days",
        "5 days ",
        "1 hour ",
    ] {
        let dep = cargo_dep(&at(".cargo/config.toml", value), "app/Cargo.toml", "serde");
        let recorded = dep.registry.as_ref().map(|r| r.recorded().to_owned());
        assert!(
            recorded.as_deref().is_some_and(|r| {
                r.contains(".cargo/config.toml") && r.contains("registry.global-min-publish-age")
            }),
            "{value:?}: {recorded:?}"
        );
        assert_eq!(dep.cooldown, None, "{value:?}");
    }
    // A non-string value cannot be read either.
    let dep = cargo_dep(
        &[
            ("app/Cargo.toml", manifest),
            (
                ".cargo/config.toml",
                "[registry]\nglobal-min-publish-age = 14\n",
            ),
        ],
        "app/Cargo.toml",
        "serde",
    );
    assert!(fails(
        dep.registry.as_ref().map(|r| r.recorded().to_owned())
    ));
    assert_eq!(dep.cooldown, None);
}

#[test]
fn the_committed_cargo_cooldown_is_the_strictest_of_every_applying_config() {
    let manifest =
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\n";
    let member =
        "[package]\nname = \"member\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\n";
    // The maximum of the three keys in any applying config wins; the key a
    // later Cargo may honour and a per-registry one hold crates.io too.
    let dep = cargo_dep(
        &[
            ("app/Cargo.toml", manifest),
            (
                ".cargo/config.toml",
                "[registry]\nglobal-min-publish-age = \"7 days\"\n\n[registries.crates-io]\nmin-publish-age = \"14 days\"\n",
            ),
            (
                "app/.cargo/config",
                "[registry]\nmin-publish-age = \"2 days\"\n",
            ),
        ],
        "app/Cargo.toml",
        "serde",
    );
    assert_eq!(
        dep.cooldown
            .as_ref()
            .map(|c| (c.hours, c.value.as_str(), c.file.as_str())),
        Some((336, "14 days", ".cargo/config.toml"))
    );
    // A member's own configuration applies to it; the root's applies down
    // to every member, and a workspace member's applies workspace-wide.
    let dep = cargo_dep(
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"tool\"]\n"),
            ("app/Cargo.toml", manifest),
            ("tool/Cargo.toml", member),
            (
                ".cargo/config.toml",
                "[registry]\nglobal-min-publish-age = \"2 days\"\n",
            ),
            (
                "tool/.cargo/config.toml",
                "[registry]\nglobal-min-publish-age = \"14 days\"\n",
            ),
        ],
        "app/Cargo.toml",
        "serde",
    );
    assert_eq!(dep.cooldown.as_ref().map(|c| c.hours), Some(336));
    // A configuration for a folder outside the workspace does not apply.
    let dep = cargo_dep(
        &[
            ("app/Cargo.toml", manifest),
            (
                "elsewhere/.cargo/config.toml",
                "[registry]\nglobal-min-publish-age = \"14 days\"\n",
            ),
        ],
        "app/Cargo.toml",
        "serde",
    );
    assert_eq!(dep.cooldown, None);
    // A committed `resolver.incompatible-publish-age = "allow"` is ignored:
    // the Count stays stricter, never looser.
    let dep = cargo_dep(
        &[
            ("app/Cargo.toml", manifest),
            (
                ".cargo/config.toml",
                "[registry]\nglobal-min-publish-age = \"14 days\"\n\n[resolver]\nincompatible-publish-age = \"allow\"\n",
            ),
        ],
        "app/Cargo.toml",
        "serde",
    );
    assert_eq!(dep.cooldown.as_ref().map(|c| c.hours), Some(336));
}

#[test]
fn an_unreadable_cargo_cooldown_fails_the_manifests_lookups() {
    let manifest =
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\n";
    for config in [
        // An `include` can commit a cooldown the Count does not read.
        "include = [\"more.toml\"]\n\n[registry]\nglobal-min-publish-age = \"14 days\"\n",
        "include = [\"more.toml\"]\n",
        // So can one the Count cannot parse.
        "[registry\n",
        UNREAD,
    ] {
        let dep = cargo_dep(
            &[("app/Cargo.toml", manifest), (".cargo/config.toml", config)],
            "app/Cargo.toml",
            "serde",
        );
        let recorded = dep.registry.as_ref().map(|r| r.recorded().to_owned());
        assert!(
            recorded
                .as_deref()
                .is_some_and(|r| r.contains(".cargo/config.toml")),
            "{config:?}: {recorded:?}"
        );
        assert_eq!(dep.cooldown, None, "{config:?}");
    }
}

#[test]
fn an_unreadable_sibling_cargo_config_fails_only_its_own_member() {
    let manifest = |name: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\n"
        )
    };
    let app = manifest("app");
    let tool = manifest("tool");
    // Cargo never reads a sibling member's configuration for `app`'s
    // manifest, so one the Count cannot read — unparseable, `include` or a
    // value outside the grammar — is ignored there, not fatal.
    for config in [
        "[registry\n",
        UNREAD,
        "include = [\"more.toml\"]\n",
        "[registry]\nglobal-min-publish-age = \"fortnight\"\n",
    ] {
        let files: Vec<(&str, &str)> = vec![
            ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"tool\"]\n"),
            ("app/Cargo.toml", app.as_str()),
            ("tool/Cargo.toml", tool.as_str()),
            ("tool/.cargo/config.toml", config),
        ];
        let dep = cargo_dep(&files, "app/Cargo.toml", "serde");
        assert_eq!(dep.registry, None, "{config:?}");
        assert_eq!(dep.cooldown, None, "{config:?}");
        // The sibling's own manifest is one Cargo does read it for, where
        // the same file still fails closed.
        let dep = cargo_dep(&files, "tool/Cargo.toml", "serde");
        assert!(
            fails(dep.registry.as_ref().map(|r| r.recorded().to_owned())),
            "{config:?}"
        );
        assert_eq!(dep.cooldown, None, "{config:?}");
    }
}

#[test]
fn a_lockfiles_packages_and_directories_carry_the_committed_cooldown() {
    let files: Files = [
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\n",
        ),
        (
            "app/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"trans\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        ),
        (
            ".cargo/config.toml",
            "[registry]\nglobal-min-publish-age = \"14 days\"\n",
        ),
    ]
    .iter()
    .map(|(path, text)| ((*path).to_owned(), fixture(text)))
    .collect();
    let mut config = config();
    config.managers = vec![Manager::Cargo];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    // The locked package no manifest declares is a transitive dependency
    // under the same cooldown, so a security fix for it knows the floor.
    let locked = extraction
        .locked
        .iter()
        .find(|l| l.package == "trans")
        .expect("trans locked");
    assert_eq!(locked.cooldown.as_ref().map(|c| c.hours), Some(336));
    let transitive = locked.dependency();
    assert_eq!(transitive.cooldown.as_ref().map(|c| c.hours), Some(336));
    // The lockfile run reads the directory's cooldown from the extraction:
    // the value verbatim, for the environment Cargo gets.
    assert_eq!(
        extraction.cargo_cooldowns.get("app"),
        Some(&patchula_manager::CargoCooldown::Set(
            patchula_manager::Cooldown {
                hours: 336,
                value: "14 days".into(),
                file: ".cargo/config.toml".into(),
            }
        ))
    );
}

#[test]
fn go_modules_a_replace_directive_names_are_skipped() {
    let module = |extra: &str| {
        format!(
            "module example.com/app\n\ngo 1.22\n\nrequire (\n\tgithub.com/acme/fork v1.2.3\n\tgolang.org/x/text v0.14.0\n)\n{extra}"
        )
    };
    let extract = |files: &[(&str, &str)]| {
        let files: Files = files
            .iter()
            .map(|(p, t)| ((*p).to_owned(), fixture(t)))
            .collect();
        let mut config = config();
        config.managers = vec![Manager::Go];
        Scanner::new(&config).unwrap().extract(&files).unwrap()
    };
    let found = |extraction: &patchula_manager::Extraction, name: &str| {
        extraction
            .dependencies
            .iter()
            .find(|d| d.file == "app/go.mod" && d.name == name)
            .map(|d| d.registry.as_ref().map(|r| r.recorded().to_owned()))
    };
    let plain = module("");
    let extraction = extract(&[("app/go.mod", &plain)]);
    assert_eq!(found(&extraction, "github.com/acme/fork"), Some(None));
    for files in [
        vec![(
            "app/go.mod",
            module("\nreplace github.com/acme/fork v1.2.3 => git.acme.dev/fork v1.2.4\n"),
        )],
        vec![(
            "app/go.mod",
            module("\nreplace (\n\t\"github.com/acme/fork\" => ../fork\n)\n"),
        )],
        vec![
            ("app/go.mod", plain.clone()),
            (
                "go.work".to_owned().leak(),
                "go 1.22\n\nuse ./app\n\nreplace github.com/acme/fork => ./fork\n".to_owned(),
            ),
        ],
    ] {
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        let extraction = extract(&files);
        assert_eq!(
            found(&extraction, "github.com/acme/fork"),
            None,
            "{files:?}"
        );
        assert!(
            extraction
                .skipped
                .iter()
                .any(|s| s.value == "github.com/acme/fork")
        );
        assert_eq!(found(&extraction, "golang.org/x/text"), Some(None));
    }
    // In a workspace, a sibling module's replace counts, and so does a
    // module the workspace takes from its own folder.
    for files in [
        vec![
            ("app/go.mod", plain.clone()),
            (
                "go.work",
                "go 1.22\n\nuse (\n\t./app\n\t./tool\n)\n".to_owned(),
            ),
            (
                "tool/go.mod",
                "module example.com/tool\n\nreplace github.com/acme/fork => ../fork\n".to_owned(),
            ),
        ],
        vec![
            ("app/go.mod", plain.clone()),
            ("go.work", "go 1.22\n\nuse ./app\nuse ./fork\n".to_owned()),
            ("fork/go.mod", "module github.com/acme/fork\n".to_owned()),
        ],
    ] {
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        let extraction = extract(&files);
        assert_eq!(
            found(&extraction, "github.com/acme/fork"),
            None,
            "{files:?}"
        );
        assert_eq!(found(&extraction, "golang.org/x/text"), Some(None));
    }
    // A replace directive, go.work or used module the Count cannot read
    // fails every lookup.
    for files in [
        vec![
            ("app/go.mod", plain.clone()),
            (
                "go.work",
                "go 1.22\n\nuse ./app\nuse ./missing\n".to_owned(),
            ),
        ],
        vec![("app/go.mod", module("\nreplace github.com/acme/fork\n"))],
        vec![
            ("app/go.mod", plain.clone()),
            ("go.work".to_owned().leak(), UNREAD.into()),
        ],
    ] {
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
        let extraction = extract(&files);
        assert!(
            fails(found(&extraction, "golang.org/x/text").flatten()),
            "{files:?}"
        );
    }
}

#[test]
fn mise_package_tools_fail_where_the_project_redirects_their_registry() {
    let tools = "[tools]\nnode = \"22.0.0\"\n\"npm:@acme/cli\" = \"1.0.0\"\naws-cdk = \"2.0.0\"\n\"cargo:ripgrep\" = \"14.0.0\"\n";
    let lookup = |files: &[(&str, &str)], name: &str| {
        registry_of(Manager::Mise, files, "app/mise.toml", name)
    };
    for name in ["node", "npm:@acme/cli", "aws-cdk", "cargo:ripgrep"] {
        assert_eq!(lookup(&[("app/mise.toml", tools)], name), None, "{name}");
    }
    // mise's npm installers never read a project `.npmrc`; a registry
    // variable in `[env]` fails npm tools, even under mise's embedded aube,
    // which reads it wherever mise exports `[env]`.
    let env = format!("{tools}\n[env]\nNPM_CONFIG_REGISTRY = \"https://npm.acme.dev\"\n");
    let npmrc = [
        ("app/mise.toml", tools),
        (".npmrc", "@acme:registry=https://npm.acme.dev/\n"),
    ];
    for name in ["npm:@acme/cli", "aws-cdk"] {
        assert_eq!(lookup(&npmrc, name), None, "{name}");
        assert!(
            fails(lookup(&[("app/mise.toml", env.as_str())], name)),
            "{name}"
        );
    }
    assert_eq!(lookup(&npmrc, "node"), None);
    assert_eq!(lookup(&[("app/mise.toml", env.as_str())], "node"), None);
    // Cargo installs see `[env]`, but only Cargo's own variables move them.
    assert_eq!(
        lookup(&[("app/mise.toml", env.as_str())], "cargo:ripgrep"),
        None
    );
    let cargo_env = format!("{tools}\n[env]\nCARGO_REGISTRIES_CRATES_IO_PROTOCOL = \"git\"\n");
    assert!(fails(lookup(
        &[("app/mise.toml", cargo_env.as_str())],
        "cargo:ripgrep"
    )));
    assert_eq!(lookup(&npmrc, "cargo:ripgrep"), None);
    // Settings that could move any tool, a mise configuration below the
    // tool's that redirects it, and one the Count cannot read.
    let replacements = format!(
        "{tools}\n[settings]\nurl_replacements = {{ \"https://github.com\" = \"https://git.acme.dev\" }}\n"
    );
    for files in [
        vec![("app/mise.toml", replacements.as_str())],
        vec![
            ("app/mise.toml", tools),
            (
                "app/sub/mise.toml",
                "[env]\nMISE_CARGO_BINSTALL = \"false\"\n",
            ),
        ],
        vec![("app/mise.toml", tools), ("app/sub/mise.toml", "[env\n")],
    ] {
        assert!(fails(lookup(&files, "cargo:ripgrep")), "{files:?}");
    }
    // mise runs `cargo install`, uv and pipx in the tool's install folder,
    // outside the project: no Cargo configuration, pip configuration or
    // Python index setting of the project reaches them, however it reads.
    let pypi = format!("{tools}\n\"pypi:requests\" = \"25.0.0\"\n");
    for (name, config) in [
        (
            ".cargo/config.toml",
            "[source.crates-io]\nreplace-with = \"acme\"\n\n[source.acme]\nregistry = \"https://crates.acme.dev/index\"\n",
        ),
        (
            "app/.cargo/config.toml",
            "[registries.acme]\nindex = \"https://index.crates.io.corp/\"\n",
        ),
        (".cargo/config", "[registry\n"),
        (
            "app/pip.conf",
            "[global]\nindex-url = https://pypi.acme.dev/simple\n",
        ),
        (
            "pip.ini",
            "[global]\n# note\rindex-url = https://pypi.acme.dev/simple\n",
        ),
        (
            "app/uv.toml",
            "[[index]]\nurl = \"https://pypi.acme.dev/simple\"\ndefault = true\n",
        ),
        (
            "pyproject.toml",
            "[[tool.uv.index]]\nurl = \"https://pypi.acme.dev/simple\"\n",
        ),
    ] {
        let files = [("app/mise.toml", pypi.as_str()), (name, config)];
        for tool in ["cargo:ripgrep", "pypi:requests", "node"] {
            assert_eq!(lookup(&files, tool), None, "{name}: {tool}");
        }
    }
}

/// The options on a mise tool's entry travel with it to mise in brackets,
/// sorted and written one way, so its lookup lists what mise installs. A
/// name that carries brackets keeps them as written. Options the Count
/// cannot pass fail the lookup without repeating them.
#[test]
fn mise_tool_options_travel_with_the_tool_in_brackets() {
    let extract = |text: &str| {
        let files: Files = [("mise.toml".to_owned(), fixture(text))]
            .into_iter()
            .collect();
        let mut config = config();
        config.managers = vec![Manager::Mise];
        Scanner::new(&config)
            .unwrap()
            .extract(&files)
            .unwrap()
            .dependencies
            .into_iter()
            .map(|d| {
                (
                    d.name,
                    d.package,
                    d.current,
                    d.registry.map(|r| r.recorded().to_owned()),
                )
            })
            .collect::<Vec<_>>()
    };
    let found = |name: &str, package: &str, current: &str| {
        (
            name.to_owned(),
            package.to_owned(),
            current.to_owned(),
            None,
        )
    };
    assert_eq!(
        extract(
            r#"[tools]
rust = { version = "1.100.0", profile = "minimal", components = "clippy,rustfmt", mr_boxington = true }
"forgejo:wvhulle/nu-lint" = { version = "1.7.1", api_url = "https://codeberg.org/api/v1", os = [
  "linux",
] }
"github:github/gh-actions-lock[bin=gh-actions-lock]" = "0.4.1"
node = ["22.1.0", { version = "24.2.0", os = ["linux"] }]
"http:tool" = { version = "1.0.0", url = "https://x.example/{{ version }}", version_list_url = "https://x.example/versions" }

[tools.jq]
version = "1.7.1"
os = "linux"
"#
        ),
        [
            found(
                "rust",
                r#"rust[components="clippy,rustfmt",mr_boxington=true,profile="minimal"]"#,
                "1.100.0"
            ),
            found(
                "forgejo:wvhulle/nu-lint",
                r#"forgejo:wvhulle/nu-lint[api_url="https://codeberg.org/api/v1",os=["linux"]]"#,
                "1.7.1"
            ),
            found(
                "github:github/gh-actions-lock[bin=gh-actions-lock]",
                "github:github/gh-actions-lock[bin=gh-actions-lock]",
                "0.4.1"
            ),
            // mise lists a tool with its first request's options.
            found("node", "node", "22.1.0"),
            found("node", "node", "24.2.0"),
            found(
                "http:tool",
                r#"http:tool[url="https://x.example/{{ version }}",version_list_url="https://x.example/versions"]"#,
                "1.0.0"
            ),
            found("jq", r#"jq[os="linux"]"#, "1.7.1"),
        ]
    );
    for (text, reason) in [
        (
            "[tools]\nnode = { version = \"22.0.0\", ratio = 1.5 }\n",
            "its entry has an option the Count does not pass to mise",
        ),
        (
            "[tools]\nnode = { version = \"22.0.0\", \"api url\" = \"x\" }\n",
            "its entry has an option the Count does not pass to mise",
        ),
        (
            "[tools]\nnode = { version = \"22.0.0\", url = \"https://user@host/\" }\n",
            "its options are too long or hold an `@`",
        ),
        (
            "[tools]\n\"github:o/r[bin=x]\" = { version = \"1.0.0\", os = [\"linux\"] }\n",
            "its entry sets options both in brackets on its name and in its table",
        ),
    ] {
        let found = extract(text);
        let recorded = found[0].3.as_deref().unwrap_or_default();
        assert!(
            recorded
                .strip_prefix('[')
                .is_some_and(|r| r.starts_with(reason)),
            "{text}: {recorded}"
        );
        assert!(!recorded.contains("user@host") && !recorded.contains("api url"));
        // The tool is looked up by its name, and fails for the reason.
        assert_eq!(found[0].1, found[0].0, "{text}");
    }
    // Settings that may move a tool still fail its lookup.
    assert_eq!(
        registry_of(
            Manager::Mise,
            &[(
                "mise.toml",
                "[tools]\nnode = \"22.0.0\"\n\n[settings]\nurl_replacements = { \"https://github.com\" = \"https://git.acme.dev\" }\n",
            )],
            "mise.toml",
            "node"
        )
        .as_deref(),
        Some("[settings in mise.toml may move where mise installs it from]")
    );
}

/// mise's native packages, a project's or a task's, are listed with their
/// lines and never proposed, and the tools beside them are read as usual.
#[test]
fn mise_native_packages_are_listed_and_not_updated() {
    let files = read_files([
        (
            "mise.toml".into(),
            "[tools]\njq = \"1.7.1\"\n\n[packages]\nzlib = \"*\"\n\"conda:openssl\" = \">=3\"\n\n[tasks.test]\nrun = \"true\"\npackages = { sqlite = \"*\" }\n\n[task_templates.libs]\npackages = { \"nix:libffi\" = \"*\" }\n".into(),
        ),
        (
            "mise-tasks/build".into(),
            "#!/bin/sh\n#MISE description=\"build\"\n#MISE packages={ libpng = \"*\" }\ntrue\n".into(),
        ),
    ]);
    let extraction = Scanner::new(&config()).unwrap().extract(&files).unwrap();
    assert_eq!(extraction.warnings, []);
    let names: Vec<_> = extraction.dependencies.iter().map(|d| &d.name).collect();
    assert_eq!(names, ["jq"]);
    let mut listed: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.file.as_str(), s.line, s.value.as_str()))
        .collect();
    listed.sort();
    assert_eq!(
        listed,
        [
            ("mise-tasks/build", Some(3), "libpng"),
            ("mise.toml", Some(5), "zlib"),
            ("mise.toml", Some(6), "conda:openssl"),
            ("mise.toml", Some(10), "sqlite"),
            ("mise.toml", Some(13), "nix:libffi"),
        ]
    );
}

/// Settings and variables move only the tools that read them: mise
/// downloads aqua, GitHub and most core tools itself, out of `[env]`'s
/// reach, while package managers, python-build, ruby-build and rustup see
/// every variable.
#[test]
fn mise_settings_and_variables_move_only_the_tools_that_read_them() {
    let tools = "[tools]\njq = \"1.7.1\"\nnode = \"22.0.0\"\nerlang = \"27.0\"\npython = \"3.13.0\"\nrust = \"1.90.0\"\n\"npm:@acme/cli\" = \"1.0.0\"\n";
    let lookup = |text: &str, name: &str| {
        registry_of(Manager::Mise, &[("mise.toml", text)], "mise.toml", name)
    };
    // Dotfiles, release-age filters, hooks and agent skills move nothing.
    let plain = format!(
        "{tools}\n[settings]\nexperimental = true\ndotfiles.root = \"/opt/setup\"\nminimum_release_age = \"3d\"\nminimum_release_age_excludes = [\"jq\"]\n\n[settings.skills]\nauto_sync = true\n\n[dotfiles]\n\"~/.gitconfig\" = {{ source = \"git/config\" }}\n\n[hooks]\npostinstall = \"hk install --mise\"\n\n[skills.tdd]\nsource = \"github:mattpocock/skills\"\npath = \"skills/engineering/tdd\"\n"
    );
    for name in ["jq", "node", "erlang", "python", "rust", "npm:@acme/cli"] {
        assert_eq!(lookup(&plain, name), None, "{name}");
    }
    // Nor do the tables and settings that steer mise's own behaviour.
    let behaviour = format!(
        "monorepo_root = true\n{tools}\n[settings]\nlockfile_mode = \"strict\"\nlocked = true\nprereleases = false\nhttp_timeout = \"60s\"\ncolor_theme = \"base16\"\n\n[settings.task]\nquiet = true\n\n[tool_config]\nlocked = true\n\n[monorepo]\nconfig_roots = [\"apps/*\"]\n\n[shell_alias]\nll = \"ls -la\"\n\n[[watch_files]]\npatterns = [\"src/**/*.rs\"]\nrun = \"cargo fmt\"\n\n[deps.npm]\nauto = true\n\n[doctor]\n\n[task_templates.lint]\nrun = \"cargo clippy\"\n\n[packages]\nzlib = \"*\"\n\n[upgrade_prs]\nbranch_prefix = \"mise/\"\n"
    );
    for name in ["jq", "node", "python", "npm:@acme/cli"] {
        assert_eq!(lookup(&behaviour, name), None, "{name}");
    }
    // A task template's tools reach every task that extends it, and move no
    // other tool's lookup.
    let template = format!(
        "{tools}\n[task_templates.lint]\nrun = \"x\"\ntools = {{ jq = \"1.8.0\" }}\n[tasks.lint]\nextends = \"lint\"\nrun = \"x\"\n"
    );
    assert_eq!(lookup(&template, "node"), None);
    // A variable moves a tool only when it changes where that tool comes from:
    // python-build's definitions and rustup's mirrors, never mise's own
    // downloads (jq, node, erlang, go), not a mirror a compiled Python's
    // source archive downloads from, and not code that runs in the project's
    // own install.
    for (variable, python, rust) in [
        ("BAO_CONFIG_PATH = \"/opt/bao.hcl\"", false, false),
        (
            "PYTHON_BUILD_MIRROR_URL = \"https://py.acme.dev\"",
            false,
            false,
        ),
        (
            "PYTHON_BUILD_DEFINITIONS = \"{{config_root}}/python\"",
            true,
            false,
        ),
        ("PYTHON_BUILD_ROOT = \"/opt/python-build\"", true, false),
        (
            "RUSTUP_UPDATE_ROOT = \"https://rustup.acme.dev\"",
            false,
            true,
        ),
        ("CARGO_HOME = \"{{config_root}}/cargo\"", false, true),
        (
            "OPENSSL_CONF = \"{{config_root}}/openssl.cnf\"",
            false,
            false,
        ),
        ("LD_PRELOAD = \"{{config_root}}/hook.so\"", false, false),
        ("_.path = \"bin\"", false, false),
    ] {
        let text = format!("{tools}\n[env]\n{variable}\n");
        for name in ["jq", "node", "erlang"] {
            assert_eq!(lookup(&text, name), None, "{variable} {name}");
        }
        assert_eq!(fails(lookup(&text, "python")), python, "{variable}");
        assert_eq!(fails(lookup(&text, "rust")), rust, "{variable}");
        // Neither mise's default (its embedded aube, which never sees
        // `[env]`) nor pnpm fetches from elsewhere for these variables.
        assert_eq!(lookup(&text, "npm:@acme/cli"), None, "{variable}");
        let pnpm = format!("{text}\n[settings]\nnpm.package_manager = \"pnpm\"\n");
        assert_eq!(lookup(&pnpm, "npm:@acme/cli"), None, "{variable}");
    }
    // ruby-build's likewise: its definitions move Ruby, its mirrors do not.
    let ruby = |variable: &str| {
        lookup(
            &format!("[tools]\nruby = \"3.4.0\"\n\n[env]\n{variable}\n"),
            "ruby",
        )
    };
    assert!(fails(ruby("RUBY_BUILD_DEFINITIONS = \"/opt/ruby\"")));
    assert!(fails(ruby("RUBY_BUILD_ROOT = \"/opt/ruby-build\"")));
    assert_eq!(
        ruby("RUBY_BUILD_MIRROR_URL = \"https://ruby.acme.dev\""),
        None
    );
    // A home moves npm tools only for an installer that sees `[env]`.
    let home = format!("{tools}\n[env]\nHOME = \"{{{{config_root}}}}\"\n");
    assert_eq!(lookup(&home, "npm:@acme/cli"), None);
    let pnpm = format!("{home}\n[settings]\nnpm.package_manager = \"pnpm\"\n");
    assert!(fails(lookup(&pnpm, "npm:@acme/cli")));
    // Choosing an npm client moves nothing; other npm settings move npm
    // tools, and a Bun registry file, which mise's installs never read,
    // does not.
    let client = format!("{tools}\n[settings]\nnpm.package_manager = \"aube\"\n");
    assert_eq!(lookup(&client, "npm:@acme/cli"), None);
    let shell_out = format!("{tools}\n[settings]\nnpm.shell_out = true\n");
    assert!(fails(lookup(&shell_out, "npm:@acme/cli")));
    let bunfig = registry_of(
        Manager::Mise,
        &[
            ("mise.toml", tools),
            (
                "bunfig.toml",
                "[install.scopes]\nacme = { url = \"https://npm.acme.dev\" }\n",
            ),
        ],
        "mise.toml",
        "npm:@acme/cli",
    );
    assert_eq!(bunfig, None);
    // `MISE_*` and loaded files move every tool.
    for variable in [
        "MISE_NODE_MIRROR_URL = \"https://acme.dev\"",
        "_.file = \".env\"",
    ] {
        let text = format!("{tools}\n[env]\n{variable}\n");
        assert!(fails(lookup(&text, "jq")), "{variable}");
    }
    // `[settings.go]` moves the core Go toolchain, not only the go backend.
    let go =
        "[tools]\ngo = \"1.24.0\"\n\n[settings]\ngo.download_mirror = \"https://go.acme.dev\"\n";
    assert!(fails(lookup(go, "go")));
    // mise's other spellings of core tools are the same tools.
    for (name, moved_by) in [
        (
            "core:rust",
            "[env]\nRUSTUP_DIST_SERVER = \"https://rust.acme.dev\"",
        ),
        (
            "nodejs",
            "[settings]\nnode.mirror_url = \"https://node.acme.dev\"",
        ),
        (
            "golang",
            "[settings]\ngo.download_mirror = \"https://go.acme.dev\"",
        ),
    ] {
        let text = format!("[tools]\n\"{name}\" = \"1.0.0\"\n\n{moved_by}\n");
        assert!(fails(lookup(&text, name)), "{name}");
    }
    // The go command's variables move go tools, prefix and all.
    for variable in [
        "GOPROXY = \"https://goproxy.acme.dev\"",
        "GOFLAGS = \"-mod=mod\"",
        "GOENV = \"{{config_root}}/go.env\"",
    ] {
        let text = format!("[tools]\n\"go:acme.dev/tool\" = \"1.0.0\"\n\n[env]\n{variable}\n");
        assert!(fails(lookup(&text, "go:acme.dev/tool")), "{variable}");
    }
    let unrelated = "[tools]\n\"go:acme.dev/tool\" = \"1.0.0\"\n\n[env]\nMBX_DISPLAY = \"plain\"\n";
    assert_eq!(lookup(unrelated, "go:acme.dev/tool"), None);
    // `gem install` runs without Bundler; RubyGems' own variables and the
    // homes its `gemrc` is read from move gem tools.
    let gem = |variable: &str| {
        lookup(
            &format!("[tools]\n\"gem:rubocop\" = \"1.0.0\"\n\n[env]\n{variable}\n"),
            "gem:rubocop",
        )
    };
    assert_eq!(gem("BUNDLE_MIRROR__ALL = \"https://gems.acme.dev\""), None);
    for variable in [
        "GEMRC = \"{{config_root}}/.gemrc\"",
        "GEM_SPEC_CACHE = \"/opt/specs\"",
        "XDG_CONFIG_HOME = \"/opt/config\"",
    ] {
        assert!(fails(gem(variable)), "{variable}");
    }
    // A backend the Count does not know may read any variable.
    let spinel = "[tools]\n\"spinel:acme/tool\" = \"1.0.0\"\n\n[env]\nACME = \"1\"\n";
    assert!(fails(lookup(spinel, "spinel:acme/tool")));
}

/// Recursive template chains and templates a task names but no configuration
/// defines fail closed rather than locking a partial task environment.
#[test]
fn mise_unreproduced_task_template_chains_fail_closed() {
    let chained = "[task_templates.base]\nextends = \"parent\"\ntools = { jq = \"1.8.0\" }\n[tasks.lint]\nextends = \"base\"\nrun = \"x\"\n";
    assert!(
        registry_of(Manager::Mise, &[("mise.toml", chained)], "mise.toml", "jq")
            .is_some_and(|why| why.contains("extends another template"))
    );
    let missing = "[tasks.lint]\nextends = \"missing\"\nrun = \"x\"\ntools = { jq = \"1.8.0\" }\n";
    assert!(
        registry_of(Manager::Mise, &[("mise.toml", missing)], "mise.toml", "jq")
            .is_some_and(|why| why.contains("template that is not defined"))
    );
}

/// A file mise never loads as configuration, which a FileSet gives the mise
/// manager, is looked up whatever the configurations around it set: no
/// `mise install` reads its tools with them. A configuration, a task file
/// one includes, and any file a `.miserc.toml` could rename into a
/// configuration still answer to the settings and variables around them.
#[test]
fn mise_settings_and_variables_skip_files_mise_never_loads() {
    let root = "[tools]\nnode = \"22.0.0\"\n\n[env]\nMBX_DISPLAY = \"plain\"\n\n[task_config]\nincludes = [\"tasks.toml\"]\n";
    let tools = "[tools]\nyarn = \"4.19.0\"\npoetry = \"2.5.2\"\n";
    let registry = |files: &[(&str, &str)], file: &str, name: &str| {
        mise_extract(files)
            .into_iter()
            .find(|(f, n, ..)| f == file && n == name)
            .unwrap_or_else(|| panic!("{file} {name}"))
            .3
    };
    let moved = Some("[settings in mise.toml may move where mise installs it from]".to_owned());
    for name in ["yarn", "poetry"] {
        let files = [
            ("mise.toml", root),
            ("crates/x/defaults.toml", tools),
            ("crates/x/mise.toml", tools),
            (
                "tasks.toml",
                "[test.tools]\nyarn = \"4.19.0\"\npoetry = \"2.5.2\"\n",
            ),
        ];
        assert_eq!(registry(&files, "crates/x/defaults.toml", name), None);
        assert_eq!(registry(&files, "crates/x/mise.toml", name), moved);
        assert_eq!(registry(&files, "tasks.toml", name), moved);
        let renamed = [
            ("mise.toml", root),
            (".miserc.toml", "env = [\"ci\"]\n"),
            ("crates/x/defaults.toml", tools),
        ];
        assert!(
            registry(&renamed, "crates/x/defaults.toml", name).is_some(),
            "{name}"
        );
    }
}

/// The Count's own repository: the lockfile tools his runner installs,
/// listed in `defaults.toml`, are looked up although the root `mise.toml`
/// sets variables a plugin could read.
#[test]
fn the_counts_lockfile_tool_defaults_are_looked_up() {
    let read = |path: &str| {
        std::fs::read_to_string(format!("{}/../../{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    };
    let (root, tasks, defaults) = (
        read("mise.toml"),
        read("tasks.toml"),
        read("crates/tools/src/lockfiles/defaults.toml"),
    );
    let found = mise_extract(&[
        ("mise.toml", &root),
        ("tasks.toml", &tasks),
        ("crates/tools/src/lockfiles/defaults.toml", &defaults),
    ]);
    for name in ["yarn", "uv"] {
        let (_, _, _, registry) = found
            .iter()
            .find(|(f, n, ..)| f == "crates/tools/src/lockfiles/defaults.toml" && n == name)
            .unwrap_or_else(|| panic!("{name}"));
        assert_eq!(registry, &None, "{name}");
    }
}

/// A `files` entry adds paths to a manager's built-in selection, and
/// `exclude` leaves out built-in and added paths alike.
#[test]
fn files_add_to_the_built_in_selection_and_exclude_still_narrows() {
    let mut config = config();
    config.managers = vec![Manager::Dockerfile];
    config.files = vec![patchula_config::FileSet {
        manager: Manager::Dockerfile,
        paths: pats(&["images/base.containerfile"]),
    }];
    config.exclude = pats(&["legacy/**"]);
    let scanner = Scanner::new(&config).unwrap();
    for path in ["Dockerfile", "app/Dockerfile", "images/base.containerfile"] {
        assert!(scanner.selected(Manager::Dockerfile, path), "{path}");
    }
    for path in ["legacy/Dockerfile", "images/other.containerfile"] {
        assert!(!scanner.selected(Manager::Dockerfile, path), "{path}");
    }
    config.files[0].paths = pats(&["legacy/base.containerfile"]);
    let scanner = Scanner::new(&config).unwrap();
    assert!(!scanner.selected(Manager::Dockerfile, "legacy/base.containerfile"));
}

/// A `mise` entry of `files` adds a tool list mise never loads, and every
/// configuration and task file mise's own rules find is still read: a file
/// task in a default task directory, and a task file a configuration
/// includes from elsewhere, which a later round reads. `exclude` leaves
/// out any of them.
#[test]
fn a_mise_file_set_adds_to_the_configurations_and_task_files_mise_reads() {
    let extract = |config: &patchula_config::Config, files: &[(&str, &str)]| {
        let files: Files = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), fixture(text)))
            .collect();
        let mut found: Vec<(String, String)> = Scanner::new(config)
            .unwrap()
            .extract(&files)
            .unwrap()
            .dependencies
            .into_iter()
            .map(|d| (d.file, d.name))
            .collect();
        found.sort();
        found
    };
    let pair = |file: &str, name: &str| (file.to_owned(), name.to_owned());
    let mut config = config();
    config.managers = vec![Manager::Mise];
    config.files = vec![patchula_config::FileSet {
        manager: Manager::Mise,
        paths: pats(&["crates/x/defaults.toml"]),
    }];
    let defaults = ("crates/x/defaults.toml", "[tools]\nyarn = \"4.19.0\"\n");
    let directories = [
        ("mise.toml", "[tools]\njq = \"1.7.1\"\n"),
        ("mise-tasks/build", "#MISE tools={gh=\"2.1.0\"}\n"),
        defaults,
    ];
    assert_eq!(
        extract(&config, &directories),
        [
            pair("crates/x/defaults.toml", "yarn"),
            pair("mise-tasks/build", "gh"),
            pair("mise.toml", "jq"),
        ]
    );
    let root = (
        "mise.toml",
        "[task_config]\nincludes = [\"ops/tasks.toml\"]\n[tools]\njq = \"1.7.1\"\n",
    );
    let included = [
        root,
        ("ops/tasks.toml", "[lint.tools]\nhk = \"1.2.0\"\n"),
        defaults,
    ];
    assert_eq!(
        extract(&config, &included),
        [
            pair("crates/x/defaults.toml", "yarn"),
            pair("mise.toml", "jq"),
            pair("ops/tasks.toml", "hk"),
        ]
    );
    let read: Files = [root, defaults]
        .iter()
        .map(|(path, text)| ((*path).to_owned(), fixture(text)))
        .collect();
    let tree = ["mise.toml", "ops/tasks.toml", "crates/x/defaults.toml"];
    assert_eq!(
        Scanner::new(&config).unwrap().more(&read, tree),
        ["ops/tasks.toml"]
    );
    config.exclude = pats(&["mise-tasks/**", "ops/**", "crates/**"]);
    assert_eq!(extract(&config, &directories), [pair("mise.toml", "jq")]);
    assert_eq!(extract(&config, &included), [pair("mise.toml", "jq")]);
    assert!(Scanner::new(&config).unwrap().more(&read, tree).is_empty());
}

/// The full extraction of `files`, as (file, name, package, registry).
fn mise_extract(files: &[(&str, &str)]) -> Vec<(String, String, String, Option<String>)> {
    let files: Files = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), fixture(text)))
        .collect();
    let mut config = config();
    config.managers = vec![Manager::Mise];
    config.files = vec![patchula_config::FileSet {
        manager: Manager::Mise,
        paths: patchula_config::Patterns::compile(&files.keys().cloned().collect::<Vec<_>>())
            .unwrap(),
    }];
    Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies
        .into_iter()
        .map(|d| {
            (
                d.file,
                d.name,
                d.package,
                d.registry.map(|r| r.recorded().to_owned()),
            )
        })
        .collect()
}

/// mise does not merge a tool's options across configuration files: the
/// highest-precedence file's entry (`mise.local.toml` over `mise.toml` over
/// `.tool-versions`, a folder's over its parent's) replaces the others
/// whole, options included, as the pinned mise does. An array lists with
/// its first request's options. Each entry is looked up with the options
/// mise lists it with.
#[test]
fn mise_options_come_from_the_entry_mise_lists_with() {
    let found = mise_extract(&[
        (
            "mise.toml",
            "[tools]\njq = { version = \"1.7.1\", foo = \"base\" }\nnode = [{ version = \"24.2.0\", os = [\"linux\"] }, \"22.1.0\"]\n",
        ),
        (
            "mise.local.toml",
            "[tools]\njq = { version = \"1.7.0\", bar = \"local\" }\n",
        ),
        ("app/mise.toml", "[tools]\njq = \"1.6.0\"\n"),
    ]);
    let packages: Vec<_> = found
        .iter()
        .map(|(file, _, package, registry)| (file.as_str(), package.as_str(), registry.clone()))
        .collect();
    assert_eq!(
        packages,
        [
            ("app/mise.toml", "jq", None),
            ("mise.local.toml", r#"jq[bar="local"]"#, None),
            ("mise.toml", r#"jq[foo="base"]"#, None),
            ("mise.toml", r#"node[os=["linux"]]"#, None),
            ("mise.toml", r#"node[os=["linux"]]"#, None),
        ]
    );
}

/// A task's tool is a runtime request: mise layers its [tools] entry's
/// options under the task's own, choosing by version. The Count does not
/// reproduce that, so a task's tool is refused when either has options in a
/// table; brackets on its name are part of the tool and pass.
#[test]
fn mise_task_tools_with_options_are_refused() {
    let found = mise_extract(&[
        (
            "mise.toml",
            r#"[task_config]
includes = ["tasks.toml"]
[tools]
jq = { version = "1.7.1", foo = "base" }
[tasks.a]
tools = { jq = "1.7.1", node = { version = "24.2.0", os = ["linux"] }, "github:o/r[bin=r]" = "1.0.0" }
"#,
        ),
        ("tasks.toml", "[b.tools]\njq = \"1.7.0\"\nuv = \"0.13.6\"\n"),
        // A folder below the task's is not part of its configuration.
        (
            "app/mise.toml",
            "[tools]\nuv = { version = \"0.13.6\", foo = \"app\" }\n",
        ),
    ]);
    let refused = |file: &str, name: &str| {
        found
            .iter()
            .find(|(f, n, _, _)| f == file && n == name)
            .unwrap_or_else(|| panic!("{file} {name}"))
            .3
            .clone()
    };
    let task = Some(
        "[mise layers the options of a task's tool over those of its [tools] entry in a way the \
         Count does not reproduce, so a task's tool is looked up only when neither has options in \
         a table]"
            .to_owned(),
    );
    assert_eq!(refused("mise.toml", "node"), task);
    assert_eq!(refused("tasks.toml", "jq"), task);
    assert_eq!(refused("tasks.toml", "uv"), None);
    assert_eq!(refused("mise.toml", "github:o/r[bin=r]"), None);
    let jq: Vec<_> = found
        .iter()
        .filter(|(f, n, _, _)| f == "mise.toml" && n == "jq")
        .map(|(_, _, package, registry)| (package.as_str(), registry.clone()))
        .collect();
    assert_eq!(jq, [(r#"jq[foo="base"]"#, None), ("jq", task.clone())]);
}

/// http and s3 tools are skipped only without the option mise lists them
/// with, read from the options as mise reads them; s3 reads it per platform
/// too, http only at the top level. A refused entry fails its lookup rather
/// than look skipped.
#[test]
fn mise_unlisted_backends_read_the_parsed_options() {
    let found = mise_extract(&[(
        "mise.toml",
        r#"[tools]
"s3:a" = { version = "1.0.0", platforms = { linux-x64 = { version_list_url = "s3://b/a.json" } } }
"s3:b" = { version = "1.0.0", platforms_linux_x64_version_prefix = "tools/b/" }
"http:c" = { version = "1.0.0", platforms = { linux-x64 = { version_list_url = "https://x.example/c" } } }
"http:d[version_list_url=https://x.example/d]" = "1.0.0"
"http:e[bin=e]" = { version = "1.0.0", version_list_url = "https://x.example/e" }
"http:f" = { version = "1.0.0", url = "https://x.example/f", note = "a version_list_url=x" }
"http:g" = { version = "1.0.0", url = 'https://x.example/{{ os(macos="darwin") }}' }
"#,
    )]);
    let names: Vec<_> = found
        .iter()
        .map(|(_, name, _, registry)| (name.as_str(), registry.is_some()))
        .collect();
    assert_eq!(
        names,
        [
            ("s3:a", false),
            ("s3:b", false),
            ("http:d[version_list_url=https://x.example/d]", false),
            ("http:e[bin=e]", true),
        ]
    );
}

/// A repository besides Maven Central, Google's and the Gradle Plugin
/// Portal fails every lookup of the build however it is filtered — the
/// Count does not weigh `content` or `exclusiveContent` — and a warning
/// says once which file and address did it. Spring Boot's Shibboleth
/// repository, `includeGroup`s and all, fails the same way.
#[test]
fn gradle_another_repository_fails_every_lookup_once_named() {
    let build = r#"plugins { id 'java' }
repositories {
    mavenCentral()
    maven {
        url = "https://build.shibboleth.net/maven/releases/"
        content {
            includeGroup "org.opensaml"
            includeGroup "net.shibboleth"
        }
    }
}
dependencies {
    implementation "org.springframework:spring-core:6.1.0"
    implementation "org.opensaml:opensaml-core:4.3.0"
}
"#;
    let files = read_files([("build.gradle".into(), build.into())]);
    let mut config = config();
    config.managers = vec![Manager::Gradle];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    assert_eq!(extraction.warnings.len(), 1, "{:?}", extraction.warnings);
    let warning = &extraction.warnings[0];
    assert!(
        warning.message.contains("build.gradle")
            && warning.message.contains("build.shibboleth.net")
            && warning.message.contains("this build's lookups fail"),
        "{warning}"
    );
    for name in [
        "org.springframework:spring-core",
        "org.opensaml:opensaml-core",
    ] {
        let reason = extraction
            .dependencies
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("{name}"))
            .registry
            .as_ref()
            .map(|r| r.recorded())
            .unwrap_or("");
        assert!(
            reason.contains("build.gradle") && reason.contains("build.shibboleth.net"),
            "{name}: {reason}"
        );
    }
}

/// When the include chain runs past the read rounds, the file it still
/// names is unreadable with a reason that says so, and the build's lookups
/// fail with that reason rather than "a file it names".
#[test]
fn a_deeper_include_chain_fails_saying_the_rounds_ran_out() {
    let lookup = |files: &[(&str, &str)]| {
        registry_of(
            Manager::Gradle,
            files,
            "build.gradle",
            "org.springframework:spring-core",
        )
    };
    let files = [
        (
            "build.gradle",
            "plugins { id 'java' }\nrepositories { mavenCentral() }\ndependencies { implementation \"org.springframework:spring-core:6.1.0\" }\n",
        ),
        ("lib/build.gradle", UNREAD_DEEP),
    ];
    let reason = lookup(&files).unwrap();
    assert!(
        reason.contains("include chain deeper than 16 rounds starting at lib/build.gradle"),
        "{reason}"
    );
}

/// mise installs an npm tool in its own folder (the embedded aube, aube's
/// binary, Bun) or globally (npm, pnpm), so no `.npmrc`, `.yarnrc.yml` or
/// `bunfig.toml` of the project moves it, however it names a registry.
#[test]
fn npm_settings_files_do_not_move_mise_npm_tools() {
    for (path, text) in [
        (".npmrc", "registry=https://npm.acme.dev/\n"),
        (".npmrc", "\"registry\"=https://npm.acme.dev/\n"),
        (".yarnrc.yml", "npmRegistryServer: https://npm.acme.dev\n"),
        (".yarnrc.yml", "npmRegistryServer: [unclosed\n"),
        (
            "bunfig.toml",
            "[install]\nregistry = \"https://npm.acme.dev\"\n",
        ),
    ] {
        for client in ["auto", "npm", "pnpm", "bun", "aube_cli"] {
            let config = format!(
                "[tools]\n\"npm:markdownlint-cli\" = \"1\"\n\n[settings]\nnpm.package_manager = \"{client}\"\n"
            );
            let found = registry_of(
                Manager::Mise,
                &[("mise.toml", &config), (path, text)],
                "mise.toml",
                "npm:markdownlint-cli",
            );
            assert_eq!(found, None, "{client} {path}: {text:?}");
        }
    }
}

/// A registry, index or proxy that the project's mise `[env]` or
/// `[settings]` sets fails the lookup of every tool whose installer reads
/// it, rather than looking the tool up on the public registry, where the
/// same name may be someone else's package. The other tools in the same
/// configuration are still looked up.
#[test]
fn mise_tools_fail_where_env_or_settings_redirect_their_registry() {
    let tools = "[tools]\nnode = \"22.0.0\"\njq = \"1.7.1\"\n\"npm:@acme/cli\" = \"1.0.0\"\n\"npm:prettier\" = \"3.0.0\"\nmarkdownlint-cli2 = \"0.1.0\"\n\"pipx:acme-cli\" = \"1.0.0\"\nansible = \"10.0.0\"\n\"cargo:ripgrep\" = \"14.0.0\"\n\"go:acme.dev/tool\" = \"1.0.0\"\n";
    const NPM: &[&str] = &["npm:@acme/cli", "npm:prettier", "markdownlint-cli2"];
    const PYPI: &[&str] = &["pipx:acme-cli", "ansible"];
    const CARGO: &[&str] = &["cargo:ripgrep"];
    const GO: &[&str] = &["go:acme.dev/tool"];
    let all: Vec<&str> = ["node", "jq"]
        .into_iter()
        .chain(NPM.iter().chain(PYPI).chain(CARGO).chain(GO).copied())
        .collect();
    let lookup = |text: &str, name: &str| {
        registry_of(Manager::Mise, &[("mise.toml", text)], "mise.toml", name)
    };
    for (extra, moved) in [
        // npm's spelling, which mise's embedded aube reads wherever mise
        // exports `[env]`, scoped or not.
        ("[env]\nNPM_CONFIG_REGISTRY = \"https://npm.acme.dev\"", NPM),
        (
            "[env]\nnpm_config_registry = \"https://registry.npmjs.org/\"",
            NPM,
        ),
        (
            "[env]\n\"npm_config_@acme:registry\" = \"https://npm.acme.dev\"",
            NPM,
        ),
        (
            "[env]\nPNPM_CONFIG_REGISTRY = \"https://npm.acme.dev\"\n\n[settings]\nnpm.package_manager = \"pnpm\"",
            NPM,
        ),
        (
            "[env]\nUV_INDEX_URL = \"https://pypi.acme.dev/simple\"",
            PYPI,
        ),
        (
            "[env]\nUV_EXTRA_INDEX_URL = \"https://pypi.acme.dev/simple\"",
            PYPI,
        ),
        (
            "[env]\nPIP_EXTRA_INDEX_URL = \"https://pypi.acme.dev/simple\"",
            PYPI,
        ),
        (
            "[settings]\npypi.registry_url = \"https://pypi.acme.dev/simple\"",
            PYPI,
        ),
        ("[env]\nCARGO_REGISTRY_DEFAULT = \"acme\"", CARGO),
        (
            "[env]\nCARGO_REGISTRIES_ACME_INDEX = \"sparse+https://crates.acme.dev/\"",
            CARGO,
        ),
        ("[settings]\ncargo.registry_name = \"acme\"", CARGO),
        ("[env]\nGOPROXY = \"https://goproxy.acme.dev\"", GO),
        ("[env]\nGOPRIVATE = \"acme.dev\"", GO),
    ] {
        let text = format!("{tools}\n{extra}\n");
        for name in &all {
            assert_eq!(
                fails(lookup(&text, name)),
                moved.contains(name),
                "{extra}: {name}"
            );
        }
        // The lookup fails with the reason, never a registry to read.
        let reason = lookup(&text, moved[0]).unwrap();
        assert!(
            reason.contains("settings in mise.toml may move where mise installs it from"),
            "{extra}: {reason}"
        );
    }
    // pnpm's own spelling reaches only an installer that runs as its own
    // process; mise's default, the embedded aube, reads npm's alone.
    let embedded = format!("{tools}\n[env]\nPNPM_CONFIG_REGISTRY = \"https://npm.acme.dev\"\n");
    for name in NPM {
        assert_eq!(lookup(&embedded, name), None, "{name}");
    }
}

/// A `.npmrc` or `.yarnrc.yml` the Count did not read may set any registry,
/// so packages under it fail their lookups instead of reading npmjs, even
/// when a readable file further up names their scope.
#[test]
fn an_unread_npm_settings_file_fails_lookups_under_it() {
    for (leaf, unread) in [(".npmrc", UNREAD), (".yarnrc.yml", UNREAD_DEEP)] {
        let files = read_files([
            (
                ".npmrc".into(),
                "@acme:registry=https://npm.acme.dev\n".into(),
            ),
            (format!("app/{leaf}"), unread.into()),
            (
                "app/package.json".into(),
                r#"{"dependencies":{"left-pad":"1.0.0","@acme/ui":"1.0.0"}}"#.into(),
            ),
        ]);
        let extraction = Scanner::new(&config()).unwrap().extract(&files).unwrap();
        for name in ["left-pad", "@acme/ui"] {
            let registry = extraction
                .dependencies
                .iter()
                .find(|d| d.name == name)
                .unwrap()
                .registry
                .as_ref()
                .map(|r| r.recorded().to_owned());
            assert!(
                registry
                    .as_deref()
                    .is_some_and(|r| r.contains("could not read")),
                "{leaf} {name}: {registry:?}"
            );
        }
    }
}

/// Bun's `bunfig.toml` names registries like an `.npmrc` in its directory
/// and wins over one there, as Bun reads it after `.npmrc`: a scope moves
/// that scope's packages, a default registry moves the rest, and a file
/// without registries changes nothing. That holds whether the manifests
/// are npm's or, with npm disabled, Bun's.
#[test]
fn bun_packages_take_their_registry_from_bunfig() {
    let files = read_files([
        (
            "package.json".into(),
            r#"{"dependencies":{"react":"^18.0.0","@acme/ui":"^1.0.0","@corp/x":"1.0.0"}}"#.into(),
        ),
        (
            "bun.lock".into(),
            r#"{"packages":{"react":["react@18.0.0","",{}],"@acme/ui":["@acme/ui@1.0.0","",{}]}}"#.into(),
        ),
        (".npmrc".into(), "@acme:registry=https://npmrc.acme.dev/\n".into()),
        (
            "bunfig.toml".into(),
            "[install.scopes]\nacme = \"https://npm.acme.dev/\"\n\"@corp\" = { url = \"https://corp.dev/npm/\", token = \"$CORP_TOKEN\" }\n[test]\nroot = \"src\"\n".into(),
        ),
        ("app/package.json".into(), r#"{"dependencies":{"left-pad":"1.0.0","@acme/cli":"1.0.0"}}"#.into()),
        (
            "app/bunfig.toml".into(),
            "[install]\nregistry = { url = \"https://mirror.acme.dev/\", token = \"$NPM_TOKEN\" }\n".into(),
        ),
        ("plain/package.json".into(), r#"{"dependencies":{"is-odd":"1.0.0"}}"#.into()),
        ("plain/bunfig.toml".into(), "telemetry = false\n[install]\nexact = true\n".into()),
    ]);
    let mut bun_only = config();
    bun_only.managers = vec![Manager::Bun];
    for config in [config(), bun_only] {
        let scanner = Scanner::new(&config).unwrap();
        assert!(scanner.needs("bunfig.toml") && scanner.needs("app/bunfig.toml"));
        let extraction = scanner.extract(&files).unwrap();
        let registry = |file: &str, name: &str| {
            extraction
                .dependencies
                .iter()
                .find(|d| d.file == file && d.name == name)
                .unwrap_or_else(|| panic!("{file} {name}"))
                .registry
                .as_ref()
                .map(|r| r.recorded().to_owned())
        };
        let acme = Some("https://npm.acme.dev".to_owned());
        assert_eq!(registry("package.json", "@acme/ui"), acme);
        assert_eq!(
            registry("package.json", "@corp/x").as_deref(),
            Some("https://corp.dev/npm")
        );
        assert_eq!(registry("package.json", "react"), None);
        // The nearer default registry moves the unscoped package; the
        // root's scope still names the scoped one.
        assert_eq!(
            registry("app/package.json", "left-pad").as_deref(),
            Some("https://mirror.acme.dev")
        );
        assert_eq!(registry("app/package.json", "@acme/cli"), acme);
        assert_eq!(registry("plain/package.json", "is-odd"), None);
        assert!(
            !extraction
                .warnings
                .iter()
                .any(|w| w.message.contains("bunfig")),
            "{:?}",
            extraction.warnings
        );
    }
}

/// A `bunfig.toml` the Count did not read, or cannot fully understand,
/// may set any registry, so every package under it fails its lookup, and
/// one naming an environment variable fails the packages it steers.
#[test]
fn a_bunfig_the_count_cannot_read_fails_lookups_under_it() {
    for (bunfig, all) in [
        (UNREAD, true),
        ("[install\n", true),
        ("[install]\nregistries = \"https://npm.acme.dev/\"\n", true),
        (
            "[install]\nregistry = { url = \"https://npm.acme.dev/\", mirror = \"x\" }\n",
            true,
        ),
        ("[install.scopes]\nacme = { token = \"$T\" }\n", true),
        ("[install.scopes]\nacme = \"$ACME_REGISTRY\"\n", false),
    ] {
        let files = read_files([
            (
                ".npmrc".into(),
                "@acme:registry=https://npm.acme.dev\n".into(),
            ),
            ("app/bunfig.toml".into(), bunfig.into()),
            (
                "app/package.json".into(),
                r#"{"dependencies":{"left-pad":"1.0.0","@acme/ui":"1.0.0"}}"#.into(),
            ),
            (
                "other/package.json".into(),
                r#"{"dependencies":{"is-odd":"1.0.0"}}"#.into(),
            ),
        ]);
        let extraction = Scanner::new(&config()).unwrap().extract(&files).unwrap();
        let registry = |file: &str, name: &str| {
            extraction
                .dependencies
                .iter()
                .find(|d| d.file == file && d.name == name)
                .unwrap()
                .registry
                .as_ref()
                .map(|r| r.recorded().to_owned())
        };
        assert!(
            fails(registry("app/package.json", "@acme/ui")),
            "{bunfig:?}"
        );
        assert_eq!(
            fails(registry("app/package.json", "left-pad")),
            all,
            "{bunfig:?}"
        );
        // A file only steers the packages at or below it.
        assert_eq!(registry("other/package.json", "is-odd"), None, "{bunfig:?}");
        // The file's name is said once in a warning.
        if bunfig != UNREAD {
            assert!(
                extraction
                    .warnings
                    .iter()
                    .any(|w| w.message.contains("app/bunfig.toml")),
                "{bunfig:?}: {:?}",
                extraction.warnings
            );
        }
    }
}

/// A Gemfile.lock the Count did not read may record any remote, so the gems
/// it could steer fail their lookups instead of trusting the Gemfile, and an
/// unread aube-lock.yaml fails like npm's locks.
#[test]
fn an_unread_lockfile_is_not_an_absent_one() {
    let mut config = config();
    config.managers = vec![Manager::Bundler];
    for unread in [UNREAD, UNREAD_DEEP] {
        let files = read_files([
            (
                "Gemfile".into(),
                "source \"https://rubygems.org\"\ngem \"foo\", \"~> 1.0\"\n".into(),
            ),
            ("Gemfile.lock".into(), unread.into()),
        ]);
        let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
        let registry = extraction
            .dependencies
            .iter()
            .find(|d| d.name == "foo")
            .unwrap()
            .registry
            .as_ref()
            .map(|r| r.recorded().to_owned());
        assert!(
            registry
                .as_deref()
                .is_some_and(|r| r.contains("could not read")),
            "{unread:?}: {registry:?}"
        );
    }
    let files = read_files([
        (
            "package.json".into(),
            r#"{"dependencies":{"left-pad":"1.0.0"}}"#.into(),
        ),
        ("aube-lock.yaml".into(), UNREAD.into()),
    ]);
    let error = Scanner::new(&self::config())
        .unwrap()
        .extract(&files)
        .unwrap_err();
    assert!(error.contains("could not read this lockfile"), "{error}");
}

/// An unread mise config may include a configuration in any folder through
/// `task_config`, so the tools of every other mise configuration fail their
/// lookups rather than read the public backends.
#[test]
fn an_unread_mise_config_may_govern_any_other() {
    let mut config = config();
    config.managers = vec![Manager::Mise];
    let files = read_files([
        ("config/mise.toml".into(), UNREAD.into()),
        (
            "other/mise.toml".into(),
            "[tools]\n\"npm:prettier\" = \"3.3.0\"\n".into(),
        ),
    ]);
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let dep = extraction
        .dependencies
        .iter()
        .find(|d| d.file == "other/mise.toml")
        .expect("the readable configuration is still extracted");
    assert!(
        dep.registry
            .as_ref()
            .map(|r| r.recorded())
            .is_some_and(|r| r.contains("config/mise.toml")),
        "{:?}",
        dep.registry
    );
}

/// A crate named `mise` is not mise configuration: its `Cargo.toml`
/// under `crates/mise/` holds `[package]` and `[dependencies]`, which as
/// mise settings would fail every mise tool's lookup.
#[test]
fn a_cargo_manifest_in_a_mise_folder_fails_no_mise_lookup() {
    let tools =
        "[tools]\njq = \"1.7.1\"\n\"npm:prettier\" = \"3.3.0\"\n\"cargo:ripgrep\" = \"14.0.0\"\n";
    let manifest = "[package]\nname = \"patchula-mise\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1\"\n";
    let mut config = config();
    config.managers = vec![Manager::Mise, Manager::Cargo];
    for (manifest_path, tasks_path) in [
        ("crates/mise/Cargo.toml", "crates/mise/tasks.toml"),
        ("mise/Cargo.toml", ".mise/tools.toml"),
    ] {
        let files = read_files([
            ("mise.toml".into(), tools.into()),
            (
                "Cargo.toml".into(),
                "[workspace]\nmembers = [\"crates/*\"]\n".into(),
            ),
            (manifest_path.into(), manifest.into()),
            (tasks_path.into(), "[build]\nrun = \"cargo build\"\n".into()),
        ]);
        let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
        for name in ["jq", "npm:prettier", "cargo:ripgrep"] {
            let dep = extraction
                .dependencies
                .iter()
                .find(|d| d.file == "mise.toml" && d.name == name)
                .unwrap_or_else(|| panic!("{name}"));
            let registry = dep.registry.as_ref().map(|r| r.recorded());
            assert!(
                !fails(registry.map(str::to_owned)),
                "{manifest_path} {name}: {registry:?}"
            );
        }
    }
    // A real configuration in the same folder still counts.
    let files = read_files([
        ("mise.toml".into(), tools.into()),
        (
            "mise/config.toml".into(),
            "[settings]\nurl_replacements = { \"https://github.com\" = \"https://git.acme.dev\" }\n".into(),
        ),
    ]);
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let dep = extraction
        .dependencies
        .iter()
        .find(|d| d.name == "jq")
        .unwrap();
    assert!(
        dep.registry
            .as_ref()
            .map(|r| r.recorded())
            .is_some_and(|r| r.contains("mise/config.toml")),
        "{:?}",
        dep.registry
    );
}

/// The Count reads no action's inputs. A version written into a step's
/// `with:` is listed as skipped at its line, as written, and an expression
/// a version-file input or a boolean is not a version.
#[test]
fn version_inputs_in_steps_are_skipped_not_tracked() {
    let mut config = config();
    config.managers = vec![Manager::GithubActions];
    let workflow = "jobs:\n  check:\n    steps:\n      - uses: actions/setup-node@v4\n        with: {node-version: '20'}\n      - uses: golangci/golangci-lint-action@v6\n        with:\n          version: v2.3\n      - uses: actions/setup-go@v5\n        with:\n          go-version-file: go.mod\n      - uses: actions/setup-node@v4\n        with:\n          node-version: ${{ matrix.node }}\n      - uses: actions/setup-python@v5\n        with:\n          python-version: 3.10\n          cache: pip\n      - uses: example/flag@v1\n        with:\n          version: true\n";
    let action = "runs:\n  using: composite\n  steps:\n    - uses: oven-sh/setup-bun@v2\n      with:\n        bun-version: latest\n";
    let extraction = Scanner::new(&config)
        .unwrap()
        .extract(&read_files([
            (".github/workflows/ci.yml".into(), workflow.into()),
            ("action.yml".into(), action.into()),
        ]))
        .unwrap();
    assert!(extraction.warnings.is_empty(), "{:?}", extraction.warnings);
    assert!(
        extraction
            .dependencies
            .iter()
            .all(|d| d.kind == DependencyKind::Action),
        "{:?}",
        extraction.dependencies
    );
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.file.as_str(), s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (
                ".github/workflows/ci.yml",
                Some(5),
                "actions/setup-node node-version: 20"
            ),
            (
                ".github/workflows/ci.yml",
                Some(8),
                "golangci/golangci-lint-action version: v2.3"
            ),
            (
                ".github/workflows/ci.yml",
                Some(17),
                "actions/setup-python python-version: 3.10"
            ),
            (
                "action.yml",
                Some(6),
                "oven-sh/setup-bun bun-version: latest"
            ),
        ]
    );
    assert!(extraction.skipped[0].reason.contains("`.tool-versions`"));
    assert!(extraction.skipped[0].reason.contains("`node-version-file`"));
    assert!(extraction.skipped[1].reason.contains("`version-file`"));
}

/// A version input a custom extractor reads is tracked, so it is not listed
/// as skipped; another input in the same file still is.
#[test]
fn a_version_input_a_custom_extractor_reads_is_not_skipped() {
    let mut config = config();
    config.managers = vec![Manager::GithubActions, Manager::Regex];
    config.extractors.push(patchula_config::Extractor {
        note: String::new(),
        paths: pats(&["action.yml"]),
        patterns: vec![re(r#"version: "(?<current>[^"]+)" # jdx/mise"#)],
        source: "github-releases".into(),
        dependency: "jdx/mise".into(),
        package: "jdx/mise".into(),
        scheme: "loose".into(),
        extract: Some(re(r"^v?(?<version>.*)$")),
        registry: None,
    });
    let action = "runs:\n  using: composite\n  steps:\n    - uses: jdx/mise-action@v5\n      with:\n        version: \"2026.12.0\" # jdx/mise\n    - uses: oven-sh/setup-bun@v2\n      with:\n        bun-version: 1.3.0\n";
    let extraction = Scanner::new(&config)
        .unwrap()
        .extract(&read_files([("action.yml".into(), action.into())]))
        .unwrap();
    assert!(
        extraction
            .dependencies
            .iter()
            .any(|d| d.name == "jdx/mise" && d.current == "2026.12.0"),
        "{:?}",
        extraction.dependencies
    );
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| s.value.as_str())
        .collect();
    assert_eq!(skipped, ["oven-sh/setup-bun bun-version: 1.3.0"]);
}

/// The repository's own config tracks the mise release wherever it is pinned:
/// the server image, the published action, and the shared action every
/// workflow sets mise up through, all at one version.
#[test]
fn the_repositorys_mise_pins_are_all_tracked() {
    const PINS: [&str; 3] = [
        ".github/actions/mise/action.yml",
        "action.yml",
        "image/mise.melange.yaml",
    ];
    let root = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    let mut config = patchula_config::load(&root.join("patchula.pkl")).unwrap();
    config.managers = vec![Manager::GithubActions, Manager::Regex];
    let mut paths: Vec<String> = std::fs::read_dir(root.join(".github/workflows"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".yml"))
        .map(|name| format!(".github/workflows/{name}"))
        .collect();
    let workflows = paths.len();
    paths.extend(PINS.map(String::from));
    let entries: Vec<(String, String)> = paths
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(root.join(&path)).unwrap();
            (path, text)
        })
        .collect();
    for (path, text) in &entries[..workflows] {
        assert!(
            !text.contains("uses: jdx/mise-action@"),
            "{path}: set mise up with $/.github/actions/mise"
        );
    }
    let files: Files = entries
        .into_iter()
        .map(|(path, text)| (path, text.into()))
        .collect();
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    // A `version` input the extractor misses would be listed here.
    assert!(extraction.skipped.is_empty(), "{:?}", extraction.skipped);
    let pins: Vec<_> = extraction
        .dependencies
        .iter()
        .filter(|d| d.package == "ghcr.io/jdx/mise")
        .collect();
    let mut pinned: Vec<_> = pins.iter().map(|d| d.file.as_str()).collect();
    pinned.sort_unstable();
    assert_eq!(pinned, PINS, "{pins:?}");
    let versions: std::collections::BTreeSet<_> = pins.iter().map(|d| d.current.as_str()).collect();
    assert_eq!(versions.len(), 1, "{versions:?}");
}

/// A reusable workflow call's `with:` is the callee's business like a
/// step's, so a literal version it passes is listed as skipped too.
#[test]
fn version_inputs_in_reusable_workflow_calls_are_skipped() {
    let mut config = config();
    config.managers = vec![Manager::GithubActions];
    let workflow = "jobs:\n  build:\n    uses: octo/shared/.github/workflows/build.yml@v1\n    with:\n      node-version: \"22.1.0\"\n      target: release\n";
    let extraction = Scanner::new(&config)
        .unwrap()
        .extract(&read_files([(
            ".github/workflows/ci.yml".into(),
            workflow.into(),
        )]))
        .unwrap();
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [(
            Some(5),
            "octo/shared/.github/workflows/build.yml node-version: 22.1.0"
        )]
    );
}

/// A version input that reads the job's build matrix is listed through the
/// matrix: each literal entry of the key it reads, and each `include` entry
/// that sets that key, once however many inputs read it. Keys no version
/// input reads, and a matrix built by an expression, are not listed.
#[test]
fn matrix_entries_a_version_input_reads_are_skipped() {
    let mut config = config();
    config.managers = vec![Manager::GithubActions];
    let workflow = r#"jobs:
  test:
    strategy:
      matrix:
        os: [ubuntu-24.04, macos-15]
        node:
          - "20.11.0"
          - 22.1
        python: ["3.10"]
        include:
          - node: 24.0.0
            experimental: true
          - os: windows-2025
    steps:
      - uses: actions/setup-node@v6
        with:
          node-version: ${{ matrix.node }}
      - uses: actions/setup-node@v6
        with:
          node-version: ${{matrix.node}}
      - uses: actions/setup-python@v5
        with:
          python-version: ${{ matrix.python }}
      - uses: actions/checkout@v6
        with:
          ref: ${{ matrix.os }}
  dynamic:
    strategy:
      matrix: ${{ fromJSON(needs.plan.outputs.matrix) }}
    steps:
      - uses: actions/setup-go@v5
        with:
          go-version: ${{ matrix.go }}
  shared:
    strategy:
      matrix:
        go: ["1.24.1"]
    uses: octo/shared/.github/workflows/go.yml@v1
    with:
      go-version: ${{ matrix.go }}
"#;
    let extraction = Scanner::new(&config)
        .unwrap()
        .extract(&read_files([(
            ".github/workflows/ci.yml".into(),
            workflow.into(),
        )]))
        .unwrap();
    assert!(extraction.warnings.is_empty(), "{:?}", extraction.warnings);
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (Some(7), "actions/setup-node node-version: 20.11.0"),
            (Some(8), "actions/setup-node node-version: 22.1"),
            (Some(11), "actions/setup-node node-version: 24.0.0"),
            (Some(9), "actions/setup-python python-version: 3.10"),
            (
                Some(37),
                "octo/shared/.github/workflows/go.yml go-version: 1.24.1"
            ),
        ]
    );
    assert!(
        extraction.skipped[0].reason.contains("`matrix.node`"),
        "{}",
        extraction.skipped[0].reason
    );
}

/// Matrix entries reached through a YAML alias are read at their anchor:
/// listed once, at the anchor's line, as written there.
#[test]
fn aliased_matrix_entries_are_listed_once_at_their_anchor() {
    let mut config = config();
    config.managers = vec![Manager::GithubActions];
    let workflow = r#"jobs:
  a:
    strategy:
      matrix:
        python: &pythons [3.10, "3.12"]
    steps:
      - uses: actions/setup-python@v5
        with:
          python-version: ${{ matrix.python }}
  b:
    strategy:
      matrix:
        python: *pythons
    steps:
      - uses: actions/setup-python@v5
        with:
          python-version: ${{ matrix.python }}
"#;
    let extraction = Scanner::new(&config)
        .unwrap()
        .extract(&read_files([(
            ".github/workflows/ci.yml".into(),
            workflow.into(),
        )]))
        .unwrap();
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (Some(5), "actions/setup-python python-version: 3.10"),
            (Some(5), "actions/setup-python python-version: 3.12"),
        ]
    );
}

/// An input reads the matrix wherever its expression names a key: with a
/// default, by index, or in another case, as GitHub reads property names.
#[test]
fn matrix_keys_are_read_anywhere_in_the_expression_in_any_case() {
    let mut config = config();
    config.managers = vec![Manager::GithubActions];
    let workflow = r#"jobs:
  test:
    strategy:
      matrix:
        node: ["22.1.0"]
        go: ["1.24.1"]
        ruby: ["3.4.1"]
    steps:
      - uses: actions/setup-node@v6
        with:
          node-version: ${{ matrix.node || '20' }}
      - uses: actions/setup-go@v5
        with:
          go-version: ${{ matrix['go'] }}
      - uses: ruby/setup-ruby@v1
        with:
          ruby-version: ${{ MATRIX.Ruby }}
"#;
    let extraction = Scanner::new(&config)
        .unwrap()
        .extract(&read_files([(
            ".github/workflows/ci.yml".into(),
            workflow.into(),
        )]))
        .unwrap();
    let skipped: Vec<_> = extraction
        .skipped
        .iter()
        .map(|s| (s.line, s.value.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (Some(5), "actions/setup-node node-version: 22.1.0"),
            (Some(6), "actions/setup-go go-version: 1.24.1"),
            (Some(7), "ruby/setup-ruby ruby-version: 3.4.1"),
        ]
    );
}

/// Each extracted reference that takes its version from a root entry, as
/// (file, name, current, root file, root pointer).
fn inherited(deps: &[patchula_manager::Dependency]) -> Vec<(&str, &str, &str, &str, &str)> {
    let mut out: Vec<_> = deps
        .iter()
        .filter_map(|d| match &d.form {
            patchula_manager::EditForm::Inherited { file, pointer } => Some((
                d.file.as_str(),
                d.name.as_str(),
                d.current.as_str(),
                file.as_str(),
                pointer.as_str(),
            )),
            _ => None,
        })
        .collect();
    out.sort();
    out
}
/// The extracted dependency `name` declares in `file`.
fn declared<'a>(
    deps: &'a [patchula_manager::Dependency],
    file: &str,
    name: &str,
) -> &'a patchula_manager::Dependency {
    deps.iter()
        .find(|d| d.file == file && d.name == name)
        .unwrap_or_else(|| panic!("{file} {name}: {deps:#?}"))
}

/// A `workspace = true` member names the nearest workspace root's entry and
/// takes its requirement; a member that declares its own requirement keeps
/// it, and a reference with no entry above it declares nothing.
#[test]
fn cargo_workspace_members_inherit_the_root_entry() {
    let mut config = config();
    config.managers = vec![Manager::Cargo];
    let files = read_files([
        (
            "Cargo.toml".into(),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nserde = \"1.0\"\nanyhow = { version = \"1.0.80\" }\n".into(),
        ),
        (
            "crates/a/Cargo.toml".into(),
            "[package]\nname = \"a\"\n[dependencies]\nserde.workspace = true\nmissing = { workspace = true }\n[dev-dependencies]\nanyhow = { workspace = true, features = [\"backtrace\"] }\n".into(),
        ),
        (
            "crates/b/Cargo.toml".into(),
            "[package]\nname = \"b\"\n[dependencies]\nserde = \"1.0.200\"\n".into(),
        ),
    ]);
    let deps = Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    assert_eq!(
        inherited(&deps),
        [
            (
                "crates/a/Cargo.toml",
                "anyhow",
                "1.0.80",
                "Cargo.toml",
                "/workspace/dependencies/anyhow"
            ),
            (
                "crates/a/Cargo.toml",
                "serde",
                "1.0",
                "Cargo.toml",
                "/workspace/dependencies/serde"
            ),
        ]
    );
    assert_eq!(
        declared(&deps, "crates/a/Cargo.toml", "anyhow").kind,
        DependencyKind::Development
    );
    for (file, name) in [
        ("Cargo.toml", "serde"),
        ("Cargo.toml", "anyhow"),
        ("crates/b/Cargo.toml", "serde"),
    ] {
        let dep = declared(&deps, file, name);
        assert!(
            matches!(dep.form, patchula_manager::EditForm::Scalar(_)),
            "{dep:?}"
        );
    }
    // The root entry's pointer is where a reference says it is.
    let root = declared(&deps, "Cargo.toml", "serde");
    assert_eq!(root.location.pointer, "/workspace/dependencies/serde");
    assert!(!deps.iter().any(|d| d.name == "missing"), "{deps:#?}");
}

/// Under central package management a versionless `PackageReference`
/// inherits the nearest `Directory.Packages.props` entry, matched without
/// regard to case; `VersionOverride` keeps the project's own version, and
/// a package the central file does not list declares nothing.
#[test]
fn nuget_central_package_management_references_inherit_the_props_entry() {
    let mut config = config();
    config.managers = vec![Manager::Nuget];
    let files = read_files([
        (
            "Directory.Packages.props".into(),
            "<Project><ItemGroup>\n<PackageVersion Include=\"Serilog\" Version=\"4.0.0\" />\n<PackageVersion Include=\"xunit\" Version=\"2.9.0\" />\n</ItemGroup></Project>\n".into(),
        ),
        (
            "src/App/App.csproj".into(),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup>\n<PackageReference Include=\"serilog\" />\n<PackageReference Include=\"xunit\" VersionOverride=\"2.8.0\" />\n<PackageReference Include=\"Unlisted\" />\n</ItemGroup></Project>\n".into(),
        ),
        (
            "legacy/Directory.Packages.props".into(),
            "<Project><ItemGroup><PackageVersion Include=\"Serilog\" Version=\"3.1.0\" /></ItemGroup></Project>\n".into(),
        ),
        (
            "legacy/Old/Old.csproj".into(),
            "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"Serilog\" /></ItemGroup></Project>\n".into(),
        ),
    ]);
    let deps = Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    assert_eq!(
        inherited(&deps),
        [
            (
                "legacy/Old/Old.csproj",
                "Serilog",
                "3.1.0",
                "legacy/Directory.Packages.props",
                "/PackageVersion/Serilog"
            ),
            (
                "src/App/App.csproj",
                "serilog",
                "4.0.0",
                "Directory.Packages.props",
                "/PackageVersion/Serilog"
            ),
        ]
    );
    let overridden = declared(&deps, "src/App/App.csproj", "xunit");
    assert_eq!(overridden.current, "2.8.0");
    assert!(matches!(
        overridden.form,
        patchula_manager::EditForm::Scalar(_)
    ));
    assert!(!deps.iter().any(|d| d.name == "Unlisted"), "{deps:#?}");
}

/// A `catalog:` specifier inherits the entry of the catalog it names, from
/// its workspace root's pnpm, Yarn or Bun catalogs; a specifier no catalog
/// lists declares nothing.
#[test]
fn catalog_specifiers_inherit_their_catalog_entry() {
    let mut config = config();
    config.managers = vec![Manager::Npm];
    let files = read_files([
        (
            "pnpm-workspace.yaml".into(),
            "packages: [packages/*]\ncatalog:\n  zod: 3.23.8\n  alias: npm:real@1.0.0\ncatalogs:\n  legacy:\n    hono: 4.6.0\n".into(),
        ),
        (
            "packages/a/package.json".into(),
            r#"{"dependencies":{"zod":"catalog:","hono":"catalog:legacy","alias":"catalog:default","gone":"catalog:"},"devDependencies":{"own":"^2.0.0"}}"#.into(),
        ),
        (
            "bun/package.json".into(),
            r#"{"workspaces":{"packages":["apps/*"],"catalog":{"react":"^19.0.0"}},"catalogs":{"next":{"react":"^20.0.0"}}}"#.into(),
        ),
        (
            "bun/apps/web/package.json".into(),
            r#"{"dependencies":{"react":"catalog:"},"devDependencies":{"react":"catalog:next"}}"#.into(),
        ),
    ]);
    let deps = Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    assert_eq!(
        inherited(&deps),
        [
            (
                "bun/apps/web/package.json",
                "react",
                "^19.0.0",
                "bun/package.json",
                "/workspaces/catalog/react"
            ),
            (
                "bun/apps/web/package.json",
                "react",
                "^20.0.0",
                "bun/package.json",
                "/catalogs/next/react"
            ),
            (
                "packages/a/package.json",
                "alias",
                "1.0.0",
                "pnpm-workspace.yaml",
                "/0/catalog/alias"
            ),
            (
                "packages/a/package.json",
                "hono",
                "4.6.0",
                "pnpm-workspace.yaml",
                "/0/catalogs/legacy/hono"
            ),
            (
                "packages/a/package.json",
                "zod",
                "3.23.8",
                "pnpm-workspace.yaml",
                "/0/catalog/zod"
            ),
        ]
    );
    assert_eq!(
        declared(&deps, "packages/a/package.json", "alias").package,
        "real"
    );
    assert!(!deps.iter().any(|d| d.name == "gone"), "{deps:#?}");
    // Each reference names an entry extraction found where it points.
    for dep in &deps {
        if let patchula_manager::EditForm::Inherited { file, pointer } = &dep.form {
            assert!(
                deps.iter()
                    .any(|root| root.file == *file && root.location.pointer == *pointer),
                "{dep:?}"
            );
        }
    }
}

/// The `catalog:` references `files` link, as `inherited` lists them.
fn linked_catalogs<const N: usize>(
    files: [(String, String); N],
) -> Vec<(String, String, String, String, String)> {
    let mut config = config();
    config.managers = vec![Manager::Npm];
    let deps = Scanner::new(&config)
        .unwrap()
        .extract(&read_files(files))
        .unwrap()
        .dependencies;
    inherited(&deps)
        .into_iter()
        .map(|(a, b, c, d, e)| (a.into(), b.into(), c.into(), d.into(), e.into()))
        .collect()
}
fn link(
    member: &str,
    name: &str,
    current: &str,
    file: &str,
    pointer: &str,
) -> (String, String, String, String, String) {
    (
        member.into(),
        name.into(),
        current.into(),
        file.into(),
        pointer.into(),
    )
}

/// pnpm reads catalogs only from the root `pnpm-workspace.yaml`: one inside
/// a member is ignored, unless the root's `packages` exclude that member,
/// which makes it a workspace of its own.
#[test]
fn pnpm_catalogs_come_only_from_the_workspace_root() {
    let linked = linked_catalogs([
        (
            "pnpm-workspace.yaml".into(),
            "packages: [packages/*, '!packages/solo']\ncatalog:\n  zod: 3.23.8\n".into(),
        ),
        (
            "packages/a/pnpm-workspace.yaml".into(),
            "catalog:\n  zod: 3.22.4\n  hono: 4.6.0\n".into(),
        ),
        (
            "packages/a/package.json".into(),
            r#"{"dependencies":{"zod":"catalog:","hono":"catalog:"}}"#.into(),
        ),
        (
            "packages/solo/pnpm-workspace.yaml".into(),
            "catalog:\n  zod: 3.21.0\n".into(),
        ),
        (
            "packages/solo/package.json".into(),
            r#"{"dependencies":{"zod":"catalog:"}}"#.into(),
        ),
    ]);
    assert_eq!(
        linked,
        [
            link(
                "packages/a/package.json",
                "zod",
                "3.23.8",
                "pnpm-workspace.yaml",
                "/0/catalog/zod"
            ),
            link(
                "packages/solo/package.json",
                "zod",
                "3.21.0",
                "packages/solo/pnpm-workspace.yaml",
                "/0/catalog/zod"
            ),
        ]
    );
}

/// Bun reads catalogs only from the root `package.json` whose `workspaces`
/// cover the member: a member's own `catalog` is ignored, and a package no
/// root covers has no catalog.
#[test]
fn bun_catalogs_come_only_from_the_workspace_root() {
    let linked = linked_catalogs([
        (
            "package.json".into(),
            r#"{"workspaces":["packages/*"],"catalog":{"zod":"3.23.8"}}"#.into(),
        ),
        (
            "packages/b/package.json".into(),
            r#"{"catalog":{"zod":"3.22.4","hono":"4.6.0"},"dependencies":{"zod":"catalog:","hono":"catalog:"}}"#.into(),
        ),
        (
            "tools/t/package.json".into(),
            r#"{"dependencies":{"zod":"catalog:"}}"#.into(),
        ),
    ]);
    assert_eq!(
        linked,
        [link(
            "packages/b/package.json",
            "zod",
            "3.23.8",
            "package.json",
            "/catalog/zod"
        )]
    );
}

/// A workspace in pnpm and Bun holds only the folders its root's own globs
/// match, so a member listed by a nested workspace belongs to that nested
/// root, not to the outer one. Yarn's nested workspaces join the outer
/// project, whose `.yarnrc.yml` the member reads.
#[test]
fn nested_workspaces_belong_to_the_root_whose_own_globs_cover_them() {
    let member = r#"{"dependencies":{"zod":"catalog:"}}"#;
    let pnpm = linked_catalogs([
        (
            "pnpm-workspace.yaml".into(),
            "packages: [services/*]\ncatalog:\n  zod: 9.9.9\n".into(),
        ),
        (
            "services/api/pnpm-workspace.yaml".into(),
            "packages: [plugins/*]\ncatalog:\n  zod: 1.0.0\n".into(),
        ),
        ("services/api/plugins/x/package.json".into(), member.into()),
    ]);
    assert_eq!(
        pnpm,
        [link(
            "services/api/plugins/x/package.json",
            "zod",
            "1.0.0",
            "services/api/pnpm-workspace.yaml",
            "/0/catalog/zod"
        )]
    );
    let bun = linked_catalogs([
        (
            "package.json".into(),
            r#"{"workspaces":["services/*"],"catalog":{"zod":"9.9.9"}}"#.into(),
        ),
        (
            "services/api/package.json".into(),
            r#"{"workspaces":["plugins/*"],"catalog":{"zod":"1.0.0"}}"#.into(),
        ),
        ("services/api/plugins/x/package.json".into(), member.into()),
    ]);
    assert_eq!(
        bun,
        [link(
            "services/api/plugins/x/package.json",
            "zod",
            "1.0.0",
            "services/api/package.json",
            "/catalog/zod"
        )]
    );
    let yarn = linked_catalogs([
        (
            "package.json".into(),
            r#"{"workspaces":["services/*"]}"#.into(),
        ),
        (".yarnrc.yml".into(), "catalog:\n  zod: 9.9.9\n".into()),
        (
            "services/api/package.json".into(),
            r#"{"workspaces":["plugins/*"]}"#.into(),
        ),
        (
            "services/api/.yarnrc.yml".into(),
            "catalog:\n  zod: 1.0.0\n".into(),
        ),
        ("services/api/plugins/x/package.json".into(), member.into()),
    ]);
    assert_eq!(
        yarn,
        [link(
            "services/api/plugins/x/package.json",
            "zod",
            "9.9.9",
            ".yarnrc.yml",
            "/0/catalog/zod"
        )]
    );
}

/// A `.yarnrc.yml` the Count cannot parse could list the package nearer
/// than the one above it, so the specifier is left unlinked.
#[test]
fn an_unparsable_yarnrc_leaves_the_catalogs_it_could_decide_unlinked() {
    let linked = linked_catalogs([
        (".yarnrc.yml".into(), "catalog:\n  zod: 3.22.4\n".into()),
        (
            "web/package.json".into(),
            r#"{"workspaces":["apps/*"]}"#.into(),
        ),
        ("web/.yarnrc.yml".into(), "catalog: [zod\n".into()),
        (
            "web/apps/x/package.json".into(),
            r#"{"dependencies":{"zod":"catalog:"}}"#.into(),
        ),
    ]);
    assert_eq!(linked, []);
}

/// Yarn reads catalogs from the `.yarnrc.yml` at the project root and those
/// above it, the nearest listing a package winning, never from one inside
/// a member.
#[test]
fn yarn_catalogs_come_from_the_project_root_and_above() {
    let linked = linked_catalogs([
        (
            ".yarnrc.yml".into(),
            "catalog:\n  zod: 3.22.4\n  left-pad: 1.3.0\n".into(),
        ),
        (
            "web/package.json".into(),
            r#"{"workspaces":["apps/*"]}"#.into(),
        ),
        (
            "web/.yarnrc.yml".into(),
            "nodeLinker: node-modules\ncatalog:\n  zod: 3.23.8\n".into(),
        ),
        (
            "web/apps/x/.yarnrc.yml".into(),
            "catalog:\n  chalk: 5.0.0\n".into(),
        ),
        (
            "web/apps/x/package.json".into(),
            r#"{"dependencies":{"zod":"catalog:","left-pad":"catalog:","chalk":"catalog:"}}"#
                .into(),
        ),
    ]);
    assert_eq!(
        linked,
        [
            link(
                "web/apps/x/package.json",
                "left-pad",
                "1.3.0",
                ".yarnrc.yml",
                "/0/catalog/left-pad"
            ),
            link(
                "web/apps/x/package.json",
                "zod",
                "3.23.8",
                "web/.yarnrc.yml",
                "/0/catalog/zod"
            ),
        ]
    );
}

#[test]
fn terraform_addresses_on_other_hosts_are_looked_up_in_that_hosts_registry() {
    let main = r#"terraform {
  required_providers {
    aws = { source = "hashicorp/aws", version = "5.0.0" }
    cloud = { source = "App.Terraform.io/acme/cloud", version = "1.0.0" }
    tofu = { source = "registry.opentofu.org/acme/tofu", version = "2.0.0" }
  }
}
module "network" {
  source  = "app.terraform.io/acme/network/aws"
  version = "3.0.0"
}
module "vpc" {
  source  = "terraform-aws-modules/vpc/aws//modules/vpc-endpoints"
  version = "5.0.0"
}
module "forge" {
  source  = "github.com/acme/modules/aws"
  version = "1.0.0"
}
"#;
    let lock = r#"provider "registry.terraform.io/hashicorp/aws" {
  version = "5.0.1"
}
provider "app.terraform.io/acme/cloud" {
  version = "1.0.2"
}
"#;
    let files = read_files([
        ("main.tf".into(), main.into()),
        (".terraform.lock.hcl".into(), lock.into()),
    ]);
    let mut config = config();
    config.managers = vec![Manager::Terraform];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let dep = |name: &str| {
        extraction
            .dependencies
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("{name}"))
    };
    let host = Some(patchula_config::Registry::Named(
        "https://app.terraform.io".into(),
    ));
    for (name, registry, package, resolved) in [
        ("aws", None, "hashicorp/aws", Some("5.0.1")),
        ("cloud", host.clone(), "acme/cloud", Some("1.0.2")),
        ("tofu", None, "acme/tofu", None),
        ("network", host.clone(), "acme/network/aws", None),
        ("vpc", None, "terraform-aws-modules/vpc/aws", None),
    ] {
        let dep = dep(name);
        assert_eq!(dep.registry, registry, "{name}");
        assert_eq!(dep.package, package, "{name}");
        assert_eq!(dep.resolved.as_deref(), resolved, "{name}");
    }
    // A forge address is a Git repository, not a registry module.
    assert!(extraction.dependencies.iter().all(|d| d.name != "forge"));
}

/// A Cargo lockfile package names the workspace member dependencies that
/// pull it in. A crate the workspace excludes, or a path dependency outside
/// it, is one of the packages in between, not a member.
#[test]
fn a_cargo_lock_package_is_pulled_in_through_the_workspace_members() {
    let crates = "registry+https://github.com/rust-lang/crates.io-index";
    let lock = format!(
        "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"skip\"]\n\n[[package]]\nname = \"skip\"\nversion = \"0.1.0\"\ndependencies = [\"vendored\"]\n\n[[package]]\nname = \"vendored\"\nversion = \"0.1.0\"\ndependencies = [\"itoa\"]\n\n[[package]]\nname = \"itoa\"\nversion = \"1.0.0\"\nsource = \"{crates}\"\n"
    );
    let files: Files = [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/skip\"]\n",
        ),
        (
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nskip = { path = \"../skip\" }\n",
        ),
        (
            "crates/skip/Cargo.toml",
            "[package]\nname = \"skip\"\nversion = \"0.1.0\"\n\n[dependencies]\nvendored = { path = \"../../../vendored\" }\n",
        ),
        ("Cargo.lock", lock.as_str()),
    ]
    .iter()
    .map(|(path, text)| ((*path).to_owned(), fixture(text)))
    .collect();
    let mut config = config();
    config.managers = vec![Manager::Cargo];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let itoa = extraction
        .locked
        .iter()
        .find(|l| l.package == "itoa")
        .expect("itoa locked");
    assert_eq!(itoa.via, ["skip"]);
}

/// Without a file set the Count reads every configuration mise reads tools
/// from, folder, `conf.d` and environment ones included, but no local one,
/// which each checkout keeps for itself, nor `.miserc.toml`, which holds
/// settings. A task file a configuration includes from outside the default
/// task directories is read too, and the engine fetches it in a later round
/// (`Scanner::more`); a `mise` file set lists its task files itself.
#[test]
fn mise_reads_every_configuration_mise_reads() {
    let mut config = config();
    config.managers = vec![Manager::Mise];
    let tools = |name: &str| format!("[tools]\n\"github:acme/{name}\" = \"1.0.0\"\n");
    let files = read_files([
        (
            "mise.toml".into(),
            format!(
                "{}[task_config]\nincludes = [\"ops/tasks.toml\", \"scripts\"]\n",
                tools("root")
            ),
        ),
        (".config/mise/config.toml".into(), tools("config-dir")),
        ("mise/config.toml".into(), tools("mise-dir")),
        (".mise/config.toml".into(), tools("dot-mise-dir")),
        ("mise/conf.d/fragment.toml".into(), tools("fragment")),
        (
            ".config/mise/conf.d/folder/mise.toml".into(),
            tools("folder-fragment"),
        ),
        ("mise.ci.toml".into(), tools("ci")),
        (".config/mise.ci.toml".into(), tools("config-ci")),
        ("mise.local.toml".into(), tools("local")),
        ("mise.ci.local.toml".into(), tools("ci-local")),
        (".miserc.toml".into(), tools("miserc")),
        (
            "ops/tasks.toml".into(),
            "[deploy]\ntools = { gh = \"2.1.0\" }\n".into(),
        ),
        (
            "scripts/release".into(),
            "#MISE tools={uv=\"0.13.1\"}\n".into(),
        ),
    ]);
    let scanner = Scanner::new(&config).unwrap();
    let extraction = scanner.extract(&files).unwrap();
    let mut found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            (
                d.file.as_str(),
                d.name.as_str(),
                d.lockfiles.first().map(String::as_str),
            )
        })
        .collect();
    found.sort_unstable();
    assert_eq!(
        found,
        [
            (".config/mise.ci.toml", "github:acme/config-ci", None),
            (
                ".config/mise/conf.d/folder/mise.toml",
                "github:acme/folder-fragment",
                None
            ),
            (".config/mise/config.toml", "github:acme/config-dir", None),
            (".mise/config.toml", "github:acme/dot-mise-dir", None),
            ("mise.ci.toml", "github:acme/ci", None),
            ("mise.toml", "github:acme/root", None),
            ("mise/conf.d/fragment.toml", "github:acme/fragment", None),
            ("mise/config.toml", "github:acme/mise-dir", None),
            ("ops/tasks.toml", "gh", Some("mise.lock")),
            ("scripts/release", "uv", Some("mise.lock")),
        ]
    );
    // The configurations alone name the task files they include among the
    // tree's paths, and nothing else.
    let read: patchula_manager::Files = files
        .iter()
        .filter(|(path, _)| !matches!(path.as_str(), "ops/tasks.toml" | "scripts/release"))
        .map(|(path, text)| (path.clone(), text.clone()))
        .collect();
    let tree = [
        "ops/tasks.toml",
        "ops/other.toml",
        "scripts/release",
        "scripts/.hidden",
        "elsewhere/run",
    ];
    assert_eq!(
        scanner.more(&read, tree),
        ["ops/tasks.toml", "scripts/release"]
    );
    // A `mise` file set adds to them and leaves the included task files in.
    config.files = vec![patchula_config::FileSet {
        manager: Manager::Mise,
        paths: patchula_config::Patterns::compile(&["**/mise.toml".to_owned()]).unwrap(),
    }];
    assert_eq!(
        Scanner::new(&config).unwrap().more(&read, tree),
        ["ops/tasks.toml", "scripts/release"]
    );
}

/// The mise tools of `files`, read by the default selection: each one's
/// file, name, the configuration that includes its file, and why its
/// lookup fails, if it does.
fn mise_included(files: &[(&str, &str)]) -> Vec<(String, String, Option<String>, Option<String>)> {
    let files: Files = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), fixture(text)))
        .collect();
    let mut config = config();
    config.managers = vec![Manager::Mise];
    Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies
        .into_iter()
        .map(|d| {
            (
                d.file,
                d.name,
                d.lockfiles.first().cloned(),
                d.registry.map(|r| r.recorded().to_owned()),
            )
        })
        .collect()
}

/// A file a configuration names in `include` is fetched, its tools are
/// extracted where they are written, as tools of that configuration, and an
/// update edits the included file.
#[test]
fn mise_follows_the_local_files_a_configuration_includes() {
    let mut config = config();
    config.managers = vec![Manager::Mise];
    let scanner = Scanner::new(&config).unwrap();
    let root = "include = [\"./config/tools.toml\", \"shared.toml\"]\n[tools]\n\"github:acme/root\" = \"1.0.0\"\n";
    let included = "[tools]\n\"github:acme/included\" = \"1.0.0\" # pinned\n";
    let tree = [
        "mise.toml",
        "config/tools.toml",
        "shared.toml",
        "config/other.toml",
        "app/mise.toml",
        "app/tools.toml",
    ];
    let read = read_files([
        ("mise.toml".into(), root.into()),
        // An include is relative to the folder that holds the file.
        ("app/mise.toml".into(), "include = \"tools.toml\"\n".into()),
    ]);
    assert_eq!(
        scanner.more(&read, tree),
        ["config/tools.toml", "shared.toml", "app/tools.toml"]
    );
    let files = read_files([
        ("mise.toml".into(), root.into()),
        ("config/tools.toml".into(), included.into()),
        (
            "shared.toml".into(),
            "[tools]\n\"github:acme/shared\" = \"1.0.0\"\n".into(),
        ),
        // A file no configuration includes is not read.
        (
            "config/other.toml".into(),
            "[tools]\n\"github:acme/other\" = \"1.0.0\"\n".into(),
        ),
    ]);
    let extraction = scanner.extract(&files).unwrap();
    let mut found: Vec<_> = extraction
        .dependencies
        .iter()
        .map(|d| {
            (
                d.file.as_str(),
                d.name.as_str(),
                d.lockfiles.first().map(String::as_str),
                d.registry.is_some(),
            )
        })
        .collect();
    found.sort_unstable();
    assert_eq!(
        found,
        [
            (
                "config/tools.toml",
                "github:acme/included",
                Some("mise.lock"),
                false
            ),
            ("mise.toml", "github:acme/root", None, false),
            ("shared.toml", "github:acme/shared", None, false),
        ]
    );
    let dep = extraction
        .dependencies
        .iter()
        .find(|d| d.name == "github:acme/included")
        .unwrap();
    let edits = patchula_manager::edits(dep, included, "2.0.0", None).unwrap();
    assert_eq!(
        patchula_manager::apply(included, edits).unwrap(),
        included.replace("1.0.0", "2.0.0")
    );
}

/// `.miserc.toml` renames configurations and chooses the environment; an
/// `include` key in it is not one the Count follows.
#[test]
fn a_miserc_include_is_not_followed() {
    let mut config = config();
    config.managers = vec![Manager::Mise];
    let scanner = Scanner::new(&config).unwrap();
    let read = read_files([(
        ".miserc.toml".into(),
        "include = [\"config/tools.toml\"]\n".into(),
    )]);
    assert!(scanner.more(&read, ["config/tools.toml"]).is_empty());
}

/// An included file is part of the configuration that includes it: its
/// `[env]` and tables fail the tools they would fail written there, in the
/// including configuration, the included file and the configurations below,
/// and a key mise refuses in an included file fails them all.
#[test]
fn a_mise_included_files_settings_count_as_the_including_configurations() {
    let failed = |included: &str| -> Vec<(String, bool)> {
        let mut found: Vec<_> = mise_included(&[
            (
                "app/mise.toml",
                "include = [\"../shared/tools.toml\"]\n[tools]\n\"npm:prettier\" = \"3.3.0\"\n\"github:acme/own\" = \"1.0.0\"\n",
            ),
            ("shared/tools.toml", included),
            (
                "app/sub/mise.toml",
                "[tools]\n\"npm:eslint\" = \"9.0.0\"\n",
            ),
            (
                "other/mise.toml",
                "[tools]\n\"npm:tsx\" = \"4.0.0\"\n",
            ),
        ])
        .into_iter()
        .map(|(_, name, _, registry)| {
            if let Some(reason) = &registry {
                assert!(reason.contains("shared/tools.toml"), "{name}: {reason}");
            }
            (name, registry.is_some())
        })
        .collect();
        found.sort_unstable();
        found
    };
    let expect = |npm: bool, others: bool| {
        vec![
            ("github:acme/included".to_owned(), others),
            ("github:acme/own".to_owned(), others),
            ("npm:eslint".to_owned(), npm),
            ("npm:prettier".to_owned(), npm),
            // A configuration beside the including one is not governed.
            ("npm:tsx".to_owned(), false),
        ]
    };
    let tools = "[tools]\n\"github:acme/included\" = \"1.0.0\"\n";
    assert_eq!(failed(tools), expect(false, false));
    // A registry variable moves the npm tools alone.
    assert_eq!(
        failed(&format!(
            "{tools}[env]\nNPM_CONFIG_REGISTRY = \"https://npm.acme.dev\"\n"
        )),
        expect(true, false)
    );
    // A variable no backend reads moves nothing.
    assert_eq!(
        failed(&format!("{tools}[env]\nEDITOR = \"vi\"\n")),
        expect(false, false)
    );
    // A table that can move any tool fails every tool.
    assert_eq!(
        failed(&format!(
            "{tools}[tool_alias]\nnode = \"github:acme/node\"\n"
        )),
        expect(true, true)
    );
    // mise refuses `[settings]`, tasks and a further `include` in an
    // included file, and the including configuration with it.
    for refused in [
        format!("{tools}[settings.npm]\nregistry = \"https://npm.acme.dev\"\n"),
        format!("{tools}[settings]\nexperimental = true\n"),
        format!("{tools}[tasks.build]\nrun = \"true\"\n"),
        format!("include = [\"more.toml\"]\n{tools}"),
    ] {
        assert_eq!(failed(&refused), expect(true, true), "{refused}");
    }
}

/// The settings of the including configuration govern an included file's
/// tools, and those of a configuration beside the included file do not.
#[test]
fn a_mise_included_tool_is_governed_as_a_tool_of_the_including_configuration() {
    let found = |app: &str, shared: &str| -> Option<String> {
        mise_included(&[
            (
                "app/mise.toml",
                &format!("include = [\"../shared/tools.toml\"]\n{app}"),
            ),
            (
                "shared/tools.toml",
                "[tools]\n\"npm:prettier\" = \"3.3.0\"\n",
            ),
            ("shared/mise.toml", shared),
        ])
        .into_iter()
        .find(|(_, name, _, _)| name == "npm:prettier")
        .unwrap()
        .3
    };
    let moved = "[settings.npm]\nregistry = \"https://npm.acme.dev\"\n";
    assert_eq!(found("", ""), None);
    assert_eq!(found("", moved), None);
    assert!(found(moved, "").is_some_and(|why| why.contains("app/mise.toml")));
}

/// An include the Count does not follow fails every tool the including
/// configuration governs, naming the include: a remote source, a URL, an
/// absolute or home path, one that leaves the repository, a template, and
/// a file he cannot read or parse.
#[test]
fn a_mise_include_the_count_does_not_follow_fails_every_tool() {
    for (include, named) in [
        (
            "git::https://user:secret@example.com/acme/tools.git//mise.toml?ref=main",
            "git::",
        ),
        ("oci::ghcr.io/acme/tools:1", "oci::ghcr.io/acme/tools:1"),
        (
            "zip::https://example.com/tools.zip",
            "zip::https://example.com/tools.zip",
        ),
        (
            "https://example.com/tools.toml",
            "https://example.com/tools.toml",
        ),
        ("/etc/mise/tools.toml", "/etc/mise/tools.toml"),
        ("~/tools.toml", "~/tools.toml"),
        ("../../tools.toml", "../../tools.toml"),
        ("config/../../../tools.toml", "config/../../../tools.toml"),
        ("{{ env.TOOLS }}/tools.toml", "{{ env.TOOLS }}/tools.toml"),
        ("missing.toml", "app/missing.toml"),
        ("broken.toml", "app/broken.toml"),
        ("unread.toml", "app/unread.toml"),
        ("config", "app/config"),
    ] {
        let found = mise_included(&[
            (
                "app/mise.toml",
                &format!(
                    "include = [\"tools.toml\", \"{include}\"]\n[tools]\n\"github:acme/own\" = \"1.0.0\"\n"
                ),
            ),
            (
                "app/tools.toml",
                "[tools]\n\"github:acme/included\" = \"1.0.0\"\n",
            ),
            ("app/broken.toml", "[tools\n"),
            ("app/unread.toml", UNREAD),
            ("app/config/tools.toml", "[tools]\n"),
            (
                "app/sub/mise.toml",
                "[tools]\n\"github:acme/below\" = \"1.0.0\"\n",
            ),
            (
                "other/mise.toml",
                "[tools]\n\"github:acme/beside\" = \"1.0.0\"\n",
            ),
        ]);
        let mut names = Vec::new();
        for (_, name, _, registry) in found {
            if name == "github:acme/beside" {
                assert_eq!(registry, None, "{include}");
                continue;
            }
            let reason = registry.unwrap_or_else(|| panic!("{include}: {name} is looked up"));
            assert!(reason.contains(named), "{include}: {reason}");
            assert!(!reason.contains("secret"), "{reason}");
            names.push(name);
        }
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "github:acme/below",
                "github:acme/included",
                "github:acme/own"
            ],
            "{include}"
        );
    }
    // Anything but a path or a list of paths is no include mise takes.
    let found = mise_included(&[(
        "mise.toml",
        "include = [1]\n[tools]\n\"github:acme/own\" = \"1.0.0\"\n",
    )]);
    assert!(found[0].3.is_some(), "{found:?}");
}

/// mise locks an included file's tools in the lockfile of each
/// configuration that includes it, and the Count records every one for its
/// lockfile jobs.
#[test]
fn a_mise_file_included_into_two_lockfiles_locks_in_each() {
    let found = |first: &str, second: &str| {
        let include = |config: &str| {
            let up = "../".repeat(config.matches('/').count());
            format!("include = [\"{up}shared.toml\"]\n")
        };
        let files = read_files([
            (first.into(), include(first)),
            (second.into(), include(second)),
            (
                "shared.toml".into(),
                "[tools]\n\"github:acme/shared\" = \"1.0.0\"\n".into(),
            ),
        ]);
        let mut config = config();
        config.managers = vec![Manager::Mise];
        let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
        let dep = extraction
            .dependencies
            .iter()
            .find(|dep| dep.name == "github:acme/shared")
            .unwrap();
        (
            dep.lockfiles.clone(),
            dep.registry
                .as_ref()
                .map(|registry| registry.recorded().to_owned()),
        )
    };
    // Both names lock in the shared file's own `mise.lock`, so the field
    // stays empty; neither inclusion fails the lookup.
    let (lockfiles, shared) = found("mise.toml", ".mise.toml");
    assert_eq!(lockfiles, Vec::<String>::new());
    assert_eq!(shared, None);
    let (lockfiles, split) = found("a/mise.toml", "b/mise.toml");
    assert_eq!(lockfiles, ["a/mise.lock", "b/mise.lock"]);
    assert_eq!(split, None);
    let (lockfiles, env) = found("mise.toml", "mise.ci.toml");
    assert_eq!(lockfiles, ["mise.ci.lock", "mise.lock"]);
    assert_eq!(env, None);
}

/// mise keeps the including configuration's own entry for a tool, then a
/// later include's: an included file's declaration of a tool either one
/// declares is dead, and is no dependency.
#[test]
fn mise_include_declarations_mise_shadows_are_no_dependencies() {
    let found = mise_included(&[
        (
            "mise.toml",
            "include = [\"a.toml\", \"b.toml\"]\n[tools]\nnode = \"22.0.0\"\n",
        ),
        (
            "a.toml",
            "[tools]\nnode = \"20.0.0\"\nshfmt = \"3.7.0\"\njq = \"1.7.1\"\n",
        ),
        ("b.toml", "[tools]\nshfmt = \"3.8.0\"\n"),
    ]);
    let mut declared: Vec<(&str, &str)> = found
        .iter()
        .map(|(file, name, _, _)| (file.as_str(), name.as_str()))
        .collect();
    declared.sort_unstable();
    assert_eq!(
        declared,
        [("a.toml", "jq"), ("b.toml", "shfmt"), ("mise.toml", "node")]
    );
}

/// A declaration in a file several configurations include is live while
/// one of them leaves it to the file.
#[test]
fn mise_include_declarations_one_includer_leaves_live_are_dependencies() {
    let found = mise_included(&[
        (
            "mise/conf.d/a.toml",
            "include = [\"../shared.toml\"]\n[tools]\nnode = \"20.0.0\"\n",
        ),
        ("mise/conf.d/b.toml", "include = [\"../shared.toml\"]\n"),
        (
            "mise/shared.toml",
            "_ = { note = \"shared tools\" }\n[tools]\nnode = \"22.0.0\"\njq = \"1.7.1\"\n",
        ),
    ]);
    let mut declared: Vec<(&str, &str, bool)> = found
        .iter()
        .map(|(file, name, _, registry)| (file.as_str(), name.as_str(), registry.is_none()))
        .collect();
    declared.sort_unstable();
    assert_eq!(
        declared,
        [
            ("mise/conf.d/a.toml", "node", true),
            ("mise/shared.toml", "jq", true),
            ("mise/shared.toml", "node", true),
        ]
    );
}

/// A mise tool's file, name, version, lockfiles and lookup failure.
type Locked = (String, String, String, Vec<String>, Option<String>);
/// `Locked` as a test writes it.
type LockedRow<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], Option<&'a str>);

/// Every mise tool of `files` under the default selection: its file, name,
/// version, every lockfile its lockfile jobs address (the file's own when
/// the dependency records none), and why its lookup fails, if it does.
fn mise_locked(files: &[(&str, &str)]) -> Vec<Locked> {
    let files: Files = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), fixture(text)))
        .collect();
    let mut config = config();
    config.managers = vec![Manager::Mise];
    let mut found: Vec<_> = Scanner::new(&config)
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies
        .into_iter()
        .map(|d| {
            let lockfiles = if d.lockfiles.is_empty() {
                vec![
                    patchula_mise::paths::lockfile_of(&d.file).unwrap_or_else(|| {
                        match d.file.rsplit_once('/') {
                            Some((dir, _)) => format!("{dir}/mise.lock"),
                            None => "mise.lock".to_owned(),
                        }
                    }),
                ]
            } else {
                d.lockfiles
            };
            (
                d.file,
                d.name,
                d.current,
                lockfiles,
                d.registry.map(|r| r.recorded().to_owned()),
            )
        })
        .collect();
    found.sort();
    found
}

fn owned(rows: &[LockedRow<'_>]) -> Vec<Locked> {
    rows.iter()
        .map(|(file, name, version, locks, registry)| {
            (
                (*file).to_owned(),
                (*name).to_owned(),
                (*version).to_owned(),
                locks.iter().map(|lock| (*lock).to_owned()).collect(),
                registry.map(str::to_owned),
            )
        })
        .collect()
}

#[test]
fn mise_templates_use_the_environment_of_each_task_owner() {
    let found = mise_locked(&[
        (
            "mise.toml",
            r#"
[task_templates."build/~base"]
tools = { node = "22" }
[task_templates.common]
tools = { jq = "1.7" }
[tasks.build]
extends = "build/~base"
"#,
        ),
        (
            "mise.ci.toml",
            r#"
[task_templates."build/~base"]
tools = { node = "24" }
[tasks.test]
extends = "build/~base"
[tasks.lint]
extends = "common"
"#,
        ),
        (
            "mise.beta.toml",
            r#"
[task_templates."build/~base"]
tools = { node = "26" }
[task_templates.common]
tools = { jq = "1.8" }
"#,
        ),
    ]);
    assert_eq!(
        found,
        owned(&[
            ("mise.ci.toml", "node", "24", &["mise.ci.lock"], None),
            ("mise.toml", "jq", "1.7", &["mise.ci.lock"], None),
            ("mise.toml", "node", "22", &["mise.lock"], None),
        ])
    );
}

#[test]
fn mise_aliases_share_options_with_task_and_template_tools() {
    let found = mise_locked(&[(
        "mise.toml",
        r#"
[tools]
nodejs = { version = "22", foo = "base" }
"core:go" = { version = "1.23", foo = "base" }
"dotnet-core[foo=base]" = "9"
[task_templates.base]
tools = { node = "24", dotnet = "10" }
[tasks.build]
extends = "base"
tools = { golang = "1.24", jq = "1.7" }
"#,
    )]);
    let refused: Vec<_> = found
        .iter()
        .filter(|row| row.4.is_some())
        .map(|row| row.1.as_str())
        .collect();
    assert_eq!(refused, ["dotnet", "golang", "node"]);
}

/// A TOML task file two configurations include is read by mise run beside
/// either one as that configuration's: its tasks' tools, and the template
/// tools those tasks inherit, lock in both lockfiles.
#[test]
fn a_mise_task_file_two_configurations_include_locks_in_each() {
    let include = "[task_config]\nincludes = [\"../tasks.toml\"]\n";
    let found = mise_locked(&[
        (
            "mise.toml",
            "[task_templates.base]\ntools = { jq = \"1.7.1\", shfmt = \"3.8.0\" }\n",
        ),
        ("a/mise.toml", include),
        ("b/mise.toml", include),
        (
            "tasks.toml",
            "[build]\nextends = \"base\"\nrun = \"x\"\ntools = { uv = \"0.13.1\", shfmt = \"3.9.0\" }\n",
        ),
    ]);
    let both: &[&str] = &["a/mise.lock", "b/mise.lock"];
    assert_eq!(
        found,
        owned(&[
            ("mise.toml", "jq", "1.7.1", both, None),
            ("tasks.toml", "shfmt", "3.9.0", both, None),
            ("tasks.toml", "uv", "0.13.1", both, None),
        ])
    );
}

/// A file two configurations include holds a tool for each that leaves its
/// declaration live: one that overrides it, under any spelling, neither
/// locks it nor moves where mise installs it from.
#[test]
fn a_mise_included_tool_locks_only_where_it_is_live() {
    let found = mise_locked(&[
        (
            "a/mise.toml",
            "include = [\"../shared.toml\"]\n[tools]\nnodejs = \"20.0.0\"\n[settings.node]\nmirror_url = \"https://example.com/node\"\n",
        ),
        ("b/mise.toml", "include = [\"../shared.toml\"]\n"),
        (
            "shared.toml",
            "[tools]\nnode = \"22.0.0\"\njq = \"1.7.1\"\n",
        ),
    ]);
    let moved = "[settings in a/mise.toml may move where mise installs it from]";
    assert_eq!(
        found,
        owned(&[
            (
                "a/mise.toml",
                "nodejs",
                "20.0.0",
                &["a/mise.lock"],
                Some(moved)
            ),
            (
                "shared.toml",
                "jq",
                "1.7.1",
                &["a/mise.lock", "b/mise.lock"],
                None
            ),
            ("shared.toml", "node", "22.0.0", &["b/mise.lock"], None),
        ])
    );
}

/// A template's tool is a tool of each task extending it: mise layers the
/// [tools] options of that task's configuration hierarchy under it, and a
/// task include the Count does not follow there fails it, as for the
/// task's own tools. The refusal names the include without its login.
#[test]
fn mise_template_tools_answer_to_the_tasks_extending_them() {
    let task = Some(
        "[mise layers the options of a task's tool over those of its [tools] entry in a way the \
         Count does not reproduce, so a task's tool is looked up only when neither has options in \
         a table]",
    );
    let template = "[task_templates.base]\ntools = { jq = \"1.7.1\", uv = \"0.13.1\" }\n";
    let found = mise_locked(&[
        ("mise.toml", template),
        (
            "app/mise.toml",
            "[tools]\nuv = { version = \"0.13.1\", foo = \"app\" }\n[tasks.lint]\nextends = \"base\"\nrun = \"x\"\n",
        ),
    ]);
    let names: Vec<_> = found
        .iter()
        .map(|(file, name, _, locks, registry)| {
            (
                file.as_str(),
                name.as_str(),
                locks.clone(),
                registry.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            (
                "app/mise.toml",
                "uv",
                vec!["app/mise.lock".to_owned()],
                None
            ),
            ("mise.toml", "jq", vec!["app/mise.lock".to_owned()], None),
            ("mise.toml", "uv", vec!["app/mise.lock".to_owned()], task),
        ]
    );
    // The template's own configuration layers its options the same way.
    let own = "[tools]\njq = { version = \"1.7.1\", foo = \"base\" }\n[task_templates.base]\ntools = { jq = \"1.7.1\" }\n[tasks.lint]\nextends = \"base\"\nrun = \"x\"\n";
    let found = mise_locked(&[("mise.toml", own)]);
    assert_eq!(
        found
            .iter()
            .map(|(_, _, _, _, registry)| registry.as_deref())
            .collect::<Vec<_>>(),
        [None, task]
    );
    const SECRET: &str = "hunter2-not-a-real-secret";
    let remote = format!(
        "[task_config]\nincludes = [\"git::https://user:{SECRET}@example.com/r.git//tasks.toml?ref=v1\"]\n[tasks.lint]\nextends = \"base\"\nrun = \"x\"\n"
    );
    let found = mise_locked(&[("mise.toml", template), ("app/mise.toml", &remote)]);
    for (_, name, _, _, registry) in &found {
        let why = registry
            .as_deref()
            .unwrap_or_else(|| panic!("{name}: {found:?}"));
        assert!(!why.contains(SECRET), "{why}");
        assert!(
            why.contains("git::https://example.com/r.git//tasks.toml (credentials removed)"),
            "{why}"
        );
    }
}

/// mise merges a file task's header entries before it reads them: a later
/// entry's tool replaces an earlier one's and the template's, the last
/// `extends` names the template, and a tool table split over entries
/// carries every option.
#[test]
fn mise_file_task_headers_merge_as_mise_merges_them() {
    let task = Some(
        "[mise layers the options of a task's tool over those of its [tools] entry in a way the \
         Count does not reproduce, so a task's tool is looked up only when neither has options in \
         a table]",
    );
    let found = mise_locked(&[
        (
            "mise.toml",
            "[task_templates.base]\ntools = { jq = \"1.7.1\", uv = \"0.13.1\" }\n[task_templates.other]\ntools = { yq = \"4.0.0\" }\n",
        ),
        (
            "mise-tasks/build",
            "#!/bin/sh\n#MISE extends = \"other\"\n#MISE extends = \"base\"\n#MISE tools.jq = \"1.8.0\"\n#MISE tools.shfmt = \"3.7.0\"\n#MISE tools.shfmt = \"3.8.0\"\n#MISE tools.node.version = \"22.0.0\"\n#MISE tools.node.os = [\"linux\"]\ntrue\n",
        ),
    ]);
    let names: Vec<_> = found
        .iter()
        .map(|(file, name, version, _, registry)| {
            (
                file.as_str(),
                name.as_str(),
                version.as_str(),
                registry.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            ("mise-tasks/build", "jq", "1.8.0", None),
            ("mise-tasks/build", "node", "22.0.0", task),
            ("mise-tasks/build", "shfmt", "3.8.0", None),
            ("mise.toml", "uv", "0.13.1", None),
        ]
    );
}

/// A committed mise.lock says which release a loose request installs; an
/// exact version, an unrecorded tool and locks that disagree keep what the
/// configuration alone says.
#[test]
fn a_loose_mise_request_resolves_to_the_locked_release() {
    let entry = |tool: &str, version: &str, request: &str| {
        format!("[[tools.{tool}]]\nversion = \"{version}\"\nspecifiers = [\"{request}\"]\n")
    };
    let lock = [
        entry("jq", "1.7.1", "latest"),
        entry("node", "20.11.0", "20"),
        entry("node", "22.5.0", "22"),
        entry("bun", "1.4.3", "1.4.3"),
        // Recorded for a request the configuration no longer makes.
        entry("deno", "2.0.1", "2.0"),
    ]
    .concat();
    let resolved = |files: &[(&str, &str)]| -> Vec<(String, Option<String>, bool)> {
        let files: std::collections::BTreeMap<String, String> = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect();
        let extraction = Scanner::new(&patchula_config::defaults().unwrap())
            .unwrap()
            .extract(&patchula_manager::all_read(&files))
            .unwrap();
        extraction
            .dependencies
            .into_iter()
            .map(|dep| {
                let movable = dep.proposing().lock.movable;
                (
                    format!("{}@{}", dep.name, dep.current),
                    dep.resolved,
                    movable,
                )
            })
            .collect()
    };
    let config = "[tools]\njq = \"latest\"\nnode = [\"20\", \"22\"]\nbun = \"1.4.3\"\ndeno = \"2\"\nuv = \"latest\"\n";
    let row = |tool: &str, version: Option<&str>, movable: bool| {
        (tool.to_owned(), version.map(str::to_owned), movable)
    };
    let mut found = resolved(&[("mise.toml", config), ("mise.lock", &lock)]);
    found.sort();
    assert_eq!(
        found,
        [
            row("bun@1.4.3", Some("1.4.3"), false),
            row("deno@2", None, true),
            row("jq@latest", Some("1.7.1"), true),
            row("node@20", Some("20.11.0"), true),
            row("node@22", Some("22.5.0"), true),
            row("uv@latest", None, true),
        ]
    );
    // A lock in a format without requests answers by version.
    let old = lock
        .lines()
        .filter(|line| !line.starts_with("specifiers"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        resolved(&[("mise.toml", config), ("mise.lock", &old)]).contains(&row(
            "node@22",
            Some("22.5.0"),
            true
        ))
    );
    // mise reads no lockfile for `.tool-versions`.
    assert_eq!(
        resolved(&[(".tool-versions", "node 20\n"), ("mise.lock", &lock)]),
        [row("node@20", Some("20"), false)]
    );
}

/// Extraction names the lockfile each project has or would have: the
/// workspace root's for a member, none for what its tool or the Count would
/// not lock.
#[test]
fn projects_name_the_lockfile_they_would_have() {
    let cargo = |head: &str| format!("{head}\n[package]\nname='p'\n[dependencies]\nserde='1'\n");
    let python =
        |extra: &str| format!("[project]\nname='p'\ndependencies=['httpx>=0.28']\n{extra}\n");
    let composer = "{\"require\":{\"monolog/monolog\":\"^3\"}}";
    let chart = "apiVersion: v2\nname: c\nversion: 0.1.0\ndependencies:\n  - name: redis\n    version: 20.0.0\n    repository: https://charts.example.test\n";
    let files = read_files([
        (
            "rust/Cargo.toml".into(),
            "[workspace]\nmembers=['crates/*']\nexclude=['fuzz']\n".into(),
        ),
        ("rust/crates/a/Cargo.toml".into(), cargo("").as_str().into()),
        ("rust/fuzz/Cargo.toml".into(), cargo("").as_str().into()),
        ("alone/Cargo.toml".into(), cargo("").as_str().into()),
        ("empty/Cargo.toml".into(), "[package]\nname='e'\n".into()),
        (
            "uv/pyproject.toml".into(),
            python("[tool.uv.workspace]\nmembers=['packages/*']").as_str().into(),
        ),
        ("uv/packages/a/pyproject.toml".into(), python("").as_str().into()),
        (
            "backend/pyproject.toml".into(),
            python("[build-system]\nrequires=['uv_build']\nbuild-backend='uv_build'")
                .as_str()
                .into(),
        ),
        ("pip/pyproject.toml".into(), python("").as_str().into()),
        (
            "unmanaged/pyproject.toml".into(),
            python("[tool.uv]\nmanaged=false").as_str().into(),
        ),
        ("php/composer.json".into(), composer.into()),
        ("php/packages/a/composer.json".into(), composer.into()),
        ("chart/Chart.yaml".into(), chart.into()),
        (
            "pkl/PklProject".into(),
            "amends \"pkl:Project\"\ndependencies {\n  [\"toml\"] { uri = \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0\" }\n}\n".into(),
        ),
    ]);
    let mut config = config();
    config.managers = vec![
        Manager::Cargo,
        Manager::Composer,
        Manager::Helm,
        Manager::Pkl,
        Manager::Pyproject,
    ];
    let extraction = Scanner::new(&config).unwrap().extract(&files).unwrap();
    let lockable: Vec<_> = extraction
        .lockable
        .iter()
        .map(|(_, path)| path.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(
        lockable,
        [
            "alone/Cargo.lock",
            "backend/uv.lock",
            "chart/Chart.lock",
            "php/composer.lock",
            "pkl/PklProject.deps.json",
            "rust/Cargo.lock",
            "rust/fuzz/Cargo.lock",
            "uv/uv.lock",
        ]
    );
}

/// A Node project's lockfile is at its workspace root, in the format of the
/// package manager the repository uses.
#[test]
fn node_projects_name_the_lockfile_of_their_package_manager() {
    let mut config = config();
    config.managers = vec![Manager::Npm, Manager::Bun];
    let named = |files: &[(&str, &str)]| {
        let files: std::collections::BTreeMap<String, String> = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect();
        let files = patchula_manager::all_read(&files);
        Scanner::new(&config)
            .unwrap()
            .extract(&files)
            .unwrap()
            .lockable
            .into_iter()
            .map(|(_, path)| path)
            .collect::<Vec<_>>()
    };
    let plain = r#"{"dependencies":{"a":"^1"}}"#;
    let with = |name: &str| format!(r#"{{"packageManager":"{name}","dependencies":{{"a":"^1"}}}}"#);
    for (files, expected) in [
        (vec![("package.json", plain)], vec!["package-lock.json"]),
        (vec![("package.json", r#"{"type":"module"}"#)], vec![]),
        (
            vec![("package.json", r#"{"peerDependencies":{"a":"^1"}}"#)],
            vec![],
        ),
        (
            vec![("package.json", with("pnpm@10.1.0").as_str())],
            vec!["pnpm-lock.yaml"],
        ),
        (vec![("package.json", with("pnpm@8.1.0").as_str())], vec![]),
        (
            vec![("package.json", with("yarn@1.22.22").as_str())],
            vec!["yarn.lock"],
        ),
        (
            vec![("package.json", with("bun@1.3.0").as_str())],
            vec!["bun.lock"],
        ),
        (
            vec![
                ("package.json", plain),
                (".yarnrc.yml", "nodeLinker: node-modules\n"),
            ],
            vec!["yarn.lock"],
        ),
        (
            vec![
                ("package.json", r#"{"workspaces":["packages/*"]}"#),
                ("packages/a/package.json", plain),
                ("site/package.json", plain),
            ],
            vec!["package-lock.json", "site/package-lock.json"],
        ),
        (
            vec![
                ("package.json", r#"{"private":true}"#),
                ("pnpm-workspace.yaml", "packages:\n  - packages/*\n"),
                ("packages/a/package.json", plain),
                ("site/package.json", with("pnpm@10.1.0").as_str()),
            ],
            vec!["pnpm-lock.yaml"],
        ),
        (
            vec![("package.json", plain), (".npmrc", "package-lock=false\n")],
            vec![],
        ),
        (
            vec![
                ("package.json", with("bun@1.3.0").as_str()),
                ("bunfig.toml", "[install.lockfile]\nsave = false\n"),
            ],
            vec![],
        ),
    ] {
        assert_eq!(named(&files), expected, "{files:?}");
    }
}
