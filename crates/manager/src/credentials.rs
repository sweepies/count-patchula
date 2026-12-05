//! Credentials committed to the repository, refused as hygiene: a
//! repository must not carry its own registry credentials — they belong
//! in the operator's `registries` settings. It is not the safety boundary
//! for the shared `public` cache partition: a run reaches
//! `public` only when the extraction decided every file it reads is
//! public-only, so a credential a text scan would miss cannot smuggle a
//! private fetch there either way.
//!
//! The checks are the settings keys each tool documents for credentials,
//! plus a URL carrying a user and password in the fields that name a
//! registry, index or source URL, read from the parsed values so escapes
//! are decoded. Everything else — CI workflows, scripts, environment
//! values, git dependency URLs, checksums — is out of scope: no check
//! refuses a repository for what its tools never read as a credential.
//!
//! Everything returned names what was found, never the value.

/// Why `text` committed at `path` refuses the repository, if it does: the
/// kind of credential found, such as "a `_authToken` in .npmrc" or "a
/// password in a registry URL". Never the credential itself. Only a file
/// the taxonomy gives a `credential_scan` is checked, with the parser of
/// its format; an unparseable file is left to the tool.
pub fn committed_credentials(path: &str, text: &str) -> Option<String> {
    patchula_words::Manager::ALL
        .iter()
        .find_map(|manager| crate::roles::eco_roles(*manager, path).credential_scan)
        .and_then(|scan| scan.check(path, text))
}

/// The report reason for a file `committed_credentials` refused.
pub fn credential_reason(path: &str, kind: &str) -> String {
    format!(
        "{path} holds a credential in repository config ({kind}); move it to the operator's registries settings"
    )
}

/// The credential check a file's text gets, which the file-role taxonomy
/// assigns: `eco_roles` gives a file one exactly when it may hold a
/// committed credential, so `committed_credentials` cannot drift from the
/// taxonomy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CredentialScan {
    /// `.npmrc`: auth keys and registry URLs.
    Npmrc,
    /// `pnpm-workspace.yaml`: auth keys.
    PnpmWorkspace,
    /// `.yarnrc.yml`: auth keys and registry server URLs.
    Yarnrc,
    /// `bunfig.toml`: registry tokens and passwords, and registry URLs.
    Bunfig,
    /// `composer.json`: auth settings and repository URLs.
    Composer,
    /// `poetry.toml`: auth settings.
    Poetry,
    /// `pyproject.toml` or `uv.toml`: index URLs.
    Python,
    /// `pip.conf` or `pip.ini`: index URLs.
    Pip,
    /// `Gemfile`: source URLs.
    Gemfile,
    /// `nuget.config`: credentials and source URLs.
    Nuget,
    /// A Cargo configuration: registry tokens and index URLs.
    Cargo,
}

impl CredentialScan {
    /// Run the check on `text`; an unparseable file is left to the tool.
    fn check(self, path: &str, text: &str) -> Option<String> {
        match self {
            Self::Npmrc => npmrc(text),
            Self::PnpmWorkspace => pnpm_workspace(text),
            Self::Yarnrc => yarnrc(text),
            Self::Bunfig => bunfig(text),
            Self::Composer => composer(text),
            Self::Poetry => poetry(text),
            Self::Python => python(path, text),
            Self::Pip => pip_urls(text),
            Self::Gemfile => gemfile_urls(text),
            Self::Nuget => nuget(text),
            Self::Cargo => cargo(text),
        }
    }
}

/// Whether `url` carries a committed password: a userinfo whose password
/// is neither empty nor a `$VAR`, `${VAR}`, `${{ expression }}` or
/// `%VAR%` reference, which the environment or CI resolves at run time.
/// A user alone is not a secret (`https://user@bitbucket.org` names an
/// account, nothing more), and neither is an empty password.
fn passworded(url: &str) -> bool {
    let url = url.trim().trim_matches(['"', '\'']);
    let Some((userinfo, _)) = crate::public::url_authority(url).and_then(|a| a.rsplit_once('@'))
    else {
        return false;
    };
    userinfo
        .split(':')
        .nth(1)
        .is_some_and(|password| !password.is_empty() && !crate::public::placeholder(password))
}

