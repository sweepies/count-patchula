//! Pkl packages as the `pkl` source names them: the package URI without
//! its scheme and version. Pkl fetches the metadata of
//! `package://<host>/<path>@<version>` from `https://<host>/<path>@<version>`
//! and lists a package's versions nowhere, so the Count reads them from the
//! GitHub releases that publish the package. Three forms name that
//! repository and its tag spelling themselves:
//!
//! - `pkg.pkl-lang.org/<project>/<name>`: `apple/<project>`, tags
//!   `<name>@%version%`
//! - `pkg.pkl-lang.org/github.com/<owner>/<repo>/<name>`: `<owner>/<repo>`,
//!   tags `<name>@%version%`
//! - `github.com/<owner>/<repo>/releases/download/<tag>/<name>`, the tag
//!   with its version written `%version%`: `<owner>/<repo>`, tags spelled
//!   like `<tag>`
//!
//! Any other `<host>/<path>` is a package too. Its repository and tags are
//! the release its metadata's `packageZipUrl` downloads from
//! ([`PklPackage::released`]), and the engine checks each version on the
//! host before it counts.
//!
//! The `pkl` manager writes these names and the datasource, the engine and
//! release notes read them, so all of them share this one reading.

/// Where a GitHub release URI's package name writes its tag's version. A
/// tag may not hold `%` (a percent-encoded tag never matches GitHub's own),
/// so no tag holds it, and it means nothing to Markdown, HTML, globs or
/// regular expressions, so a package name renders and selects as written.
pub const VERSION_PLACEHOLDER: &str = "%version%";

/// A semantic version as Pkl requires a package's version to be, read
/// with the parser the `semver` scheme compares versions with.
pub fn pkl_semver(version: &str) -> bool {
    semver::Version::parse(version).is_ok()
}

/// A Pkl package name, path segment or release tag: letters, digits and
/// `._+@-`, never `.` or `..`. Anything else, escapes and percent-encoding
/// included, is not read, so names reach URLs, branch names, reports and PR
/// bodies as plain text.
pub fn pkl_segment(part: &str) -> bool {
    !part.is_empty()
        && !matches!(part, "." | "..")
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+@-".contains(&b))
}

/// A GitHub owner or repository name.
pub fn github_segment(part: &str) -> bool {
    !part.is_empty()
        && !matches!(part, "." | "..")
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// A package URI's host as the Count reads it: a DNS name, optionally with
/// a port. User information, IPv6 literals and anything escaped are not
/// read.
pub fn pkl_authority(authority: &str) -> bool {
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    host.len() <= 253
        && host.split('.').all(label)
        && port.is_none_or(|port| {
            !port.starts_with('0') && port.len() <= 5 && port.parse::<u16>().is_ok()
        })
}

/// The path, without `https://`, that Pkl fetches `package`'s metadata at
/// `version` from: a release URI's tag gets the version in place of
/// `%version%`, and the version follows an `@`.
pub fn pkl_uri_path(package: &str, version: &str) -> String {
    format!(
        "{}@{version}",
        package.replacen(VERSION_PLACEHOLDER, version, 1)
    )
}

/// The name of a lookup that starts from a declared version,
/// `<package>@<version>`: a package on a host the Count reads only through
/// its metadata, or a URI that pins a checksum. Each version newer than the
/// declared one counts only once the host serves its metadata, which gives
/// its checksum.
pub fn pkl_pinned_name(package: &str, version: &str) -> String {
    format!("{package}@{version}")
}

/// The package and version a [`pkl_pinned_name`] names, or `None` for a
/// plain package name. A package name never ends in a segment with an `@`,
/// so the two cannot be mistaken for each other.
pub fn pkl_pinned(name: &str) -> Option<(&str, &str)> {
    let (package, version) = name.rsplit_once('@')?;
    (!version.contains('/') && pkl_semver(version) && pkl_package(package))
        .then_some((package, version))
}

/// Whether `package` is a package name the `pkl` source reads: one of the
/// three forms [`PklPackage::parse`] reads, or `<host>/<path>`, plain
/// segments ending in a name without `@`.
pub fn pkl_package(package: &str) -> bool {
    PklPackage::parse(package).is_some() || generic(package)
}

/// `<host>/<segment>/…/<name>`: plain segments, the last without `@`.
fn generic(package: &str) -> bool {
    let Some((authority, path)) = package.split_once('/') else {
        return false;
    };
    pkl_authority(authority)
        && path.split('/').all(pkl_segment)
        && path
            .rsplit('/')
            .next()
            .is_some_and(|name| !name.contains('@'))
}

/// The text before and after the one copy of `version` in `tag`, when it
/// holds exactly one. Every start counts, overlapping ones included:
/// `1.1.1.1.1` holds `1.1.1` three times, and no single one is the version.
pub fn tag_affixes<'a>(tag: &'a str, version: &str) -> Option<(&'a str, &'a str)> {
    let mut found = tag
        .char_indices()
        .filter(|(at, _)| tag[*at..].starts_with(version))
        .map(|(at, _)| at);
    let (Some(at), None) = (found.next(), found.next()) else {
        return None;
    };
    Some((&tag[..at], &tag[at + version.len()..]))
}

