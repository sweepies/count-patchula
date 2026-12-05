//! The identity of a package as the Count looks it up.
use patchula_words::Source;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A package where the Count looks it up: its source, the registry it comes
/// from when that is not the source's public one, and its name there.
///
/// Everything that identifies a package (lookups, caches, keys, advisories,
/// release notes) takes this type, so none can leave the registry out. Two
/// packages with one name from different registries are different packages.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PackageId {
    pub source: Source,
    /// The registry the package comes from, when it is not the source's
    /// public one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<Registry>,
    pub name: String,
}

/// Where a package is looked up when that is not its source's public
/// registry, in the form it is recorded: the registry the repository names,
/// or the set of registries it could come from when the Count cannot choose.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Registry {
    /// The registry the repository names: an https URL standing in for the
    /// source's public registry, a [`COMPOSER`] or [`MERGED`] list of them,
    /// or a value the Count cannot read from, which the Count's own readers
    /// record in brackets (without secrets). The lookup decides which it is
    /// and fails for anything it cannot request.
    Named(String),
    /// Any of these registries, which the Count does not choose between.
    Ambiguous {
        /// The recorded form: `ambiguous: ` and the indexes joined by `, `.
        recorded: String,
        /// The registries the package could come from, as recorded.
        indexes: Vec<String>,
    },
    /// Maven repositories in the order the build tries them: the first that
    /// lists the package answers. An entry that is not an https URL is one
    /// the Count cannot request, kept as written (without secrets), and a
    /// lookup that reaches it fails.
    Repositories {
        /// The recorded form: `repositories: ` and the URLs joined by `, `.
        recorded: String,
        /// The repositories, in order, as recorded.
        urls: Vec<String>,
    },
}

/// Whether a package of `source` can be looked up in a registry the
/// repository names: npm and PyPI registries, Composer repositories, NuGet v3
/// feeds, RubyGems sources and Terraform registries. Any other source takes
/// no registry, and a lookup that names one fails.
pub fn takes_registry(source: Source) -> bool {
    matches!(
        source,
        Source::Npm
            | Source::Pypi
            | Source::Packagist
            | Source::Nuget
            | Source::Rubygems
            | Source::Terraform
    )
}

/// How a package several registries could serve records them when its tool
/// takes every version any of them lists: `merged: ` and the registries
/// joined by `, `. A registry that fails fails the lookup; one that does not
/// have the package (404 or 410) adds nothing. A version two of them list
/// is the earlier one's.
pub const MERGED: &str = "merged: ";

/// How a Composer package records the repositories Composer would ask for
/// it, in Composer's order: `composer: ` and the entries joined by `, `. Each
/// entry is a Composer repository's URL, followed by ` (not canonical)` when
/// Composer goes on to later repositories after it, or a bracketed note for
/// a repository the Count cannot read, which fails the lookup when it is
/// reached.
pub const COMPOSER: &str = "composer: ";
/// The mark after a non-canonical repository in a [`COMPOSER`] list.
pub const NOT_CANONICAL: &str = " (not canonical)";

/// Whether `name` matches a Composer package pattern, where `*` stands for
/// any text and case does not count.
pub fn composer_pattern(pattern: &str, name: &str) -> bool {
    wildcard(&pattern.to_ascii_lowercase(), &name.to_ascii_lowercase())
}

