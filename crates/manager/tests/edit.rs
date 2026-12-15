use patchula_config::Config;
use patchula_manager::{Edit, Scanner, apply, edits};
use patchula_words::Manager;

/// Files from paths and texts the Count read.
#[allow(dead_code)]
fn read_files<const N: usize>(entries: [(String, String); N]) -> patchula_manager::Files {
    entries
        .into_iter()
        .map(|(path, text)| (path, text.into()))
        .collect()
}
/// The text of a file the test gave as read.
#[allow(dead_code)]
fn read<'a>(files: &'a patchula_manager::Files, path: &str) -> &'a str {
    files[path].read().expect("read in the test")
}
fn config(manager: Manager) -> Config {
    static CONFIG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
    let mut config = CONFIG
        .get_or_init(|| {
            patchula_config::load_files(
                "/repo/patchula.pkl",
                std::collections::BTreeMap::from([(
                    "/repo/patchula.pkl".into(),
                    "amends \"PatchulaConfig.pkl\"".into(),
                )]),
            )
            .unwrap()
        })
        .clone();
    config.managers = vec![manager];
    config
}
fn replace(manager: Manager, path: &str, text: &str, value: &str, digest: Option<&str>) -> String {
    let dependencies = Scanner::new(&config(manager))
        .unwrap()
        .extract(&read_files([(path.into(), text.into())]))
        .unwrap()
        .dependencies;
    assert!(!dependencies.is_empty());
    // An inherited reference moves only through its root entry's edit.
    let changes = dependencies
        .iter()
        .filter(|dep| !matches!(dep.form, patchula_manager::EditForm::Inherited { .. }))
        .flat_map(|dep| edits(dep, text, value, digest).unwrap())
        .collect();
    apply(text, changes).unwrap()
}