/// The release stream a Pkl package is published as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PklPackage {
    /// The GitHub repository, `owner/repo`.
    pub repository: String,
    /// The text before the version in each release tag.
    pub prefix: String,
    /// The text after the version in each release tag.
    pub suffix: String,
}

impl PklPackage {
    /// The stream `package` names, or `None` for a name that is not one of
    /// the three forms.
    pub fn parse(package: &str) -> Option<Self> {
        let parts: Vec<&str> = package.split('/').collect();
        let name_ok = parts
            .last()
            .is_some_and(|name| pkl_segment(name) && !name.contains('@'));
        if !name_ok {
            return None;
        }
        match parts.as_slice() {
            ["pkg.pkl-lang.org", "github.com", owner, repo, name] => {
                Self::stream(owner, repo, &format!("{name}@"), "")
            }
            // `github.com` names the hosted form, which needs an owner and a
            // repository; it is no Apple project.
            ["pkg.pkl-lang.org", project, name] if *project != "github.com" => {
                Self::stream("apple", project, &format!("{name}@"), "")
            }
            ["github.com", owner, repo, "releases", "download", tag, _] => {
                let (prefix, suffix) = tag.split_once(VERSION_PLACEHOLDER)?;
                Self::stream(owner, repo, prefix, suffix)
            }
            _ => None,
        }
    }
    /// The stream a package's metadata at `version` points to: its
    /// `packageZipUrl` downloads a GitHub release asset,
    /// `https://github.com/<owner>/<repo>/releases/download/<tag>/<file>`,
    /// whose tag holds `version` exactly once. Pkl publishes packages this
    /// way, and hosts list no versions, so this is the only listing a
    /// package on another host has.
    pub fn released(zip_url: &str, version: &str) -> Option<Self> {
        let rest = zip_url.strip_prefix("https://github.com/")?;
        let parts: Vec<&str> = rest.split('/').collect();
        let [owner, repo, "releases", "download", tag, file] = parts.as_slice() else {
            return None;
        };
        if file.is_empty() {
            return None;
        }
        let tag = decoded(tag)?;
        let (prefix, suffix) = tag_affixes(&tag, version)?;
        Self::stream(owner, repo, prefix, suffix)
    }
    fn stream(owner: &str, repo: &str, prefix: &str, suffix: &str) -> Option<Self> {
        let affix = |part: &str| part.is_empty() || pkl_segment(part);
        (github_segment(owner) && github_segment(repo) && affix(prefix) && affix(suffix)).then(
            || Self {
                repository: format!("{owner}/{repo}"),
                prefix: prefix.to_owned(),
                suffix: suffix.to_owned(),
            },
        )
    }
    /// The version `tag` releases, when it is one of this package's tags.
    pub fn version<'a>(&self, tag: &'a str) -> Option<&'a str> {
        tag.strip_prefix(self.prefix.as_str())?
            .strip_suffix(self.suffix.as_str())
            .filter(|version| pkl_semver(version))
    }
}