/// Whether `text` matches `pattern`, where each `*` stands for any text,
/// none included, and everything else stands for itself.
pub fn wildcard(pattern: &str, text: &str) -> bool {
    let mut pieces = pattern.split('*');
    let first = pieces.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let pieces: Vec<&str> = pieces.collect();
    let Some((last, middle)) = pieces.split_last() else {
        return rest.is_empty();
    };
    for piece in middle {
        match rest.find(piece) {
            Some(at) => rest = &rest[at + piece.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

/// How a package that could come from several registries records its
/// registry: its lookup fails rather than guess, since the public one may be
/// someone else's.
const AMBIGUOUS: &str = "ambiguous: ";
/// How a package looked up in an ordered list of Maven repositories records
/// its registry.
const REPOSITORIES: &str = "repositories: ";

impl Registry {
    /// The registry of a package that could come from any of `indexes`.
    pub fn ambiguous(indexes: &[String]) -> Self {
        Self::Ambiguous {
            recorded: format!("{AMBIGUOUS}{}", indexes.join(", ")),
            indexes: indexes.to_vec(),
        }
    }
    /// The registry of a package looked up in `urls`, in order. A `, ` in
    /// an entry, which only a value the Count cannot request holds, becomes
    /// `,` so the recorded form reads back to the same entries.
    pub fn repositories(urls: &[String]) -> Self {
        let urls: Vec<String> = urls.iter().map(|url| url.replace(", ", ",")).collect();
        Self::Repositories {
            recorded: format!("{REPOSITORIES}{}", urls.join(", ")),
            urls,
        }
    }
    /// The string the registry is recorded as, which is also how it
    /// serializes: the named registry as written, `ambiguous: …` or
    /// `repositories: …`.
    pub fn recorded(&self) -> &str {
        match self {
            Self::Named(value) => value,
            Self::Ambiguous { recorded, .. } | Self::Repositories { recorded, .. } => recorded,
        }
    }
    /// The registries an ambiguous package could come from, or the
    /// repositories an ordered lookup tries.
    pub fn indexes(&self) -> Option<&[String]> {
        match self {
            Self::Ambiguous { indexes, .. } => Some(indexes),
            Self::Repositories { urls, .. } => Some(urls),
            Self::Named(_) => None,
        }
    }
    /// The registry a recorded string names: `ambiguous: …` indexes,
    /// `repositories: …` in order, or the named registry as written.
    pub fn from_recorded(value: &str) -> Self {
        let split = |rest: &str| rest.split(", ").map(str::to_owned).collect();
        if let Some(rest) = value.strip_prefix(AMBIGUOUS) {
            return Self::Ambiguous {
                recorded: value.to_owned(),
                indexes: split(rest),
            };
        }
        if let Some(rest) = value.strip_prefix(REPOSITORIES) {
            return Self::Repositories {
                recorded: value.to_owned(),
                urls: split(rest),
            };
        }
        Self::Named(value.to_owned())
    }
}

impl PartialOrd for Registry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
/// Registries order by their recorded string, so changes, PR rows and
/// markers sort by the text they record. Values that record the same text
/// are then told apart by their kind and indexes (none for a named
/// registry), so ordering agrees with equality and ordered collections
/// never merge distinct registries.
impl Ord for Registry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let kind = |registry: &Self| match registry {
            Self::Named(_) => 0,
            Self::Ambiguous { .. } => 1,
            Self::Repositories { .. } => 2,
        };
        self.recorded()
            .cmp(other.recorded())
            .then_with(|| kind(self).cmp(&kind(other)))
            .then_with(|| self.indexes().cmp(&other.indexes()))
    }
}
impl From<&str> for Registry {
    fn from(value: &str) -> Self {
        Self::from_recorded(value)
    }
}
impl From<String> for Registry {
    fn from(value: String) -> Self {
        Self::from_recorded(&value)
    }
}
impl std::str::FromStr for Registry {
    type Err = std::convert::Infallible;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_recorded(value))
    }
}

impl Serialize for Registry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.recorded())
    }
}
impl<'de> Deserialize<'de> for Registry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::from_recorded(&String::deserialize(deserializer)?))
    }
}

/// `registry|name`, the package encoding `split_package` reads: a package
/// qualified by the registry URL or repository it comes from.
pub fn join_package(registry: &str, name: &str) -> String {
    format!("{registry}|{name}")
}

/// `package` split at its last `|` into the registry or repository it comes
/// from and the name there. No package name contains `|`, so the last one
/// is the separator; `None` is an unqualified package.
pub fn split_package(package: &str) -> Option<(&str, &str)> {
    package.rsplit_once('|')
}

/// Maven Central.
pub const MAVEN_CENTRAL: &str = "https://repo.maven.apache.org/maven2";
/// Google's Maven repository.
pub const GOOGLE_MAVEN: &str = "https://dl.google.com/dl/android/maven2";

/// The repository a Maven package without a list of repositories is looked
/// up in: the one its name carries (`repository|group:artifact`), Google's
/// for Android groups, and Maven Central otherwise.
pub fn maven_default(package: &str) -> &str {
    if let Some((repository, _)) = split_package(package) {
        return repository;
    }
    let group = package.split_once(':').map_or(package, |(group, _)| group);
    if ["androidx.", "com.android.", "com.google.android."]
        .iter()
        .any(|p| group.starts_with(p))
    {
        GOOGLE_MAVEN
    } else {
        MAVEN_CENTRAL
    }
}