/// Whether any of `urls` carries a committed password.
fn credentialed<'a>(urls: impl IntoIterator<Item = &'a str>) -> Option<String> {
    urls.into_iter()
        .any(passworded)
        .then(|| "a password in a registry URL".to_string())
}

/// `.npmrc` auth lines with a literal value (`//host/:_authToken=`,
/// `:_auth=`, `:_password=`) and `registry`/`@scope:registry` URLs with a
/// committed password. `${VAR}` references stay allowed: the value lives
/// in the environment, not the file. `username` and `email` are contact
/// details, not credentials, and an empty value sets nothing.
fn npmrc(text: &str) -> Option<String> {
    let mut url_password = false;
    for line in crate::npm::npmrc_lines(text) {
        match line {
            crate::npm::NpmrcLine::Setting { key, value } => {
                // The key npm reads is after the last ':', as in `//host/:_authToken`.
                let key = key
                    .rsplit(':')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                let value = value.trim().trim_matches(['"', '\'']);
                if matches!(key.as_str(), "_authtoken" | "_auth" | "_password")
                    && !value.is_empty()
                    && !value.contains("${")
                {
                    return Some(format!("an {key} credential in .npmrc"));
                }
            }
            crate::npm::NpmrcLine::Registry { value, .. } => {
                url_password |= passworded(value.trim().trim_matches(['"', '\'']));
            }
            _ => {}
        }
    }
    url_password.then(|| "a password in a registry URL".to_string())
}

/// `pnpm-workspace.yaml` auth keys, anywhere in the file, with the same
/// rules as `.npmrc`: literal values refuse, `${VAR}` references, empty
/// values and `username`/`email` stay allowed.
fn pnpm_workspace(text: &str) -> Option<String> {
    let mut pairs = Vec::new();
    yaml_pairs(text, &mut pairs)?;
    for (key, value) in pairs {
        let key = key.to_ascii_lowercase();
        let name = if key.ends_with("_authtoken") {
            "_authtoken"
        } else if key.ends_with("_auth") {
            "_auth"
        } else if key.ends_with("_password") {
            "_password"
        } else {
            continue;
        };
        if literal(&value) && value.as_str().is_none_or(|v| !v.is_empty()) {
            return Some(format!("a {name} credential in pnpm-workspace.yaml"));
        }
    }
    None
}

/// `npmAuthToken` or `npmAuthIdent` anywhere Yarn reads them (top level,
/// under `npmScopes` or `npmRegistries`), and `npmRegistryServer` URLs
/// carrying a committed password. `${VAR}` references stay allowed.
fn yarnrc(text: &str) -> Option<String> {
    let mut pairs = Vec::new();
    yaml_pairs(text, &mut pairs)?;
    if let Some(found) = pairs.iter().find_map(|(key, value)| {
        (matches!(key.as_str(), "npmAuthToken" | "npmAuthIdent") && literal(value))
            .then(|| format!("a {key} credential in .yarnrc.yml"))
    }) {
        return Some(found);
    }
    credentialed(
        pairs
            .iter()
            .filter(|(key, _)| key == "npmRegistryServer")
            .filter_map(|(_, value)| value.as_str()),
    )
}

/// A `bunfig.toml` registry's `token` or `password` with a literal value,
/// and registry URLs carrying a committed password. A `$VAR` reference,
/// which Bun reads from the environment, stays allowed, and so does an
/// empty value or a `username` alone.
fn bunfig(text: &str) -> Option<String> {
    let registries = crate::bunfig::registries(text).ok()?;
    for registry in registries.all() {
        for (key, value) in [("token", &registry.token), ("password", &registry.password)] {
            if value
                .as_deref()
                .is_some_and(|value| !value.is_empty() && !crate::public::placeholder(value))
            {
                return Some(format!("a registry {key} in bunfig.toml"));
            }
        }
    }
    credentialed(
        registries
            .all()
            .filter_map(|registry| registry.url.as_deref()),
    )
}