#[test]
fn json_order_indentation_aliases_workspaces_and_escaped_names_survive() {
    let old = "{\r\n\t\"name\": \"test\",\r\n\t\"dependencies\": {\"alias\": \"npm:@scope/real@^1.0\", \"a\\u0062\": \"~1.0\"},\r\n\t\"workspaces\": [\"packages/*\"]\r\n}\r\n";
    let new = replace(Manager::Npm, "package.json", old, "2.0.0", None);
    assert_eq!(new, old.replace("^1.0", "2.0.0").replace("~1.0", "2.0.0"));
}
#[test]
fn cargo_preserves_inline_dotted_target_workspace_and_table_forms() {
    let old = "# keep\n[workspace.dependencies]\na = '1.0' # a\nb = { version = \"1.0\", features = [\"x\"] }\n[dependencies]\na.workspace = true\n[target.'cfg(unix)'.dependencies.c]\nversion = '1.0'\npackage = 'real'\n";
    assert_eq!(
        replace(Manager::Cargo, "Cargo.toml", old, "=2.0.0", None),
        old.replace("'1.0'", "'=2.0.0'")
            .replace("\"1.0\"", "\"=2.0.0\"")
    );
}
/// A reference that inherits its version holds none to edit: whatever
/// would move it moves its root entry instead.
#[test]
fn an_inherited_reference_is_never_edited_in_place() {
    let text = "[workspace.dependencies]\na = '1.0'\n[dependencies]\na.workspace = true\n";
    let dependencies = Scanner::new(&config(Manager::Cargo))
        .unwrap()
        .extract(&read_files([("Cargo.toml".into(), text.into())]))
        .unwrap()
        .dependencies;
    let member = dependencies
        .iter()
        .find(|dep| dep.location.pointer == "/dependencies/a")
        .expect("the member reference");
    assert!(edits(member, text, "2.0", None).is_err());
}
#[test]
fn mise_preserves_arrays_inline_tables_subtables_and_tool_version_spacing() {
    let old = "# tools\n[tools]\nnode = ['20.0.0', \"tag:22.0.0\"] # keep\nbun = { version = '1.0.0', postinstall = 'echo hello' }\n[tools.jq]\nversion = \"1.6\"\n";
    assert_eq!(
        replace(Manager::Mise, "mise.toml", old, "2.0.0", None),
        old.replace("20.0.0", "2.0.0")
            .replace("22.0.0", "2.0.0")
            .replace("1.0.0", "2.0.0")
            .replace("1.6", "2.0.0")
    );
    let old = "node   20.0.0 22.0.0 # two\nbun\t1.0.0\n";
    assert_eq!(
        replace(Manager::Mise, ".tool-versions", old, "2.0.0", None),
        old.replace("20.0.0", "2.0.0")
            .replace("22.0.0", "2.0.0")
            .replace("1.0.0", "2.0.0")
    );
}
/// A tool whose options travel to mise in brackets is written back by its
/// version alone: its name, brackets and inline-table options stay byte for
/// byte as written.
#[test]
fn mise_keeps_tool_names_brackets_and_options_as_written() {
    let old = "[tools]\nrust = { version = \"1.100.0\", profile = \"minimal\", components = \"clippy,rustfmt\", mr_boxington = true }\n\"github:github/gh-actions-lock[bin=gh-actions-lock]\" = \"0.4.1\"\n\"forgejo:wvhulle/nu-lint\" = { version = \"1.7.1\", api_url = \"https://codeberg.org/api/v1\", os = [\n  \"linux\",\n] }\n";
    assert_eq!(
        replace(Manager::Mise, "mise.toml", old, "9.9.9", None),
        old.replace("1.100.0", "9.9.9")
            .replace("0.4.1", "9.9.9")
            .replace("1.7.1", "9.9.9")
    );
}
#[test]
fn action_pins_keep_subpaths_comments_quotes_and_crlf() {
    let sha = "a".repeat(40);
    let digest = "b".repeat(40);
    let old = format!(
        "jobs:\r\n  a:\r\n    steps:\r\n      - uses: 'org/action/path@{sha}' #  v1.0.0 note\r\n      - uses: org/plain@v1\r\n"
    );
    let new = replace(
        Manager::GithubActions,
        ".github/workflows/ci.yml",
        &old,
        "v2",
        Some(&digest),
    );
    assert_eq!(
        new,
        format!(
            "jobs:\r\n  a:\r\n    steps:\r\n      - uses: 'org/action/path@{digest}' #  v2 note\r\n      - uses: org/plain@{digest} # v2\r\n"
        )
    );
    let old = "jobs:\n  a:\n    steps:\n      - uses: org/plain@v1 # keep note\n";
    assert!(
        replace(
            Manager::GithubActions,
            ".github/workflows/ci.yml",
            old,
            "v2",
            Some(&digest)
        )
        .ends_with(&format!("@{digest} # v2 keep note\n"))
    );
    let old = "jobs:\n  a:\n    steps:\n      - uses: org/plain@v1 #  v1.2.3 keep note\n";
    assert!(
        replace(
            Manager::GithubActions,
            ".github/workflows/ci.yml",
            old,
            "v2",
            Some(&digest)
        )
        .ends_with(&format!("@{digest} #  v2 keep note\n"))
    );
}
/// A SHA pin without a version comment gains one naming the tag it moves
/// to; a note already there stays after it.
#[test]
fn an_unnamed_action_pin_gains_a_version_comment() {
    let sha = "a".repeat(40);
    let digest = "b".repeat(40);
    let old = format!("jobs:\n  a:\n    steps:\n      - uses: org/plain@{sha}\n");
    assert_eq!(
        replace(
            Manager::GithubActions,
            ".github/workflows/ci.yml",
            &old,
            "v4.2.0",
            Some(&digest)
        ),
        format!("jobs:\n  a:\n    steps:\n      - uses: org/plain@{digest} # v4.2.0\n")
    );
    let old =
        format!("jobs:\n  a:\n    steps:\n      - uses: org/plain@{sha} # pinned for audit\n");
    assert_eq!(
        replace(
            Manager::GithubActions,
            ".github/workflows/ci.yml",
            &old,
            "v4.2.0",
            Some(&digest)
        ),
        format!(
            "jobs:\n  a:\n    steps:\n      - uses: org/plain@{digest} # v4.2.0 pinned for audit\n"
        )
    );
}
#[test]
fn images_preserve_platform_stages_variants_ports_quotes_and_comments() {
    let old = "# stages\nFROM --platform=linux/amd64 registry.example:5000/base:1.0-alpine AS build\nFROM nginx:1.0-alpine\nCOPY --from=build /app /app\n";
    assert_eq!(
        replace(Manager::Dockerfile, "Dockerfile", old, "2.0-alpine", None),
        old.replace("1.0-alpine", "2.0-alpine")
    );
    let old = "# π\nservices:\n  a: {image: 'registry.example:5000/a:1.0-alpine'} # one\n  b:\n    image: a:1.0-alpine # two\n";
    assert_eq!(
        replace(Manager::Compose, "compose.yml", old, "2.0-alpine", None),
        old.replace("1.0-alpine", "2.0-alpine")
    );
    let old = "jobs:\n  a:\n    container: 'node:1.0-alpine' # keep\n";
    assert_eq!(
        replace(
            Manager::GithubActions,
            ".github/workflows/ci.yml",
            old,
            "2.0-alpine",
            None
        ),
        old.replace("1.0-alpine", "2.0-alpine")
    );
}
#[test]
fn go_preserves_require_blocks_indirect_comments_and_directives() {
    let old = "module example.org/app\n\ngo 1.22.0\ntoolchain go1.22.1\n\nrequire (\n\texample.org/a v1.0.0 // indirect\n)\nrequire example.org/b v1.0.0\n";
    assert_eq!(
        replace(Manager::Go, "go.mod", old, "1.23.0", None),
        old.replace("1.22.0", "1.23.0")
            .replace("1.22.1", "1.23.0")
            .replace("v1.0.0", "1.23.0")
    );
}
#[test]
fn overlapping_invalid_and_expanded_locations_refuse_edits() {
    let changes = vec![
        Edit {
            start: 0,
            end: 2,
            replacement: "x".into(),
        },
        Edit {
            start: 1,
            end: 3,
            replacement: "y".into(),
        },
    ];
    assert!(apply("abcd", changes).is_err());
    assert!(
        apply(
            "π",
            vec![Edit {
                start: 1,
                end: 2,
                replacement: "x".into()
            }]
        )
        .is_err()
    );
    let text = "ARG BASE=node:1.0-alpine\nFROM ${BASE}\n";
    let deps = Scanner::new(&config(Manager::Dockerfile))
        .unwrap()
        .extract(&read_files([("Dockerfile".into(), text.into())]))
        .unwrap()
        .dependencies;
    assert!(edits(&deps[0], text, "2.0-alpine", None).is_err());
}
#[test]
fn pnpm_and_yarn_catalogs_keep_yaml_quoting_and_named_catalogs() {
    let old = "packages:\n  - packages/*\ncatalog:\n  zod: 3.23.8 # keep\n  '@scope/x': \"^1.0.0\"\n  local: workspace:*\ncatalogs:\n  legacy:\n    hono: '4.6.0'\n    alias: npm:real@1.0.0\n";
    for path in ["pnpm-workspace.yaml", ".yarnrc.yml"] {
        assert_eq!(
            replace(Manager::Npm, path, old, "2.0.0", None),
            old.replace("3.23.8", "2.0.0")
                .replace("^1.0.0", "2.0.0")
                .replace("'4.6.0'", "'2.0.0'")
                .replace("real@1.0.0", "real@2.0.0"),
            "{path}"
        );
    }
}
#[test]
fn bun_catalogs_in_the_root_manifest_are_edited_in_place() {
    let old = "{\n  \"workspaces\": {\n    \"packages\": [\"packages/*\"],\n    \"catalog\": {\"zod\": \"3.23.8\"},\n    \"catalogs\": {\"legacy\": {\"hono\": \"4.6.0\"}}\n  },\n  \"catalog\": {\"react\": \"^18.0.0\"}\n}\n";
    assert_eq!(
        replace(Manager::Npm, "package.json", old, "2.0.0", None),
        old.replace("3.23.8", "2.0.0")
            .replace("4.6.0", "2.0.0")
            .replace("^18.0.0", "2.0.0")
    );
}
#[test]
fn node_version_files_keep_the_v_prefix_and_trailing_text() {
    assert_eq!(
        replace(Manager::Npm, ".nvmrc", "v20.11.0\n", "22.1.0", None),
        "v22.1.0\n"
    );
    assert_eq!(
        replace(Manager::Npm, "app/.node-version", "20\n", "22", None),
        "22\n"
    );
}
#[test]
fn pyproject_edits_specifiers_inside_strings_and_poetry_scalars() {
    let old = "[project]\ndependencies = [\"httpx>=0.27.0\", 'ruff[x] (==0.6.0) ; python_version > \"3\"']\n[tool.poetry.dependencies]\nrich = \"^13.7\"\nattrs = { version = '~23.2' }\n";
    let new = replace(Manager::Pyproject, "pyproject.toml", old, "==2.0.0", None);
    assert_eq!(
        new,
        old.replace(">=0.27.0", "==2.0.0")
            .replace("==0.6.0", "==2.0.0")
            .replace("^13.7", "==2.0.0")
            .replace("~23.2", "==2.0.0")
    );
    assert_eq!(
        replace(
            Manager::Pyproject,
            ".python-version",
            "3.12.4\n",
            "3.13.1",
            None
        ),
        "3.13.1\n"
    );
}
#[test]
fn pre_commit_revs_keep_their_quoting() {
    let old = "repos:\n  - repo: https://github.com/a/b\n    rev: v1.0.0 # pinned\n  - repo: https://gitlab.com/c/d\n    rev: \"1.0.0\"\n";
    assert_eq!(
        replace(
            Manager::PreCommit,
            ".pre-commit-config.yaml",
            old,
            "v2.0.0",
            None
        ),
        old.replace("v1.0.0", "v2.0.0")
            .replace("\"1.0.0\"", "\"v2.0.0\"")
    );
}
#[test]
fn toolchain_chart_and_devcontainer_edits_stay_in_place() {
    assert_eq!(
        replace(
            Manager::Cargo,
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.82.0\"\n",
            "1.99.0",
            None
        ),
        "[toolchain]\nchannel = \"1.99.0\"\n"
    );
    assert_eq!(
        replace(
            Manager::Terraform,
            ".terraform-version",
            "v1.14.7\n",
            "1.15.0",
            None
        ),
        "v1.15.0\n"
    );
    let chart = "dependencies:\n  - name: redis\n    version: \"^20.0.0\"\n    repository: https://charts.example.test\n";
    assert_eq!(
        replace(Manager::Helm, "Chart.yaml", chart, "^21.0.0", None),
        chart.replace("^20.0.0", "^21.0.0")
    );
    let devcontainer = "{\"features\": {\"ghcr.io/devcontainers/features/node:1\": {}}}";
    assert_eq!(
        replace(
            Manager::Devcontainer,
            ".devcontainer.json",
            devcontainer,
            "2",
            None
        ),
        devcontainer.replace("node:1", "node:2")
    );
}
#[test]
fn maven_and_gradle_edits_replace_only_the_version() {
    let pom = "<project><properties><v>1.0</v></properties><dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId><version>${v}</version></dependency></dependencies></project>";
    assert_eq!(
        replace(Manager::Maven, "pom.xml", pom, "2.0", None),
        pom.replace("<v>1.0</v>", "<v>2.0</v>")
    );
    let catalog = "[libraries]\nokhttp = \"com.squareup.okhttp3:okhttp:4.12.0\"\n";
    assert_eq!(
        replace(
            Manager::Gradle,
            "gradle/libs.versions.toml",
            catalog,
            "5.0.0",
            None
        ),
        catalog.replace("4.12.0", "5.0.0")
    );
}
#[test]
fn nuget_attribute_child_and_json_edits() {
    let project = "<PackageReference Include=\"A\" Version=\"1.0.0\" /><PackageReference Include=\"B\"><Version>2.0.0</Version></PackageReference>";
    assert_eq!(
        replace(Manager::Nuget, "App.csproj", project, "3.0.0", None),
        project.replace("1.0.0", "3.0.0").replace("2.0.0", "3.0.0")
    );
    let tools = "{\"tools\":{\"dotnet-ef\":{\"version\":\"9.0.0\"}}}";
    assert_eq!(
        replace(
            Manager::Nuget,
            ".config/dotnet-tools.json",
            tools,
            "9.0.1",
            None
        ),
        tools.replace("9.0.0", "9.0.1")
    );
}
#[test]
fn bundler_requirements_keep_their_quotes() {
    let gemfile = "gem \"rails\", \"~> 7.1.0\"\ngem 'puma', '6.4.2'\n";
    assert_eq!(
        replace(Manager::Bundler, "Gemfile", gemfile, "~> 8.0.0", None),
        gemfile
            .replace("~> 7.1.0", "~> 8.0.0")
            .replace("6.4.2", "~> 8.0.0")
    );
}
#[test]
fn composer_constraints_are_replaced_in_place() {
    let manifest = "{\n    \"require\": {\n        \"laravel/framework\": \"^11.9\"\n    }\n}\n";
    assert_eq!(
        replace(Manager::Composer, "composer.json", manifest, "^12.0", None),
        manifest.replace("^11.9", "^12.0")
    );
}
#[test]
fn gradle_variable_versions_are_edited_at_their_definition() {
    let files = read_files([
        (
            "build.gradle".into(),
            "dependencies {\n    implementation \"io.swagger.core.v3:swagger-core:$swaggerVersion\"\n    implementation \"com.fasterxml.jackson.core:jackson-databind:$versions.jackson\"\n}\n".into(),
        ),
        ("gradle.properties".into(), "swaggerVersion=2.2.55\n".into()),
        ("gradle/dependencies.gradle".into(), "versions += [\n  jackson: \"2.15.0\",\n]\n".into()),
    ]);
    let deps = Scanner::new(&config(Manager::Gradle))
        .unwrap()
        .extract(&files)
        .unwrap()
        .dependencies;
    assert_eq!(deps.len(), 2);
    for (dep, value) in deps.iter().zip(["2.21.0", "2.2.60"]) {
        let text = &read(&files, &dep.file);
        let changed = apply(text, edits(dep, text, value, None).unwrap()).unwrap();
        assert_eq!(changed, text.replace(&dep.current, value), "{}", dep.file);
        assert!(edits(dep, text, "1.0\"; evil", None).is_err());
        assert!(edits(dep, text, "${x}", None).is_err());
    }
}
#[test]
fn terraform_versions_are_replaced_inside_their_quotes() {
    let text = "terraform {\n  required_version = \">= 1.5.7\"\n  required_providers {\n    aws = {\n      source  = \"hashicorp/aws\"\n      version = \">= 6.59\"\n    }\n  }\n}\nmodule \"vpc\" {\n  source  = \"terraform-aws-modules/vpc/aws\"\n  version = \"5.0.0\"\n}\n";
    let deps = Scanner::new(&config(Manager::Terraform))
        .unwrap()
        .extract(&read_files([("versions.tf".into(), text.into())]))
        .unwrap()
        .dependencies;
    let aws = deps.iter().find(|d| d.name == "aws").unwrap();
    let changed = apply(text, edits(aws, text, ">= 6.60", None).unwrap()).unwrap();
    assert_eq!(changed, text.replace("\">= 6.59\"", "\">= 6.60\""));
    let vpc = deps.iter().find(|d| d.current == "5.0.0").unwrap();
    let changed = apply(text, edits(vpc, text, "5.1.0", None).unwrap()).unwrap();
    assert_eq!(changed, text.replace("\"5.0.0\"", "\"5.1.0\""));
}
#[test]
fn composer_constraints_with_spaces_are_replaced() {
    let manifest = "{\n    \"require\": {\n        \"guzzlehttp/guzzle\": \"^7.8.2\"\n    }\n}\n";
    assert_eq!(
        replace(
            Manager::Composer,
            "composer.json",
            manifest,
            "^7.8.2 || ^8.0",
            None
        ),
        manifest.replace("^7.8.2", "^7.8.2 || ^8.0")
    );
}

