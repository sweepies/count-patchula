//! Bun's `bunfig.toml`: the registries its `[install]` table sets, read the
//! way Bun reads them. The lookups, the credential scan and the lockfile
//! runner's sanitised copy all read a file through [`registries`], so they
//! agree on what it sets.
//!
//! The reader is strict. A file that is not TOML, an `[install]` key Bun
//! does not read, or a registry in a form Bun does not take is an error, and
//! every caller fails closed on it: the lookups it could steer fail, and the
//! lockfile runner refuses to run Bun.

use std::collections::BTreeMap;

/// The `[install]` keys Bun reads, from its bunfig parser. Only `registry`
/// and `scopes` say where packages come from; any other key may be a
/// setting a later Bun reads for that, so it makes the file unreadable.
const INSTALL_KEYS: &[&str] = &[
    "auto",
    "ca",
    "cache",
    "cafile",
    "concurrentScripts",
    "dev",
    "dryRun",
    "exact",
    "frozenLockfile",
    "globalBinDir",
    "globalDir",
    "globalStore",
    "hoist",
    "hoistPattern",
    "ignoreScripts",
    "linkWorkspacePackages",
    "linker",
    "lockfile",
    "logLevel",
    "minimumReleaseAge",
    "minimumReleaseAgeExcludes",
    "offline",
    "optional",
    "peer",
    "prefer",
    "production",
    "publicHoistPattern",
    "registry",
    "saveTextLockfile",
    "scopes",
    "security",
];

/// The keys of a registry table: the URL and the credentials Bun sends to
/// it.
const REGISTRY_KEYS: &[&str] = &["url", "token", "username", "password"];

/// One registry a `bunfig.toml` sets: a URL string, or a table of a `url`
/// and the credentials Bun sends with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Registry {
    /// The URL as written. `None` for a default registry table with no
    /// `url`, which Bun takes as npm's public registry.
    pub url: Option<String>,
    pub token: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// The registries a `bunfig.toml` sets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Registries {
    /// `install.registry`.
    pub default: Option<Registry>,
    /// `install.scopes`, by scope with its `@`. Bun takes a key with or
    /// without the `@` as the same scope; the later one wins.
    pub scopes: BTreeMap<String, Registry>,
}

impl Registries {
    /// Every registry the file sets.
    pub fn all(&self) -> impl Iterator<Item = &Registry> {
        self.default.iter().chain(self.scopes.values())
    }
}

/// The registries `text`, a `bunfig.toml`, sets, or why the Count cannot
/// tell.
pub fn registries(text: &str) -> Result<Registries, String> {
    let document = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| "it is not valid TOML".to_owned())?;
    let mut out = Registries::default();
    let Some(install) = document.get("install") else {
        return Ok(out);
    };
    let install = install.as_table_like().ok_or("`install` is not a table")?;
    if let Some((key, _)) = install.iter().find(|(key, _)| !INSTALL_KEYS.contains(key)) {
        return Err(format!(
            "`install.{key}` is a setting the Count does not know"
        ));
    }
    if let Some(registry) = install.get("registry") {
        out.default = Some(entry("install.registry", registry)?);
    }
    if let Some(scopes) = install.get("scopes") {
        let scopes = scopes
            .as_table_like()
            .ok_or("`install.scopes` is not a table")?;
        for (key, value) in scopes.iter() {
            // Bun skips an empty scope name.
            let name = key.strip_prefix('@').unwrap_or(key);
            if key.is_empty() {
                continue;
            }
            let label = format!("install.scopes.{key}");
            let registry = entry(&label, value)?;
            if registry.url.is_none() {
                return Err(format!("`{label}` names no `url`"));
            }
            out.scopes.insert(format!("@{name}"), registry);
        }
    }
    Ok(out)
}

/// One registry value at `label`: a string URL, or a table of
/// [`REGISTRY_KEYS`] whose values are strings.
fn entry(label: &str, item: &toml_edit::Item) -> Result<Registry, String> {
    if let Some(url) = item.as_str() {
        return Ok(Registry {
            url: Some(url.to_owned()),
            ..Registry::default()
        });
    }
    let table = item
        .as_table_like()
        .ok_or_else(|| format!("`{label}` is neither a URL nor a table"))?;
    let mut registry = Registry::default();
    for (key, value) in table.iter() {
        let field = match key {
            "url" => &mut registry.url,
            "token" => &mut registry.token,
            "username" => &mut registry.username,
            "password" => &mut registry.password,
            _ => {
                return Err(format!(
                    "`{label}.{key}` is a key the Count does not know; a registry takes {}",
                    REGISTRY_KEYS.join(", ")
                ));
            }
        };
        *field = Some(
            value
                .as_str()
                .ok_or_else(|| format!("`{label}.{key}` is not a string"))?
                .to_owned(),
        );
    }
    Ok(registry)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both of Bun's forms, scope keys with and without the `@`, and the
    /// settings that move no package left alone.
    #[test]
    fn reads_bun_registry_forms() {
        let read = registries(
            "telemetry = false\n[install]\nexact = true\nregistry = { url = \"https://npm.acme.dev/\", token = \"$NPM_TOKEN\" }\n[install.scopes]\nacme = \"https://acme.dev/npm/\"\n\"@corp\" = { url = \"https://corp.dev/\", username = \"ci\", password = \"$PASS\" }\n[test]\nroot = \"src\"\n",
        )
        .unwrap();
        assert_eq!(
            read.default,
            Some(Registry {
                url: Some("https://npm.acme.dev/".into()),
                token: Some("$NPM_TOKEN".into()),
                ..Registry::default()
            })
        );
        assert_eq!(
            read.scopes["@acme"].url.as_deref(),
            Some("https://acme.dev/npm/")
        );
        assert_eq!(read.scopes["@corp"].password.as_deref(), Some("$PASS"));
        assert_eq!(
            registries("[test]\nroot = \"src\"\n"),
            Ok(Registries::default())
        );
        // A token without a URL is for Bun's default registry, npm's.
        assert_eq!(
            registries("[install.registry]\ntoken = \"$NPM_TOKEN\"\n")
                .unwrap()
                .default
                .unwrap()
                .url,
            None
        );
    }

    /// Anything Bun could read differently is an error, never a guess.
    #[test]
    fn rejects_what_it_cannot_read() {
        for text in [
            "[install\n",
            "install = \"https://npm.acme.dev\"\n",
            "[install]\nregistries = \"https://npm.acme.dev\"\n",
            "[install]\nregistry = 1\n",
            "[install]\nregistry = { url = \"https://npm.acme.dev\", mirror = \"x\" }\n",
            "[install]\nregistry = { url = 1 }\n",
            "[install]\nscopes = \"https://npm.acme.dev\"\n",
            "[install.scopes]\nacme = { token = \"$T\" }\n",
            "[install.scopes]\nacme = [\"https://npm.acme.dev\"]\n",
        ] {
            assert!(registries(text).is_err(), "{text:?}");
        }
    }
}