/// The auth settings Composer documents for `config` in `composer.json`
/// (refused when set to anything non-empty) and `repositories` URLs
/// carrying a committed password.
fn composer(text: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(text).ok()?;
    if let Some(config) = value.get("config")
        && let Some(found) = [
            "http-basic",
            "bearer",
            "github-oauth",
            "gitlab-oauth",
            "gitlab-token",
            "bitbucket-oauth",
            "forgejo-oauth",
            "forgejo-token",
            "gitea-oauth",
            "gitea-token",
        ]
        .iter()
        .find_map(|key| {
            let value = config.get(key)?;
            let empty = value.is_null()
                || value.as_str().is_some_and(str::is_empty)
                || value.as_object().is_some_and(|o| o.is_empty())
                || value.as_array().is_some_and(|a| a.is_empty());
            (!empty).then(|| format!("a Composer {key} credential"))
        })
    {
        return Some(found);
    }
    credentialed(
        crate::composer::repositories(&value)?
            .into_iter()
            .filter_map(|(_, entry)| entry.get("url").and_then(|url| url.as_str())),
    )
}

/// `http-basic` or `pypi-token` settings with literal values, as
/// `poetry config` writes them into `poetry.toml`.
fn poetry(text: &str) -> Option<String> {
    poetry_doc(&text.parse::<toml_edit::DocumentMut>().ok()?)
}

fn poetry_doc(document: &toml_edit::DocumentMut) -> Option<String> {
    fn valued(item: &toml_edit::Item) -> bool {
        if let Some(table) = item.as_table_like() {
            table.iter().any(|(_, value)| valued(value))
        } else if let Some(array) = item.as_array() {
            array
                .iter()
                .any(|value| value.as_str().is_some_and(|v| !v.is_empty()))
        } else {
            item.as_str().is_some_and(|value| !value.is_empty())
        }
    }
    ["http-basic", "pypi-token"].iter().find_map(|key| {
        document
            .get(key)
            .filter(|item| valued(item))
            .map(|_| format!("a Poetry {key} credential"))
    })
}

/// Poetry auth settings and index/source URLs in `pyproject.toml` or
/// `uv.toml`, parsed once.
fn python(path: &str, text: &str) -> Option<String> {
    let document = text.parse::<toml_edit::DocumentMut>().ok()?;
    if let Some(found) = poetry_doc(&document) {
        return Some(found);
    }
    let leaf = crate::roles::leaf(path);
    let mut urls: Vec<&str> = Vec::new();
    fn collect<'a>(urls: &mut Vec<&'a str>, item: Option<&'a toml_edit::Item>) {
        if let Some(value) = item.and_then(toml_edit::Item::as_str) {
            urls.push(value);
        } else if let Some(array) = item.and_then(toml_edit::Item::as_array) {
            urls.extend(array.iter().filter_map(toml_edit::Value::as_str));
        }
    }
    let uv = if leaf == "uv.toml" {
        Some(document.as_item())
    } else {
        document.get("tool").and_then(|tool| tool.get("uv"))
    };
    if let Some(uv) = uv {
        collect(&mut urls, uv.get("index-url"));
        collect(&mut urls, uv.get("extra-index-url"));
        collect(&mut urls, uv.get("find-links"));
        if let Some(index) = uv
            .get("index")
            .and_then(toml_edit::Item::as_array_of_tables)
        {
            for entry in index {
                collect(&mut urls, entry.get("url"));
            }
        }
        if let Some(pip) = uv.get("pip") {
            collect(&mut urls, pip.get("index-url"));
            collect(&mut urls, pip.get("extra-index-url"));
            collect(&mut urls, pip.get("find-links"));
        }
    }
    if leaf == "pyproject.toml"
        && let Some(sources) = document
            .get("tool")
            .and_then(|tool| tool.get("poetry"))
            .and_then(|poetry| poetry.get("source"))
    {
        if let Some(tables) = sources.as_array_of_tables() {
            for source in tables {
                collect(&mut urls, source.get("url"));
            }
        } else if let Some(array) = sources.as_array() {
            for source in array.iter().filter_map(toml_edit::Value::as_inline_table) {
                if let Some(value) = source.get("url") {
                    if let Some(s) = value.as_str() {
                        urls.push(s);
                    } else if let Some(arr) = value.as_array() {
                        urls.extend(arr.iter().filter_map(toml_edit::Value::as_str));
                    }
                }
            }
        }
    }
    credentialed(urls)
}