#[test]
fn woodpecker_pins_anchored_images_once_at_the_anchor() {
    let digest = format!("sha256:{}", "a".repeat(64));
    let text = "variables:\n  - &golang 'golang:1.22'\nsteps:\n  a:\n    image: *golang\n  b:\n    image: *golang\n  c:\n    image: woodpeckerci/plugin-git:2.5.0 # plugin\n";
    let new = replace(
        Manager::Woodpecker,
        ".woodpecker/ci.yaml",
        text,
        "1.22",
        Some(&digest),
    );
    assert!(
        new.contains(&format!("&golang 'golang:1.22@{digest}'")),
        "{new}"
    );
    assert_eq!(new.matches("*golang").count(), 2, "{new}");
    assert!(new.contains("woodpeckerci/plugin-git:1.22@"), "{new}");
    assert!(new.ends_with("# plugin\n"), "{new}");
}
#[test]
fn gitlab_ci_pins_images_and_bumps_include_and_component_refs_in_place() {
    let digest = format!("sha256:{}", "a".repeat(64));
    let old = "image: node:22-slim # runtime\ndefault:\n  services:\n    - name: 'postgres:16.3'\n      alias: db\n";
    assert_eq!(
        replace(
            Manager::Gitlabci,
            ".gitlab-ci.yml",
            old,
            "22-slim",
            Some(&digest)
        ),
        old.replace("node:22-slim", &format!("node:22-slim@{digest}"))
            .replace("postgres:16.3", &format!("postgres:22-slim@{digest}"))
    );
    let old = "include:\n  - component: \"gitlab.com/components/sast/sast@3.4.0\" # scan\n  - project: grp/proj\n    ref: 'v1.2.0'\n";
    assert_eq!(
        replace(Manager::Gitlabci, ".gitlab-ci.yml", old, "3.5.0", None),
        old.replace("@3.4.0", "@3.5.0")
    );
    assert_eq!(
        replace(
            Manager::GitlabciInclude,
            ".gitlab-ci.yml",
            old,
            "v1.3.0",
            None
        ),
        old.replace("'v1.2.0'", "'v1.3.0'")
    );
}
/// A component's version is the tail of its scalar and stays bare; a whole
/// `ref:` that YAML would read as the float 1.1 is quoted.
#[test]
fn gitlab_numeric_refs_keep_their_text() {
    let old = "include:\n  - component: gitlab.com/grp/proj/comp@1.0\n  - project: grp/proj\n    ref: 1.0\n";
    assert_eq!(
        replace(Manager::Gitlabci, ".gitlab-ci.yml", old, "1.10", None),
        old.replace("comp@1.0", "comp@1.10")
    );
    assert_eq!(
        replace(
            Manager::GitlabciInclude,
            ".gitlab-ci.yml",
            old,
            "1.10",
            None
        ),
        old.replace("ref: 1.0", "ref: \"1.10\"")
    );
}