impl PackageId {
    pub fn new(source: Source, registry: Option<Registry>, name: impl Into<String>) -> Self {
        Self {
            source,
            registry,
            name: name.into(),
        }
    }
    /// A package on its source's public registry.
    pub fn public(source: Source, name: impl Into<String>) -> Self {
        Self::new(source, None, name)
    }
    /// Whether anything about this package may be read by its name alone from
    /// public services: advisories, release notes, the public registry. A
    /// package from its own registry is not the public package of its name,
    /// which may be someone else's.
    pub fn is_public(&self) -> bool {
        self.registry.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `from_recorded` reads `ambiguous: …` back into its indexes and keeps
    /// anything else as the named registry, as written.
    #[test]
    fn recorded_registries_read_back() {
        for (recorded, expected) in [
            (
                "ambiguous: https://a.dev/, https://b.dev/",
                Registry::Ambiguous {
                    recorded: "ambiguous: https://a.dev/, https://b.dev/".into(),
                    indexes: vec!["https://a.dev/".into(), "https://b.dev/".into()],
                },
            ),
            (
                "HTTPS://NPM.ACME.DEV/simple",
                Registry::Named("HTTPS://NPM.ACME.DEV/simple".into()),
            ),
            (
                "https://$REGISTRY/",
                Registry::Named("https://$REGISTRY/".into()),
            ),
            ("not a url", Registry::Named("not a url".into())),
            (
                "repositories: https://a.dev/m2, https://repo.maven.apache.org/maven2",
                Registry::Repositories {
                    recorded:
                        "repositories: https://a.dev/m2, https://repo.maven.apache.org/maven2"
                            .into(),
                    urls: vec![
                        "https://a.dev/m2".into(),
                        "https://repo.maven.apache.org/maven2".into(),
                    ],
                },
            ),
        ] {
            assert_eq!(Registry::from_recorded(recorded), expected, "{recorded}");
        }
    }

    #[test]
    fn indexes_and_conversions_read_a_registry_back() {
        let ambiguous =
            Registry::ambiguous(&["https://a.dev/".to_owned(), "https://b.dev/".to_owned()]);
        assert_eq!(
            ambiguous.indexes(),
            Some(["https://a.dev/".to_owned(), "https://b.dev/".to_owned()].as_slice())
        );
        assert_eq!(Registry::Named("https://a.dev/".into()).indexes(), None);
        // `From<String>` and `FromStr` read recorded bytes like `from_recorded`.
        assert_eq!(
            Registry::from("https://a.dev/".to_owned()),
            Registry::Named("https://a.dev/".into())
        );
        assert_eq!(
            "ambiguous: https://a.dev/".parse::<Registry>().unwrap(),
            Registry::ambiguous(&["https://a.dev/".to_owned()])
        );
    }

    /// An ordered list reads back to the same entries, an entry holding
    /// `, ` included.
    #[test]
    fn repositories_read_back_in_order() {
        let urls = [
            "https://b.dev/m2".to_owned(),
            "${env.REPO, X}".to_owned(),
            "https://a.dev/m2".to_owned(),
        ];
        let registry = Registry::repositories(&urls);
        let read = Registry::from_recorded(registry.recorded());
        assert_eq!(read, registry);
        assert_eq!(
            read.indexes(),
            Some(
                [
                    "https://b.dev/m2".to_owned(),
                    "${env.REPO,X}".to_owned(),
                    "https://a.dev/m2".to_owned()
                ]
                .as_slice()
            )
        );
    }

    #[test]
    fn equal_recorded_text_is_told_apart_by_indexes() {
        use std::cmp::Ordering;
        let ambiguous = Registry::ambiguous(&["https://a.dev/".to_owned()]);
        // Same recorded text: the indexes decide.
        let named = Registry::Named(ambiguous.recorded().to_owned());
        assert_eq!(named.cmp(&ambiguous), Ordering::Less);
        let same = Registry::ambiguous(&["https://a.dev/".to_owned()]);
        assert_eq!(ambiguous.cmp(&same), Ordering::Equal);
    }

    #[test]
    fn patterns_match_as_composer_matches_them() {
        for (pattern, name, matches) in [
            ("acme/*", "acme/ui", true),
            ("acme/*", "ACME/UI", true),
            ("acme/*", "acmecorp/ui", false),
            ("*/ui", "acme/ui", true),
            ("acme/ui", "acme/ui", true),
            ("acme/ui", "acme/uikit", false),
            ("a*e/*-bundle", "acme/x-bundle", true),
            ("a*e/*-bundle", "acme/x-bundles", false),
        ] {
            assert_eq!(composer_pattern(pattern, name), matches, "{pattern} {name}");
        }
    }
}