/// `index-url`, `extra-index-url` and `find-links` settings in
/// `pip.conf`/`pip.ini` carrying a committed password.
fn pip_urls(text: &str) -> Option<String> {
    credentialed(text.lines().filter_map(|line| {
        let line = line.trim();
        if line.starts_with(['#', ';']) {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        matches!(
            key.trim().to_ascii_lowercase().as_str(),
            "index-url" | "extra-index-url" | "find-links"
        )
        .then(|| value.trim())
    }))
}

/// `Gemfile` `source` lines carrying a committed password, read as
/// Bundler's DSL reads them so escapes never hide a value.
fn gemfile_urls(text: &str) -> Option<String> {
    let urls = crate::bundler::source_urls(text);
    credentialed(urls.iter().map(String::as_str))
}

/// A `nuget.config` with `packageSourceCredentials` `Password` or
/// `ClearTextPassword` entries, or `packageSources` URLs carrying a
/// committed password. `%VAR%` references stay allowed: the value lives in
/// the environment. Element and attribute names compare without case, as
/// NuGet reads them.
fn nuget(text: &str) -> Option<String> {
    let document = roxmltree::Document::parse(text).ok()?;
    fn named(node: roxmltree::Node<'_, '_>, name: &str) -> bool {
        node.is_element() && node.tag_name().name().eq_ignore_ascii_case(name)
    }
    fn attribute<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
        node.attributes()
            .find(|a| a.name().eq_ignore_ascii_case(name))
            .map(|a| a.value())
    }
    for credentials in document
        .descendants()
        .filter(|node| named(*node, "packageSourceCredentials"))
    {
        for add in credentials.descendants().filter(|node| named(*node, "add")) {
            let key = attribute(add, "key").unwrap_or_default();
            let literal = attribute(add, "value")
                .is_some_and(|value| !value.is_empty() && !value.starts_with('%'));
            let name = if key.eq_ignore_ascii_case("password") {
                "Password"
            } else if key.eq_ignore_ascii_case("cleartextpassword") {
                "ClearTextPassword"
            } else {
                continue;
            };
            if literal {
                return Some(format!("a NuGet {name} credential"));
            }
        }
    }
    credentialed(
        document
            .descendants()
            .filter(|node| named(*node, "packageSources"))
            .flat_map(|sources| sources.descendants())
            .filter(|node| named(*node, "add"))
            .filter_map(|add| attribute(add, "value")),
    )
}

/// A `token` under `[registry]` or `[registries.*]`, or an `index` URL
/// carrying a committed password, in `.cargo/config.toml` or `.cargo/config`.
fn cargo(text: &str) -> Option<String> {
    let document = text.parse::<toml_edit::DocumentMut>().ok()?;
    let token = |table: &dyn toml_edit::TableLike| {
        table
            .get("token")
            .and_then(toml_edit::Item::as_str)
            .is_some_and(|token| !token.is_empty())
    };
    let registry_token = document
        .get("registry")
        .and_then(toml_edit::Item::as_table_like)
        .is_some_and(token);
    let registries = document
        .get("registries")
        .and_then(toml_edit::Item::as_table_like);
    let registries_token = registries.is_some_and(|registries| {
        registries
            .iter()
            .any(|(_, registry)| registry.as_table_like().is_some_and(token))
    });
    if registry_token || registries_token {
        return Some("a Cargo registry token".to_string());
    }
    credentialed(
        registries?
            .iter()
            .filter_map(|(_, registry)| registry.get("index"))
            .filter_map(toml_edit::Item::as_str),
    )
}

/// Every key-value pair in a YAML document, recursively, or None when it
/// does not parse.
fn yaml_pairs(text: &str, pairs: &mut Vec<(String, serde_yaml_ng::Value)>) -> Option<()> {
    fn walk(value: &serde_yaml_ng::Value, pairs: &mut Vec<(String, serde_yaml_ng::Value)>) {
        match value {
            serde_yaml_ng::Value::Mapping(map) => {
                for (key, value) in map {
                    if let Some(key) = key.as_str() {
                        pairs.push((key.to_owned(), value.clone()));
                    }
                    walk(value, pairs);
                }
            }
            serde_yaml_ng::Value::Sequence(items) => items.iter().for_each(|v| walk(v, pairs)),
            _ => {}
        }
    }
    let document = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(text).ok()?;
    walk(&document, pairs);
    Some(())
}