/// A plain YAML value stays plain only when YAML reads the new text back
/// as that same string; `tag: 1.10` would be the float 1.1 to Helm.
#[test]
fn yaml_values_are_quoted_unless_they_read_back_as_the_same_string() {
    let old = "image:\n  repository: example/app\n  tag: 1.9\n";
    assert_eq!(
        replace(Manager::HelmValues, "values.yaml", old, "1.10", None),
        old.replace("1.9", "\"1.10\"")
    );
    let old = "image:\n  repository: example/app\n  tag: v1.9\n";
    assert_eq!(
        replace(Manager::HelmValues, "values.yaml", old, "v1.10", None),
        old.replace("v1.9", "v1.10")
    );
    let old = "apiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\nimages:\n  - name: nginx\n    newTag: 1.10\nhelmCharts:\n  - name: podinfo\n    repo: https://stefanprodan.github.io/podinfo\n    version: 2\n";
    assert_eq!(
        replace(Manager::Kustomize, "kustomization.yaml", old, "3", None),
        old.replace("newTag: 1.10", "newTag: \"3\"")
            .replace("version: 2", "version: \"3\"")
    );
}

/// A `uses:` line inside a step's script is text: the edit lands on the
/// real step, comment and all.
#[test]
fn action_edits_skip_matching_lines_inside_run_scripts() {
    let old = "jobs:\n  a:\n    steps:\n      - run: |\n          cat > w.yml <<EOF\n          - uses: actions/checkout@v3\n          EOF\n      - uses: actions/checkout@v3 # pinned\n";
    let dependencies = Scanner::new(&config(Manager::GithubActions))
        .unwrap()
        .extract(&read_files([(
            ".github/workflows/ci.yml".into(),
            old.into(),
        )]))
        .unwrap()
        .dependencies;
    assert_eq!(dependencies.len(), 1);
    let dep = &dependencies[0];
    assert_eq!(
        &old[dep.location.start..dep.location.end],
        "actions/checkout@v3 # pinned"
    );
    assert!(dep.location.start > old.find("- uses: actions/checkout@v3 #").unwrap());
    let changes = edits(dep, old, "v4", None).unwrap();
    assert_eq!(
        apply(old, changes).unwrap(),
        old.replace("checkout@v3 # pinned", "checkout@v4 # pinned")
    );
}

#[test]
fn copier_commit_is_never_edited() {
    let text = "_commit: v1.4.0\n_src_path: gh:acme/template\n";
    let dependencies = Scanner::new(&config(Manager::Copier))
        .unwrap()
        .extract(&read_files([(".copier-answers.yml".into(), text.into())]))
        .unwrap()
        .dependencies;
    assert_eq!(dependencies.len(), 1);
    let error = edits(&dependencies[0], text, "v1.6.0", None).unwrap_err();
    assert!(error.contains("copier update"), "{error}");
}

#[test]
fn apm_refs_keep_their_tag_and_pins_keep_the_tag_comment() {
    let sha = "fb2851683d0b49ef9e1e0c6d0a9a3e6a1f0e2b3c";
    let old = "dependencies:\n  apm:\n    - owner/repo#v1\n";
    assert_eq!(
        replace(Manager::Apm, "apm.yml", old, "v2", None),
        "dependencies:\n  apm:\n    - owner/repo#v2\n"
    );
    assert_eq!(
        replace(Manager::Apm, "apm.yml", old, "v1", Some(sha)),
        format!("dependencies:\n  apm:\n    - owner/repo#{sha} # v1\n")
    );
    let pinned = format!(
        "dependencies:\n  apm:\n    - 'owner/repo/sub#{}' # v1.0.0 stable\n",
        "b".repeat(40)
    );
    assert_eq!(
        replace(Manager::Apm, "apm.yml", &pinned, "v1.1.0", Some(sha)),
        format!("dependencies:\n  apm:\n    - 'owner/repo/sub#{sha}' # v1.1.0 stable\n")
    );
}

#[test]
fn package_lock_versions_are_edited_as_json_strings() {
    let text = "{\n  \"name\": \"app\",\n  \"lockfileVersion\": 3,\n  \"packages\": {\n    \"\": {\n      \"name\": \"app\"\n    },\n    \"node_modules/fixture\": {\n      \"version\": \"1.0.0\"\n    }\n  }\n}\n";
    let extraction = Scanner::new(&config(Manager::Npm))
        .unwrap()
        .extract(&read_files([("package-lock.json".into(), text.into())]))
        .unwrap();
    let dep = extraction
        .locked
        .iter()
        .find(|l| l.package == "fixture")
        .expect("lockfile package")
        .dependency();
    let changed = apply(text, edits(&dep, text, "2.0.0", None).unwrap()).unwrap();
    assert_eq!(changed, text.replace("\"1.0.0\"", "\"2.0.0\""));
}

#[test]
fn ruby_version_files_are_bare_while_gemfile_ruby_is_quoted_inner() {
    assert_eq!(
        replace(Manager::Bundler, ".ruby-version", "3.2.1\n", "3.3.0", None),
        "3.3.0\n"
    );
    let deps = Scanner::new(&config(Manager::Bundler))
        .unwrap()
        .extract(&read_files([(".ruby-version".into(), "3.2.1\n".into())]))
        .unwrap()
        .dependencies;
    assert!(edits(&deps[0], "3.2.1\n", "3.3.0 extra", None).is_err());
    let gemfile = "ruby \"3.2.1\"\n";
    assert_eq!(
        replace(Manager::Bundler, "Gemfile", gemfile, "3.3.0", None),
        gemfile.replace("3.2.1", "3.3.0")
    );
}

#[test]
fn quoted_string_pins_refuse_targets_that_would_break_out() {
    let text = "[toolchain]\nchannel = \"1.82.0\"\n";
    let deps = Scanner::new(&config(Manager::Cargo))
        .unwrap()
        .extract(&read_files([("rust-toolchain.toml".into(), text.into())]))
        .unwrap()
        .dependencies;
    assert_eq!(deps.len(), 1);
    assert!(edits(&deps[0], text, "1.0\"; evil", None).is_err());
    assert_eq!(
        apply(text, edits(&deps[0], text, "1.99.0", None).unwrap()).unwrap(),
        text.replace("1.82.0", "1.99.0")
    );
    for (path, text) in [
        ("global.json", "{\"sdk\":{\"version\":\"8.0.100\"}}\n"),
        (
            ".config/dotnet-tools.json",
            "{\"tools\":{\"dotnet-ef\":{\"version\":\"9.0.0\"}}}\n",
        ),
    ] {
        let deps = Scanner::new(&config(Manager::Nuget))
            .unwrap()
            .extract(&read_files([(path.into(), text.into())]))
            .unwrap()
            .dependencies;
        assert_eq!(deps.len(), 1, "{path}");
        assert!(edits(&deps[0], text, "9.0\"100", None).is_err(), "{path}");
    }
    let project = "<Project><ItemGroup><PackageReference Include=\"A\" Version=\"1.0.0\" /></ItemGroup></Project>";
    let deps = Scanner::new(&config(Manager::Nuget))
        .unwrap()
        .extract(&read_files([("App.csproj".into(), project.into())]))
        .unwrap()
        .dependencies;
    assert_eq!(deps.len(), 1);
    assert!(edits(&deps[0], project, "2.0\"0", None).is_err());
    assert_eq!(
        apply(project, edits(&deps[0], project, "2.0.0", None).unwrap()).unwrap(),
        project.replace("1.0.0", "2.0.0")
    );
    let devcontainer = "{\"image\":\"alpine:3.19\"}";
    assert_eq!(
        replace(
            Manager::Devcontainer,
            ".devcontainer.json",
            devcontainer,
            "3.20",
            None
        ),
        devcontainer.replace("3.19", "3.20")
    );
}

