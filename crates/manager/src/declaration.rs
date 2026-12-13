//! Stable declaration identities shared by extraction and dashboard actions.
use crate::{Dependency, hash};
use patchula_config::Registry;
use patchula_words::{Manager, Source};

impl Dependency {
    /// The declaration this dependency is, for identity keys and comparisons.
    pub fn declaration(&self) -> Declaration<'_> {
        Declaration {
            file: &self.file,
            manager: self.manager,
            name: &self.name,
            package: &self.package,
            source: Some(self.source),
            current: Some(self.current.as_str()),
            digest: self.digest.as_deref(),
            registry: self.registry.as_ref().map(Registry::recorded),
        }
    }
}
/// A dependency declaration's identity: the fields that say which declared
/// package a report entry or a change belongs to, borrowed from whichever
/// type holds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Declaration<'a> {
    pub file: &'a str,
    pub manager: Manager,
    pub name: &'a str,
    pub package: &'a str,
    /// The datasource the package is looked up in; `None` when a report
    /// entry carries no metadata.
    pub source: Option<Source>,
    /// The declared value; `None` when a report entry has none.
    pub current: Option<&'a str>,
    pub digest: Option<&'a str>,
    /// The registry the package is looked up in, when it is not the public one.
    pub registry: Option<&'a str>,
}
/// A report row can omit its source. Join on every other declaration field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeclarationMatch<'a>(Declaration<'a>);

impl<'a> Declaration<'a> {
    /// The declaration's key: the JSON of its fields, hashed. A missing
    /// source or registry serializes as `""`/absent, as the report and
    /// extracted recipes write it. The bytes are frozen: update identities
    /// hash them.
    pub fn key(&self) -> String {
        let mut parts = serde_json::json!([
            self.file,
            self.manager,
            self.name,
            self.package,
            self.source.map_or("", Source::as_str),
            self.current,
            self.digest,
        ]);
        if let Some(registry) = self.registry
            && let Some(parts) = parts.as_array_mut()
        {
            parts.push(registry.into());
        }
        hash(parts.to_string().as_bytes())
    }
    pub fn match_key(self) -> DeclarationMatch<'a> {
        DeclarationMatch(Self {
            source: None,
            ..self
        })
    }
}