/// A literal scalar value, which `${VAR}` references are not.
fn literal(value: &serde_yaml_ng::Value) -> bool {
    !matches!(
        value,
        serde_yaml_ng::Value::Null
            | serde_yaml_ng::Value::Mapping(_)
            | serde_yaml_ng::Value::Sequence(_)
    ) && !value.as_str().is_some_and(|v| v.contains("${"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roles::credential_scope;

    fn refused(path: &str, text: &str) -> Option<String> {
        committed_credentials(path, text)
    }

    /// The refusal a file in `credential_scope` with `text` produces.
    fn scoped_refusal(path: &str, text: &str) -> Option<String> {
        credential_scope(path)
            .then(|| committed_credentials(path, text))
            .flatten()
    }

    #[test]
    fn registry_url_fields_refuse_passwords_but_not_users() {
        // Credentials are built at runtime so the fixture scan finds
        // none written in the source.
        let pw = "p".to_owned() + "w";
        for (path, text, expect) in [
            (
                ".npmrc",
                format!("registry=https://ci:{pw}@npm.acme.dev/\n"),
                true,
            ),
            (".npmrc", "@acme:registry=https://npm.acme.dev/\n".into(), false),
            (
                ".npmrc",
                format!("@acme:registry=https://ci:{pw}@npm.acme.dev/\n"),
                true,
            ),
            (
                ".npmrc",
                "registry=https://ci:${TOKEN}@npm.acme.dev/\n".into(),
                false,
            ),
            (
                ".yarnrc.yml",
                format!("npmRegistryServer: \"https://ci:{pw}@npm.acme.dev/\"\n"),
                true,
            ),
            (
                ".yarnrc.yml",
                "npmRegistryServer: \"https://npm.acme.dev/\"\n".into(),
                false,
            ),
            (
                "composer.json",
                format!(
                    "{{\"repositories\":[{{\"type\":\"composer\",\"url\":\"https://ci:{pw}@packagist.acme.dev\"}}]}}"
                ),
                true,
            ),
            (
                "composer.json",
                r#"{"repositories":[{"type":"vcs","url":"https://ci@git.acme.dev/r"}]}"#.into(),
                false,
            ),
            (
                "nuget.config",
                format!("<configuration><packageSources><add key=\"feed\" value=\"https://ci:{pw}@nuget.acme.dev/v3/index.json\"/></packageSources></configuration>"),
                true,
            ),
            (
                "nuget.config",
                "<configuration><packageSources><add key=\"feed\" value=\"https://nuget.acme.dev/v3/index.json\"/></packageSources></configuration>".into(),
                false,
            ),
            (
                "pyproject.toml",
                format!("[[tool.poetry.source]]\nname = \"acme\"\nurl = \"https://ci:{pw}@pypi.acme.dev/simple\"\n"),
                true,
            ),
            (
                "pyproject.toml",
                "[tool.uv]\nindex-url = \"https://pypi.org/simple\"\n".into(),
                false,
            ),
            (
                "uv.toml",
                format!("index-url = \"https://ci:{pw}@pypi.acme.dev/simple\"\n"),
                true,
            ),
            (
                "pip.conf",
                format!("[global]\nindex-url = https://ci:{pw}@pypi.acme.dev/simple\n"),
                true,
            ),
            (
                "Gemfile",
                format!("source \"https://ci:{pw}@gems.acme.dev\"\ngem \"rails\"\n"),
                true,
            ),
            (
                "Gemfile",
                "source \"https://rubygems.org\"\ngem \"rails\"\n".into(),
                false,
            ),
            (
                ".cargo/config.toml",
                format!("[registries.acme]\nindex = \"sparse+https://ci:{pw}@index.acme.dev/\"\n"),
                true,
            ),
            (
                ".cargo/config.toml",
                "[registries.acme]\nindex = \"sparse+https://index.acme.dev/\"\n".into(),
                false,
            ),
            // An escaped password is still a password once parsed.
            (
                "composer.json",
                format!(
                    "{{\"repositories\":[{{\"type\":\"composer\",\"url\":\"https://ci:{}@packagist.acme.dev\"}}]}}",
                    "p%40".to_owned() + "ss"
                ),
                true,
            ),
        ] {
            assert_eq!(refused(path, &text).is_some(), expect, "{path}: {text:?}");
        }
    }

    #[test]
    fn non_registry_fields_are_never_refused() {
        // Test DSNs, user-only userinfo and CI files carry nothing a tool
        // reads as a registry credential; their passwords are built at
        // runtime so the fixture scan finds none written.
        let pass = "pa".to_owned() + "ss";
        for (path, text) in [
            (
                "package.json",
                format!(
                    "{{\"scripts\":{{\"test\":\"postgres://user:{pass}@localhost/db mocha\"}}}}"
                ),
            ),
            (
                "pyproject.toml",
                format!(
                    "[tool.pytest.ini_options]\nenv = [\"DATABASE_URL=postgres://user:{pass}@localhost/db\"]\n"
                ),
            ),
            (
                "composer.json",
                format!(
                    "{{\"scripts\":{{\"test\":\"postgres://user:{pass}@localhost/db phpunit\"}}}}"
                ),
            ),
            (".npmrc", "cache=https://user@bitbucket.org\n".into()),
            (
                "x/.github/workflows/ci.yml",
                format!("run: postgres://user:{pass}@localhost/db cargo test"),
            ),
        ] {
            assert_eq!(refused(path, &text), None, "{path}: {text:?}");
        }
        // And the scan is narrower still: none of these files is in scope.
        for path in [
            "package.json",
            ".github/workflows/ci.yml",
            ".forgejo/workflows/integration.yml",
            ".gitlab-ci.yml",
            "Dockerfile",
            "compose.yaml",
            "chart/values.yaml",
            "main.tf",
            "README.md",
            "requirements.txt",
            "docs/dev-requirements.in",
            ".bundle/config",
            "go.mod",
            "go.work",
            "mise.toml",
            ".mise.toml",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            "aube-lock.yaml",
            "npm-shrinkwrap.json",
            "Cargo.toml",
            "Cargo.lock",
            "Gemfile.lock",
            "composer.lock",
            "uv.lock",
            "poetry.lock",
            "Directory.Packages.props",
            "app/app.csproj",
        ] {
            assert!(!credential_scope(path), "{path} should be out of scope");
        }
    }

    #[test]
    fn npmrc_refuses_literal_auth_but_allows_env_references() {
        for (line, expect) in [
            ("//npm.acme.dev/:_authToken=t0ken", true),
            ("//npm.acme.dev/:_auth=e30=", true),
            ("//npm.acme.dev/:_password=pw", true),
            ("_authToken=t0ken", true),
            ("//npm.acme.dev/:_authToken=${NPM_TOKEN}", false),
            ("//npm.acme.dev/:_auth=${BASE64}", false),
            ("_password=${PW}", false),
            ("registry=https://npm.acme.dev/", false),
            ("@acme:registry=https://npm.acme.dev/scoped", false),
            ("always-auth=true", false),
            ("certfile=/run/cert.pem", false),
        ] {
            let file = format!("{line}\n");
            assert_eq!(refused(".npmrc", &file).is_some(), expect, "{line}");
            assert_eq!(refused("app/.npmrc", &file).is_some(), expect, "{line}");
        }
        // `username` and `email` beside an environment `_password` are
        // contact details, not credentials; empty values set nothing.
        for text in [
            "//npm.acme.dev/:username=ci\n//npm.acme.dev/:_password=${PW}\n",
            "username=ci\n_password=${PW}\n",
            "//npm.acme.dev/:email=ci@acme.dev\n//npm.acme.dev/:_password=${PW}\n",
            "username=ci\nemail=ci@acme.dev\n",
            "_authToken=\n",
            "_authToken=\"\"\n",
        ] {
            assert!(refused(".npmrc", text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn pnpm_workspace_refuses_auth_keys() {
        let cases = [
            ("_authToken: t0ken\n", true),
            ("registry:_auth: e30=\n", true),
            ("_authToken: ${NPM_TOKEN}\n", false),
            ("catalog:\n  zod: 3.23.8\n", false),
            ("username: ci\n_password: ${PW}\n", false),
            ("packages:\n  - app\n", false),
        ];
        for (text, expect) in cases {
            assert_eq!(
                refused("pnpm-workspace.yaml", text).is_some(),
                expect,
                "{text:?}"
            );
        }
    }

    #[test]
    fn yarnrc_refuses_literal_auth_at_any_depth() {
        let cases = [
            ("npmAuthToken: t0ken\n", true),
            ("npmAuthIdent: ci:pw\n", true),
            ("npmAuthToken: \"${NPM_TOKEN}\"\n", false),
            ("npmScopes:\n  acme:\n    npmAuthToken: t0ken\n", true),
            (
                "npmRegistries:\n  https://npm.acme.dev:\n    npmAuthIdent: ci:pw\n",
                true,
            ),
            ("npmRegistryServer: https://npm.acme.dev\n", false),
            (
                "npmAuthToken: \"${NPM_TOKEN}\"\nnpmScopes:\n  acme:\n    npmRegistryServer: https://npm.acme.dev\n",
                false,
            ),
        ];
        for (text, expect) in cases {
            assert_eq!(refused(".yarnrc.yml", text).is_some(), expect, "{text:?}");
        }
    }

    /// A committed `bunfig.toml` token or password refuses, in the default
    /// registry or a scope, as does a password in a registry URL; Bun's
    /// `$VAR` references and a user alone do not.
    #[test]
    fn bunfig_refuses_literal_tokens_and_passwords() {
        let pw = "p".to_owned() + "w";
        let cases = [
            (
                "[install]\nregistry = { url = \"https://npm.acme.dev/\", token = \"t0ken\" }\n".to_owned(),
                true,
            ),
            (
                "[install.scopes]\nacme = { url = \"https://npm.acme.dev/\", username = \"ci\", password = \"secr3t\" }\n".into(),
                true,
            ),
            (format!("[install.scopes]\n\"@acme\" = \"https://ci:{pw}@npm.acme.dev/\"\n"), true),
            (format!("[install]\nregistry = \"https://:{pw}@npm.acme.dev/\"\n"), true),
            (
                "[install]\nregistry = { url = \"https://npm.acme.dev/\", token = \"$NPM_TOKEN\" }\n".into(),
                false,
            ),
            (
                "[install.scopes]\nacme = { url = \"https://npm.acme.dev/\", username = \"ci\", password = \"${NPM_PASS}\" }\n".into(),
                false,
            ),
            ("[install]\nregistry = \"https://ci@npm.acme.dev/\"\n".into(), false),
            ("[install]\nregistry = \"https://npm.acme.dev/\"\n".into(), false),
        ];
        for (text, expect) in cases {
            assert_eq!(refused("bunfig.toml", &text).is_some(), expect, "{text:?}");
            assert_eq!(
                refused("app/bunfig.toml", &text).is_some(),
                expect,
                "{text:?}"
            );
        }
    }

    #[test]
    fn composer_json_refuses_config_auth() {
        let cases = [
            (
                r#"{"config":{"http-basic":{"npm.acme.dev":{"username":"ci","password":"pw"}}}}"#,
                true,
            ),
            (r#"{"config":{"bearer":{"npm.acme.dev":"t0ken"}}}"#, true),
            (
                r#"{"config":{"github-oauth":{"github.com":"t0ken"}}}"#,
                true,
            ),
            (
                r#"{"config":{"gitlab-oauth":{"gitlab.com":"t0ken"}}}"#,
                true,
            ),
            (
                r#"{"config":{"gitlab-token":{"gitlab.com":"t0ken"}}}"#,
                true,
            ),
            (
                r#"{"config":{"forgejo-token":{"forgejo.acme.dev":"t0ken"}}}"#,
                true,
            ),
            (
                r#"{"config":{"bitbucket-oauth":{"bitbucket.org":{"consumer-key":"k","consumer-secret":"s"}}}}"#,
                true,
            ),
            (r#"{"config":{"http-basic":{}}}"#, false),
            (r#"{"config":{"http-basic":""}}"#, false),
            (
                r#"{"repositories":[{"type":"composer","url":"https://packagist.acme.dev"}]}"#,
                false,
            ),
        ];
        for (text, expect) in cases {
            assert_eq!(refused("composer.json", text).is_some(), expect, "{text}");
        }
    }

    #[test]
    fn nuget_config_refuses_literal_source_credentials() {
        let cases = [
            (
                "<configuration><packageSourceCredentials><feed><add key=\"Username\" value=\"ci\"/><add key=\"ClearTextPassword\" value=\"pw\"/></feed></packageSourceCredentials></configuration>",
                true,
            ),
            (
                "<configuration><packageSourceCredentials><feed><add key=\"Password\" value=\"pw\"/></feed></packageSourceCredentials></configuration>",
                true,
            ),
            // An environment reference resolves at run time.
            (
                "<configuration><packageSourceCredentials><feed><add key=\"Username\" value=\"ci\"/><add key=\"Password\" value=\"%NUGET_PASSWORD%\"/></feed></packageSourceCredentials></configuration>",
                false,
            ),
            (
                "<configuration><packageSourceCredentials><feed><add key=\"Username\" value=\"ci\"/></feed></packageSourceCredentials></configuration>",
                false,
            ),
            (
                "<configuration><packageSources><add key=\"feed\" value=\"https://nuget.acme.dev/v3/index.json\"/></packageSources></configuration>",
                false,
            ),
            ("not xml at all", false),
        ];
        for (text, expect) in cases {
            for path in ["nuget.config", "NuGet.Config", "app/NUGET.CONFIG"] {
                assert_eq!(refused(path, text).is_some(), expect, "{path}: {text}");
            }
        }
    }

    #[test]
    fn poetry_and_pyproject_refuse_http_basic_and_pypi_token() {
        let cases = [
            (
                "[http-basic.acme]\nusername = \"ci\"\npassword = \"pw\"\n",
                true,
            ),
            ("[pypi-token]\npypi = \"t0ken\"\n", true),
            ("[http-basic]\n", false),
            ("[virtualenvs]\ncreate = true\n", false),
            ("not toml [[[", false),
        ];
        for (text, expect) in cases {
            for path in ["poetry.toml", "pyproject.toml"] {
                assert_eq!(refused(path, text).is_some(), expect, "{path}: {text:?}");
            }
        }
    }

    #[test]
    fn cargo_config_refuses_registry_tokens() {
        let cases = [
            ("[registry]\ntoken = \"t0ken\"\n", true),
            (
                "[registries.acme]\nindex = \"sparse+https://index.acme.dev/\"\ntoken = \"t0ken\"\n",
                true,
            ),
            (
                "[registries.acme]\nindex = \"sparse+https://index.acme.dev/\"\n",
                false,
            ),
            (
                "[registries.acme]\ncredential-provider = \"cargo:token\"\n",
                false,
            ),
        ];
        for (text, expect) in cases {
            for path in [
                ".cargo/config.toml",
                ".cargo/config",
                "app/.cargo/config.toml",
            ] {
                assert_eq!(refused(path, text).is_some(), expect, "{path}: {text:?}");
            }
        }
    }

    #[test]
    fn checksum_files_are_never_scanned() {
        let text = format!(
            "module https://ci:{}@proxy.acme.dev/x h1:abc=\n",
            "p".to_owned() + "w"
        );
        for path in [
            "go.sum",
            "go.work.sum",
            ".terraform.lock.hcl",
            "packages.lock.json",
        ] {
            assert!(refused(path, &text).is_none(), "{path}");
        }
    }

    /// The repository scan checks only the settings files whose keys a
    /// tool or lookup reads as credentials.
    #[test]
    fn only_credential_settings_are_scanned() {
        let url = format!(
            "https://{}:{}@registry.acme.test/x",
            "ci",
            "s3".to_owned() + "cret"
        );
        for path in [
            ".npmrc",
            ".yarnrc.yml",
            "bunfig.toml",
            "pnpm-workspace.yaml",
            "pyproject.toml",
            "uv.toml",
            "poetry.toml",
            "pip.conf",
            "app/pip.ini",
            "composer.json",
            "nuget.config",
            "NuGet.Config",
            "Gemfile",
            ".cargo/config.toml",
        ] {
            assert!(credential_scope(path), "{path} should be in scope");
        }
        // A credentialed URL in a field that names a registry refuses.
        assert!(scoped_refusal(".npmrc", &format!("registry={url}\n")).is_some());
        // The same URL in a non-registry field does not.
        assert_eq!(
            scoped_refusal(
                "composer.json",
                &format!("{{\"scripts\":{{\"t\":\"{url}\"}}}}")
            ),
            None
        );
    }
}