#[test]
fn apm_pins_leave_a_tab_separated_comment_after_the_new_one() {
    let sha = "fb2851683d0b49ef9e1e0c6d0a9a3e6a1f0e2b3c";
    assert_eq!(
        replace(
            Manager::Apm,
            "apm.yml",
            "dependencies:\n  apm:\n    - owner/repo#v1.0.0\t# note\n",
            "v1.0.0",
            Some(sha)
        ),
        format!("dependencies:\n  apm:\n    - owner/repo#{sha} # v1.0.0\t# note\n")
    );
}

fn dep(
    manager: Manager,
    form: patchula_manager::EditForm,
    pointer: &str,
) -> patchula_manager::Dependency {
    patchula_manager::Dependency {
        manager,
        file: "manifest".into(),
        location: patchula_manager::Location {
            start: 0,
            end: 1,
            line: 1,
            column: 1,
            pointer: pointer.into(),
        },
        form,
        name: "foo".into(),
        package: "foo".into(),
        kind: patchula_words::DependencyKind::Production,
        current: "1.0.0".into(),
        resolved: None,
        digest: None,
        source: patchula_words::Source::Npm,
        scheme: patchula_words::Scheme::Semver,
        extract: None,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
        cooldown: None,
    }
}

#[test]
fn an_extracted_scalar_that_differs_from_the_dependency_is_refused() {
    let text = "{\"dependencies\":{\"foo\":\"9.9.9\"}}";
    let start = text.find("\"9.9.9\"").unwrap();
    let mut dep = dep(
        Manager::Npm,
        patchula_manager::EditForm::Scalar(patchula_manager::Syntax::Json),
        "/dependencies/foo",
    );
    dep.location.start = start;
    dep.location.end = start + "\"9.9.9\"".len();
    let error = edits(&dep, text, "2.0.0", None).unwrap_err();
    assert!(error.contains("does not match"), "{error}");
}

/// A form with no digest field to add refuses a pin rather than inventing
/// one.
#[test]
fn a_separate_yaml_digest_field_the_form_cannot_add_is_refused() {
    let text = "image:\n  tag: 1.0.0\n";
    let start = text.find("1.0.0").unwrap();
    let mut dep = dep(
        Manager::Npm,
        patchula_manager::EditForm::Image {
            syntax: patchula_manager::Syntax::Yaml,
            digest: patchula_manager::DigestField::Existing("/0/image/digest".into()),
            comment: false,
        },
        "/0/image/tag",
    );
    dep.location.start = start;
    dep.location.end = start + "1.0.0".len();
    dep.current = "1.0.0".into();
    let digest = format!("sha256:{}", "a".repeat(64));
    let error = edits(&dep, text, "2.0.0", Some(&digest)).unwrap_err();
    assert!(error.contains("no digest beside it"), "{error}");
}

#[test]
fn flux_oci_repository_updates_existing_digest_with_tag() {
    let old = format!("sha256:{}", "a".repeat(64));
    let new = format!("sha256:{}", "b".repeat(64));
    let text = format!(
        "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  interval: 5m\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: \"6.6.2\"\n    digest: \"{old}\"\n"
    );
    let bumped = replace(
        Manager::Flux,
        "apps/podinfo.yaml",
        &text,
        "6.7.1",
        Some(&new),
    );
    assert_eq!(
        bumped,
        text.replace("\"6.6.2\"", "\"6.7.1\"").replace(&old, &new)
    );

    // A digest-only refresh changes only `spec.ref.digest`.
    let refreshed = replace(
        Manager::Flux,
        "apps/podinfo.yaml",
        &text,
        "6.6.2",
        Some(&new),
    );
    assert_eq!(refreshed, text.replace(&old, &new));

    // A pinned OCIRepository cannot bump `tag` without a replacement digest.
    let deps = Scanner::new(&config(Manager::Flux))
        .unwrap()
        .extract(&read_files([("apps/podinfo.yaml".into(), text.clone())]))
        .unwrap()
        .dependencies;
    let error = edits(&deps[0], &text, "6.7.1", None).unwrap_err();
    assert!(error.contains("cannot change a pinned image"), "{error}");

    // Mixed quoting and reversed key order keep each field's own quoting.
    let reversed = format!(
        "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    digest: '{old}'\n    tag: 6.6.2\n"
    );
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            &reversed,
            "6.7.1",
            Some(&new)
        ),
        reversed.replace("6.6.2", "6.7.1").replace(&old, &new)
    );
}

#[test]
fn flux_oci_repository_inserts_missing_digest_field() {
    let digest = format!("sha256:{}", "c".repeat(64));

    // Bump + insert in a standard block mapping, matching tag quoting.
    let quoted = "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  interval: 5m\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: \"6.6.2\"\n";
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            quoted,
            "6.7.1",
            Some(&digest)
        ),
        format!(
            "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  interval: 5m\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: \"6.7.1\"\n    digest: \"{digest}\"\n"
        )
    );

    // Pin-only (same tag, new digest) inserts `digest` without changing `tag`.
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            quoted,
            "6.6.2",
            Some(&digest)
        ),
        format!(
            "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  interval: 5m\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: \"6.6.2\"\n    digest: \"{digest}\"\n"
        )
    );

    // With `digest = None` (e.g. `imageDigests = false`), only `tag` updates.
    assert_eq!(
        replace(Manager::Flux, "apps/podinfo.yaml", quoted, "6.7.1", None),
        quoted.replace("\"6.6.2\"", "\"6.7.1\"")
    );

    // Inline comment on `tag`, CRLF endings, and no trailing newline at EOF.
    let commented = "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: '6.6.2' # pin\n";
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            commented,
            "6.7.1",
            Some(&digest)
        ),
        format!(
            "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: '6.7.1' # pin\n    digest: '{digest}'\n"
        )
    );

    let crlf = "apiVersion: source.toolkit.fluxcd.io/v1\r\nkind: OCIRepository\r\nmetadata:\r\n  name: podinfo\r\nspec:\r\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\r\n  ref:\r\n    tag: \"6.6.2\"\r\n";
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            crlf,
            "6.7.1",
            Some(&digest)
        ),
        format!(
            "apiVersion: source.toolkit.fluxcd.io/v1\r\nkind: OCIRepository\r\nmetadata:\r\n  name: podinfo\r\nspec:\r\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\r\n  ref:\r\n    tag: \"6.7.1\"\r\n    digest: \"{digest}\"\r\n"
        )
    );

    let no_eof_nl = "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: 1.9";
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            no_eof_nl,
            "1.10",
            Some(&digest)
        ),
        format!(
            "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: \"1.10\"\n    digest: {digest}"
        )
    );

    // Multiline block entry aligns `digest` with the `tag` key, not its value.
    let multiline = "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag:\n      \"6.6.2\"\n";
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            multiline,
            "6.7.1",
            Some(&digest)
        ),
        format!(
            "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag:\n      \"6.7.1\"\n    digest: \"{digest}\"\n"
        )
    );

    // Flow mappings (with or without anchor, and updating an existing flow digest).
    let flow = "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref: &r { tag: \"6.6.2\" } # note\n";
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            flow,
            "6.7.1",
            Some(&digest)
        ),
        format!(
            "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref: &r {{ tag: \"6.7.1\", digest: \"{digest}\" }} # note\n"
        )
    );

    let old = format!("sha256:{}", "a".repeat(64));
    let flow_existing = format!(
        "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref: {{ tag: \"6.6.2\", digest: \"{old}\" }}\n"
    );
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            &flow_existing,
            "6.7.1",
            Some(&digest)
        ),
        flow_existing
            .replace("\"6.6.2\"", "\"6.7.1\"")
            .replace(&old, &digest)
    );

    // Multi-document manifest: one tag-only, one already pinned.
    let multi = format!(
        "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: a\nspec:\n  url: oci://ghcr.io/example/a\n  ref:\n    tag: \"1.0.0\"\n---\napiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: b\nspec:\n  url: oci://ghcr.io/example/b\n  ref:\n    tag: \"1.0.0\"\n    digest: \"{old}\"\n"
    );
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/multi.yaml",
            &multi,
            "1.1.0",
            Some(&digest)
        ),
        format!(
            "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: a\nspec:\n  url: oci://ghcr.io/example/a\n  ref:\n    tag: \"1.1.0\"\n    digest: \"{digest}\"\n---\napiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: b\nspec:\n  url: oci://ghcr.io/example/b\n  ref:\n    tag: \"1.1.0\"\n    digest: \"{digest}\"\n"
        )
    );
}