/// A URL path segment with its percent-escapes decoded, when they decode
/// to UTF-8: GitHub writes a tag's `@` or `+` either way.
fn decoded(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = segment.get(at + 1..at + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_form_names_its_repository_and_tags() {
        let pantry = PklPackage::parse("pkg.pkl-lang.org/pkl-pantry/pkl.toml").unwrap();
        assert_eq!(pantry.repository, "apple/pkl-pantry");
        assert_eq!(pantry.version("pkl.toml@1.0.3"), Some("1.0.3"));
        assert_eq!(pantry.version("pkl.toml.contrib@1.0.3"), None);
        assert_eq!(pantry.version("k8s@1.0.3"), None);
        let hosted = PklPackage::parse("pkg.pkl-lang.org/github.com/jdx/hk/hk").unwrap();
        assert_eq!(hosted.repository, "jdx/hk");
        assert_eq!(hosted.version("hk@2.0.0-rc.1"), Some("2.0.0-rc.1"));
        let release =
            PklPackage::parse("github.com/jdx/hk/releases/download/v%version%-final/hk").unwrap();
        assert_eq!(release.repository, "jdx/hk");
        assert_eq!(release.version("v2.11.1-final"), Some("2.11.1"));
        assert_eq!(release.version("v2.11.1"), None);
        assert_eq!(release.version("v2.11-final"), None);
        // Versions are read as the semver scheme reads them.
        assert_eq!(release.version("v1.0.0-01-final"), None);
        assert_eq!(release.version("v99999999999999999999.0.0-final"), None);
    }

    #[test]
    fn other_names_are_not_streams() {
        for package in [
            "jdx/hk",
            "github.com/jdx/hk/releases/download/v2.9.0/hk",
            "github.com/jdx/hk/releases/download/%version%%version%/hk",
            "github.com/jdx/hk/releases/download/v%version%%2B/hk",
            "pkg.pkl-lang.org/pkl-pantry/..",
            "pkg.pkl-lang.org/pkl-pantry/a|b",
            "pkg.pkl-lang.org/pkl-pantry/a\nb",
            "pkg.pkl-lang.org/pkl-pantry/a\u{1b}[31m",
            "github.com/jdx/hk/releases/download/v%version%/",
            "github.com/../hk/releases/download/v%version%/hk",
            "pkg.pkl-lang.org/pkl-pantry",
            "pkg.pkl-lang.org/github.com/foo",
            "pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0",
            "example.com/a/b",
        ] {
            assert_eq!(PklPackage::parse(package), None, "{package}");
        }
    }

    /// Any host's plain path is a package; a release URI's tag spelling is
    /// one only in its own form.
    #[test]
    fn packages_on_any_host_are_read() {
        for package in [
            "example.com/a/b",
            "pkl.example.com:8443/team/lib",
            "GitHub.com/a/b/releases/download/v1.0.0/b",
            "github.com/a/b/archive/b",
            "pkg.pkl-lang.org/github.com/foo",
            "pkg.pkl-lang.org/pkl-pantry/pkl.toml",
            "github.com/jdx/hk/releases/download/v%version%/hk",
        ] {
            assert!(pkl_package(package), "{package}");
        }
        for package in [
            "example.com",
            "example.com/",
            "example.com/a/",
            "example.com/a//b",
            "example.com/a/b@1.0.0",
            "example.com/a%40b/c",
            "example.com/a/../b",
            "user@example.com/a",
            "example.com:0/a",
            "example.com:080/a",
            "example.com:65536/a",
            "-example.com/a",
            "exa_mple.com/a",
            "[::1]/a",
            "example.com/a?b",
            "example.com/a\nb",
        ] {
            assert!(!pkl_package(package), "{package}");
        }
    }

    #[test]
    fn a_pinned_name_reads_back_and_never_reads_as_a_package() {
        for (package, version) in [
            ("example.com/a/b", "1.2.3"),
            ("github.com/jdx/hk/releases/download/v%version%/hk", "2.9.0"),
            (
                "github.com/apple/pkl-pantry/releases/download/pkl.toml@%version%/pkl.toml",
                "1.0.0-rc.1+build",
            ),
        ] {
            let name = pkl_pinned_name(package, version);
            assert_eq!(pkl_pinned(&name), Some((package, version)), "{name}");
            assert!(!pkl_package(&name), "{name}");
            assert_eq!(pkl_pinned(package), None, "{package}");
        }
        assert_eq!(pkl_pinned("example.com/a/b@1.0"), None);
        assert_eq!(
            pkl_uri_path("github.com/jdx/hk/releases/download/v%version%/hk", "2.9.0"),
            "github.com/jdx/hk/releases/download/v2.9.0/hk@2.9.0"
        );
        assert_eq!(
            pkl_uri_path("example.com/a/b", "1.2.3"),
            "example.com/a/b@1.2.3"
        );
    }

    /// A metadata document's `packageZipUrl` names the stream when it is a
    /// GitHub release asset whose tag holds the version once.
    #[test]
    fn a_release_asset_names_its_stream() {
        let pantry = PklPackage::released(
            "https://github.com/apple/pkl-pantry/releases/download/pkl.toml@1.0.0/pkl.toml@1.0.0.zip",
            "1.0.0",
        )
        .unwrap();
        assert_eq!(
            pantry,
            PklPackage::parse("pkg.pkl-lang.org/pkl-pantry/pkl.toml").unwrap()
        );
        let encoded = PklPackage::released(
            "https://github.com/a/b/releases/download/lib%401.2.3/lib.zip",
            "1.2.3",
        )
        .unwrap();
        assert_eq!(encoded.version("lib@1.3.0"), Some("1.3.0"));
        let hk = PklPackage::released(
            "https://github.com/jdx/hk/releases/download/v1.20.0/hk@1.20.0.zip",
            "1.20.0",
        )
        .unwrap();
        assert_eq!(
            (hk.repository.as_str(), hk.prefix.as_str()),
            ("jdx/hk", "v")
        );
        for (url, version) in [
            (
                "https://example.com/a/b/releases/download/v1.0.0/x.zip",
                "1.0.0",
            ),
            (
                "http://github.com/a/b/releases/download/v1.0.0/x.zip",
                "1.0.0",
            ),
            (
                "https://github.com/a/b/releases/download/latest/x.zip",
                "1.0.0",
            ),
            (
                "https://github.com/a/b/releases/download/1.0.0-1.0.0/x.zip",
                "1.0.0",
            ),
            ("https://github.com/a/b/releases/download/v1.0.0/", "1.0.0"),
            ("https://github.com/a/b/archive/v1.0.0/x.zip", "1.0.0"),
            (
                "https://github.com/a/b/releases/download/v1.0.0%2/x.zip",
                "1.0.0",
            ),
            (
                "https://github.com/a/b/releases/download/v1.0.0%7C/x.zip",
                "1.0.0",
            ),
            (
                "https://github.com/../b/releases/download/v1.0.0/x.zip",
                "1.0.0",
            ),
        ] {
            assert_eq!(PklPackage::released(url, version), None, "{url}");
        }
    }

    #[test]
    fn a_tag_holds_the_version_once_or_not_at_all() {
        assert_eq!(tag_affixes("v1.2.3-final", "1.2.3"), Some(("v", "-final")));
        assert_eq!(tag_affixes("1.1.1.1.1", "1.1.1"), None);
        assert_eq!(tag_affixes("latest", "1.0.0"), None);
    }
}