#[test]
fn flux_oci_repository_edge_cases_for_existing_and_semver_refs() {
    let digest = format!("sha256:{}", "d".repeat(64));

    // Empty quoted, null or bare-empty `digest` is filled in place without
    // duplicating the key.
    for (before, after) in [
        ("    digest: \"\"\n", format!("    digest: \"{digest}\"\n")),
        ("    digest: null\n", format!("    digest: {digest}\n")),
        ("    digest:\n", format!("    digest: \"{digest}\"\n")),
        (
            "    digest: # pinned\n",
            format!("    digest: \"{digest}\" # pinned\n"),
        ),
    ] {
        let text = format!(
            "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: \"6.6.2\"\n{before}"
        );
        let updated = replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            &text,
            "6.7.1",
            Some(&digest),
        );
        assert_eq!(
            updated,
            text.replace("\"6.6.2\"", "\"6.7.1\"")
                .replace(before, &after)
        );
    }

    // An existing block-scalar `digest` is refused rather than duplicated.
    {
        let bad = "    digest: |\n      sha256:abc\n";
        let text = format!(
            "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    tag: \"6.6.2\"\n{bad}"
        );
        let deps = Scanner::new(&config(Manager::Flux))
            .unwrap()
            .extract(&read_files([("apps/podinfo.yaml".into(), text.clone())]))
            .unwrap()
            .dependencies;
        let error = edits(&deps[0], &text, "6.7.1", Some(&digest)).unwrap_err();
        assert!(error.contains("not an editable scalar"), "{error}");
    }

    // `spec.ref.semver` alone never gets a `digest:` inserted.
    let semver = "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    semver: \"6.x\"\n";
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/podinfo.yaml",
            semver,
            "7.x",
            Some(&digest)
        ),
        semver.replace("\"6.x\"", "\"7.x\"")
    );

    // Explicit YAML key `? tag` cannot determine clean indentation and is refused.
    let explicit = "apiVersion: source.toolkit.fluxcd.io/v1\nkind: OCIRepository\nmetadata:\n  name: podinfo\nspec:\n  url: oci://ghcr.io/stefanprodan/manifests/podinfo\n  ref:\n    ? tag\n    : \"6.6.2\"\n";
    let deps = Scanner::new(&config(Manager::Flux))
        .unwrap()
        .extract(&read_files([("apps/podinfo.yaml".into(), explicit.into())]))
        .unwrap()
        .dependencies;
    let error = edits(&deps[0], explicit, "6.7.1", Some(&digest)).unwrap_err();
    assert!(error.contains("indentation"), "{error}");
}

fn scan(manager: Manager, path: &str, text: &str) -> patchula_manager::Extraction {
    Scanner::new(&config(manager))
        .unwrap()
        .extract(&read_files([(path.into(), text.into())]))
        .unwrap()
}

/// An action an alias reaches is one dependency, edited at its anchor; one
/// in a flow collection is edited in place and gains no version comment,
/// which would swallow the collection's closing bracket.
#[test]
fn aliased_and_flow_style_actions_edit_in_place() {
    let digest = "b".repeat(40);
    let old = "jobs:\n  a:\n    steps:\n      - uses: &co actions/checkout@v4 # keep\n  b:\n    steps:\n      - uses: *co\n      - {uses: actions/setup-node@v4, with: {node-version-file: .nvmrc}}\n  c: {steps: [{uses: \"actions/cache@v4\"}]}\n";
    let path = ".github/workflows/ci.yml";
    let deps = scan(Manager::GithubActions, path, old).dependencies;
    let mut names: Vec<_> = deps.iter().map(|dep| dep.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["actions/cache", "actions/checkout", "actions/setup-node"]
    );
    assert_eq!(
        replace(Manager::GithubActions, path, old, "v5", Some(&digest)),
        format!(
            "jobs:\n  a:\n    steps:\n      - uses: &co actions/checkout@{digest} # v5 keep\n  b:\n    steps:\n      - uses: *co\n      - {{uses: actions/setup-node@{digest}, with: {{node-version-file: .nvmrc}}}}\n  c: {{steps: [{{uses: \"actions/cache@{digest}\"}}]}}\n"
        )
    );
}

/// Runner labels are found through the YAML structure: through an alias, in
/// flow style and quoted.
#[test]
fn aliased_flow_and_quoted_runner_labels_edit_in_place() {
    let old = "jobs:\n  a:\n    runs-on: &os ubuntu-22.04\n  b:\n    runs-on: *os\n  c: {runs-on: [ubuntu-22.04]}\n  d:\n    runs-on: 'ubuntu-22.04'\n";
    let path = ".github/workflows/ci.yml";
    assert_eq!(
        scan(Manager::GithubActions, path, old).dependencies.len(),
        3
    );
    assert_eq!(
        replace(Manager::GithubActions, path, old, "24.04", None),
        old.replace("22.04", "24.04")
    );
}

/// An anchor whose aliases give it different meanings is left alone with
/// the reason; the rest of the file is still read.
#[test]
fn an_anchor_used_with_different_meanings_is_skipped() {
    let old = "jobs:\n  a:\n    uses: &w org/repo/.github/workflows/w.yml@v1\n  b:\n    steps:\n      - uses: *w\n      - uses: actions/checkout@v4\n";
    let found = scan(Manager::GithubActions, ".github/workflows/ci.yml", old);
    let names: Vec<_> = found
        .dependencies
        .iter()
        .map(|dep| dep.name.as_str())
        .collect();
    assert_eq!(names, ["actions/checkout"]);
    assert!(
        found
            .skipped
            .iter()
            .any(|s| s.reason.contains("different meanings")),
        "{:?}",
        found.skipped
    );
}

/// A Helm values image map without a `digest` key takes its digest after
/// the tag, as Renovate writes it, in block and flow maps, quoted or not.
#[test]
fn helm_values_pin_the_digest_after_a_tag_without_a_digest_key() {
    let digest = format!("sha256:{}", "d".repeat(64));
    let old = "image:\n  repository: nginx\n  tag: 1.25.0 # web\nsidecar:\n  repository: nginx\n  tag: \"1.25.0\"\njob: {repository: nginx, tag: '1.25.0'}\n";
    assert_eq!(
        replace(
            Manager::HelmValues,
            "values.yaml",
            old,
            "1.27.0",
            Some(&digest)
        ),
        format!(
            "image:\n  repository: nginx\n  tag: 1.27.0@{digest} # web\nsidecar:\n  repository: nginx\n  tag: \"1.27.0@{digest}\"\njob: {{repository: nginx, tag: '1.27.0@{digest}'}}\n"
        )
    );
    // Pinning alone keeps the tag; an update without a digest moves it alone.
    assert_eq!(
        replace(
            Manager::HelmValues,
            "values.yaml",
            old,
            "1.25.0",
            Some(&digest)
        ),
        old.replace("1.25.0", &format!("1.25.0@{digest}"))
    );
    assert_eq!(
        replace(Manager::HelmValues, "values.yaml", old, "1.27.0", None),
        old.replace("1.25.0", "1.27.0")
    );
    // A tag YAML reads as a number keeps its text, and is quoted only where
    // the new tag alone would read as one.
    let numeric = "image:\n  repository: nginx\n  tag: 1.10\n";
    assert_eq!(
        replace(
            Manager::HelmValues,
            "values.yaml",
            numeric,
            "1.10",
            Some(&digest)
        ),
        format!("image:\n  repository: nginx\n  tag: 1.10@{digest}\n")
    );
    assert_eq!(
        replace(Manager::HelmValues, "values.yaml", numeric, "1.11", None),
        "image:\n  repository: nginx\n  tag: \"1.11\"\n"
    );
}

/// A tag that already holds its digest is read as that tag and digest, and
/// both move together.
#[test]
fn helm_values_move_a_digest_held_after_the_tag() {
    let (a, b) = (
        format!("sha256:{}", "a".repeat(64)),
        format!("sha256:{}", "b".repeat(64)),
    );
    let old = format!(
        "image:\n  registry: docker.io\n  repository: library/nginx\n  tag: \"1.25.0@{a}\"\n"
    );
    let deps = scan(Manager::HelmValues, "values.yaml", &old).dependencies;
    assert_eq!(deps.len(), 1);
    assert_eq!(
        (deps[0].package.as_str(), deps[0].current.as_str()),
        ("docker.io/library/nginx", "1.25.0")
    );
    assert_eq!(deps[0].digest.as_deref(), Some(a.as_str()));
    assert_eq!(
        replace(Manager::HelmValues, "values.yaml", &old, "1.27.0", Some(&b)),
        old.replace(&format!("1.25.0@{a}"), &format!("1.27.0@{b}"))
    );
    assert_eq!(
        replace(Manager::HelmValues, "values.yaml", &old, "1.25.0", Some(&b)),
        old.replace(&a, &b)
    );
    let error = edits(&deps[0], &old, "1.27.0", None).unwrap_err();
    assert!(error.contains("cannot change a pinned image"), "{error}");
    // An empty `digest` key beside it does not compete with it.
    let empty = format!("image:\n  repository: nginx\n  tag: 1.25.0@{a}\n  digest: \"\"\n");
    assert_eq!(
        replace(
            Manager::HelmValues,
            "values.yaml",
            &empty,
            "1.27.0",
            Some(&b)
        ),
        empty.replace(&format!("1.25.0@{a}"), &format!("1.27.0@{b}"))
    );
    // A digest after the tag and another in the key: no one of them is
    // known to be the one the chart reads, so the image is skipped.
    let both = format!("image:\n  repository: nginx\n  tag: 1.25.0@{a}\n  digest: {b}\n");
    let found = scan(Manager::HelmValues, "values.yaml", &both);
    assert!(found.dependencies.is_empty(), "{:?}", found.dependencies);
    assert_eq!(found.skipped.len(), 1, "{:?}", found.skipped);
}

/// A `digest` key a Helm values map already has, empty or not, is filled or
/// replaced in place, and the tag stays a tag. Kustomize's own `digest`
/// field is added when absent.
#[test]
fn existing_digest_keys_are_filled_in_place() {
    let (a, d) = (
        format!("sha256:{}", "a".repeat(64)),
        format!("sha256:{}", "d".repeat(64)),
    );
    let old = format!(
        "image:\n  repository: nginx\n  tag: 1.25.0\n  digest: {a}\nsidecar:\n  repository: nginx\n  tag: \"1.25.0\"\n  digest: \"\"\njob:\n  repository: nginx\n  tag: 1.25.0\n  digest: # set by CI\n"
    );
    assert_eq!(
        replace(Manager::HelmValues, "values.yaml", &old, "1.27.0", Some(&d)),
        format!(
            "image:\n  repository: nginx\n  tag: 1.27.0\n  digest: {d}\nsidecar:\n  repository: nginx\n  tag: \"1.27.0\"\n  digest: \"{d}\"\njob:\n  repository: nginx\n  tag: 1.27.0\n  digest: {d} # set by CI\n"
        )
    );
    let old = "images:\n  - name: nginx\n    newTag: 1.25.0\n";
    assert_eq!(
        replace(
            Manager::Kustomize,
            "kustomization.yaml",
            old,
            "1.27.0",
            Some(&d)
        ),
        format!("images:\n  - name: nginx\n    newTag: 1.27.0\n    digest: {d}\n")
    );
}

/// A Flux `HelmRelease`'s inline values pin their images after the tag, or
/// in the `digest` key they have.
#[test]
fn helm_release_values_pin_the_digest_after_the_tag() {
    let digest = format!("sha256:{}", "d".repeat(64));
    let old = "apiVersion: helm.toolkit.fluxcd.io/v2\nkind: HelmRelease\nmetadata:\n  name: web\nspec:\n  chartRef:\n    kind: OCIRepository\n    name: web\n  values:\n    image:\n      repository: ghcr.io/example/web\n      tag: v1.25.0\n    worker:\n      image: {repository: ghcr.io/example/web, tag: v1.25.0, digest: ''}\n";
    assert_eq!(
        replace(
            Manager::Flux,
            "apps/web.yaml",
            old,
            "v1.27.0",
            Some(&digest)
        ),
        format!(
            "apiVersion: helm.toolkit.fluxcd.io/v2\nkind: HelmRelease\nmetadata:\n  name: web\nspec:\n  chartRef:\n    kind: OCIRepository\n    name: web\n  values:\n    image:\n      repository: ghcr.io/example/web\n      tag: v1.27.0@{digest}\n    worker:\n      image: {{repository: ghcr.io/example/web, tag: v1.27.0, digest: '{digest}'}}\n"
        )
    );
}

/// An image map or tag an alias reuses is pinned once, at its anchor, when
/// every use keeps its digest after that tag.
#[test]
fn an_aliased_helm_values_image_is_pinned_once_at_its_anchor() {
    let digest = format!("sha256:{}", "d".repeat(64));
    for old in [
        "defaults: &img\n  repository: nginx\n  tag: 1.25.0\nimage: *img\n",
        "web:\n  repository: nginx\n  tag: &tag 1.25.0\nworker:\n  repository: nginx\n  tag: *tag\n",
    ] {
        assert_eq!(
            scan(Manager::HelmValues, "values.yaml", old)
                .dependencies
                .len(),
            1
        );
        assert_eq!(
            replace(
                Manager::HelmValues,
                "values.yaml",
                old,
                "1.27.0",
                Some(&digest)
            ),
            old.replace("1.25.0", &format!("1.27.0@{digest}"))
        );
    }
    // One use keeps its digest in a key, the other after the tag: pinning
    // would write the digest in one place and leave the other behind.
    let mixed = "web:\n  repository: nginx\n  tag: &tag 1.25.0\n  digest: \"\"\nworker:\n  repository: nginx\n  tag: *tag\n";
    let found = scan(Manager::HelmValues, "values.yaml", mixed);
    assert!(found.dependencies.is_empty(), "{:?}", found.dependencies);
    assert_eq!(found.skipped.len(), 1, "{:?}", found.skipped);
}

/// A tag anchor shared by images whose digests sit in separate fields has
/// no one update: moving it would leave every digest but one behind.
#[test]
fn a_tag_anchor_shared_by_images_with_their_own_digests_is_skipped() {
    let (a, b) = (
        format!("sha256:{}", "a".repeat(64)),
        format!("sha256:{}", "b".repeat(64)),
    );
    for (manager, path, old) in [
        (
            Manager::HelmValues,
            "values.yaml",
            format!(
                "web:\n  repository: nginx\n  tag: &tag 1.25.0\n  digest: {a}\nworker:\n  repository: nginx\n  tag: *tag\n  digest: {b}\n"
            ),
        ),
        (
            Manager::Kustomize,
            "kustomization.yaml",
            format!(
                "images:\n  - name: nginx\n    newTag: &tag 1.25.0\n    digest: {a}\n  - name: nginx\n    newTag: *tag\n    digest: {a}\n"
            ),
        ),
    ] {
        let found = scan(manager, path, &old);
        assert!(found.dependencies.is_empty(), "{:?}", found.dependencies);
        assert_eq!(found.skipped.len(), 1, "{:?}", found.skipped);
    }
}

/// A `digest` key whose value is a nested block, with nothing after its
/// colon on its own line, is not empty: it is refused, never filled.
#[test]
fn a_digest_key_with_a_nested_value_is_not_filled() {
    let digest = format!("sha256:{}", "d".repeat(64));
    let old = "images:\n  - name: nginx\n    newTag: 1.25.0\n    digest:\n      pinned: true\n";
    let deps = scan(Manager::Kustomize, "kustomization.yaml", old).dependencies;
    assert_eq!(deps.len(), 1);
    assert!(edits(&deps[0], old, "1.27.0", Some(&digest)).is_err());
}

/// A version anchor whose aliases serve different packages has no one
/// update: it is skipped with the reason. Aliases for the same package are
/// one dependency.
#[test]
fn a_yaml_anchor_shared_by_different_packages_is_skipped() {
    let old = "version: &v 1.0.0\na:\n  repository: nginx\n  tag: *v\nb:\n  repository: redis\n  tag: *v\n";
    let found = scan(Manager::HelmValues, "values.yaml", old);
    assert!(found.dependencies.is_empty(), "{:?}", found.dependencies);
    assert!(
        found
            .skipped
            .iter()
            .any(|s| s.reason.contains("different packages")),
        "{:?}",
        found.skipped
    );
    let old = "version: &v 1.0.0\na:\n  repository: nginx\n  tag: *v\nb:\n  repository: nginx\n  tag: *v\n";
    assert_eq!(
        replace(Manager::HelmValues, "values.yaml", old, "1.1.0", None),
        old.replace("1.0.0", "1.1.0")
    );
}

/// An extractor whose pattern may capture `digest` beside `current`.
fn image_extractor(pattern: &str, source: &str) -> Config {
    let mut config = config(Manager::Regex);
    config.extractors.push(patchula_config::Extractor {
        note: String::new(),
        paths: patchula_config::Patterns::compile(&["values.yaml".to_owned()]).unwrap(),
        patterns: vec![pattern.to_owned().try_into().unwrap()],
        source: source.into(),
        dependency: "{dependency}".into(),
        package: "{dependency}".into(),
        scheme: "docker".into(),
        extract: None,
        registry: None,
    });
    config
}

/// A `digest` capture pins the image: the tag and digest move together,
/// the digest alone refreshes, and a tag never moves without its digest.
/// Without the capture the extractor edits the tag alone, as before.
#[test]
fn an_extractor_digest_capture_moves_with_the_tag() {
    let old = format!("sha256:{}", "1".repeat(64));
    let new = format!("sha256:{}", "2".repeat(64));
    let text = format!(
        "config: |\n  plugin \"secret\" \"op\" {{\n    image = \"ghcr.io/acme/plugin:v0.2.0@{old}\"\n  }}\n"
    );
    let pinned = image_extractor(
        r#"image\s*=\s*"(?<dependency>ghcr\.io/[^:"]+):(?<current>v[^@"]+)(?:@(?<digest>sha256:[0-9a-f]{64}))?""#,
        "docker",
    );
    let extract = |config: &Config, text: &str| {
        Scanner::new(config)
            .unwrap()
            .extract(&read_files([("values.yaml".into(), text.into())]))
            .unwrap()
            .dependencies
    };
    let deps = extract(&pinned, &text);
    let [dep] = deps.as_slice() else {
        panic!("{deps:#?}")
    };
    assert_eq!(dep.current, "v0.2.0");
    assert_eq!(dep.digest.as_deref(), Some(old.as_str()));
    assert_eq!(dep.kind, patchula_words::DependencyKind::Production);
    assert!(dep.proposing().pin.needs_digest && !dep.proposing().pin.commit);
    let edited = |value: &str, digest: Option<&str>| {
        apply(&text, edits(dep, &text, value, digest).unwrap()).unwrap()
    };
    assert_eq!(
        edited("v0.3.0", Some(&new)),
        text.replace(&format!("v0.2.0@{old}"), &format!("v0.3.0@{new}"))
    );
    assert_eq!(edited("v0.2.0", Some(&new)), text.replace(&old, &new));
    let error = edits(dep, &text, "v0.3.0", None).unwrap_err();
    assert!(error.contains("cannot change a pinned"), "{error}");
    let commit = "a".repeat(40);
    assert!(edits(dep, &text, "v0.3.0", Some(&commit)).is_err());

    // The same optional capture taking no part leaves the tag unpinned.
    let bare = text.replace(&format!("@{old}"), "");
    let deps = extract(&pinned, &bare);
    assert_eq!(deps[0].digest, None);
    assert!(!deps[0].proposing().pin.needs_digest);
    assert_eq!(
        apply(&bare, edits(&deps[0], &bare, "v0.3.0", None).unwrap()).unwrap(),
        bare.replace("v0.2.0", "v0.3.0")
    );

    // A digest written before the tag is edited in its own place.
    let reversed = format!("digest: {old}\ntag: v0.2.0\nrepo: ghcr.io/acme/plugin\n");
    let config = image_extractor(
        r"digest: (?<digest>\S+)\ntag: (?<current>\S+)\nrepo: (?<dependency>\S+)",
        "oci",
    );
    let deps = extract(&config, &reversed);
    assert_eq!(
        apply(
            &reversed,
            edits(&deps[0], &reversed, "v0.3.0", Some(&new)).unwrap()
        )
        .unwrap(),
        format!("digest: {new}\ntag: v0.3.0\nrepo: ghcr.io/acme/plugin\n")
    );

    // A git tag's digest is its commit; its tag keeps any slash.
    let make = format!("TOOL := acme/tool@deploy/v1.2.0 # {}\n", "1".repeat(40));
    let config = image_extractor(
        r"(?<dependency>[\w-]+/[\w-]+)@(?<current>\S+) # (?<digest>[0-9a-f]{40})",
        "github-tags",
    );
    let deps = extract(&config, &make);
    assert!(deps[0].proposing().pin.commit && !deps[0].proposing().pin.comment);
    let next = "2".repeat(40);
    assert_eq!(
        apply(
            &make,
            edits(&deps[0], &make, "deploy/v1.3.0", Some(&next)).unwrap()
        )
        .unwrap(),
        format!("TOOL := acme/tool@deploy/v1.3.0 # {next}\n")
    );
    assert!(edits(&deps[0], &make, "deploy/v1.3.0", Some(&new)).is_err());

    // Only a source with digests takes one, and only its kind of digest.
    let npm = image_extractor(r"(?<dependency>\S+)@(?<current>\S+) (?<digest>\S+)", "npm");
    let error = Scanner::new(&npm)
        .unwrap()
        .extract(&read_files([(
            "values.yaml".into(),
            format!("lodash@4.0.0 {old}\n"),
        )]))
        .unwrap_err();
    assert!(error.contains("with digests"), "{error}");
    let loose = image_extractor(
        r"(?<dependency>\S+):(?<current>\S+)@(?<digest>\S+)",
        "docker",
    );
    let error = Scanner::new(&loose)
        .unwrap()
        .extract(&read_files([(
            "values.yaml".into(),
            "nginx:1.27@latest\n".into(),
        )]))
        .unwrap_err();
    assert!(error.contains("is no docker digest"), "{error}");
}
