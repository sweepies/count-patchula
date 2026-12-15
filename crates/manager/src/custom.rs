use crate::*;
use patchula_config::Extractor;
use regex::Captures;
fn template(text: &str, captures: &Captures<'_>) -> Result<String, String> {
    let mut out = String::new();
    let mut remaining = text;
    while let Some(start) = remaining.find('{') {
        out.push_str(&remaining[..start]);
        let end = remaining[start + 1..]
            .find('}')
            .ok_or("unclosed template")?
            + start
            + 1;
        let name = &remaining[start + 1..end];
        out.push_str(
            captures
                .name(name)
                .ok_or_else(|| format!("unmatched template capture {name}"))?
                .as_str(),
        );
        remaining = &remaining[end + 1..];
    }
    out.push_str(remaining);
    Ok(out)
}
pub(super) fn extract(
    path: &str,
    text: &Lines<'_>,
    extractors: &[Extractor],
    npmrcs: &BTreeMap<&str, npm::Npmrc>,
) -> Result<Vec<Dependency>, String> {
    let mut out = Vec::new();
    for extractor in extractors {
        if !extractor.paths.matches(path) {
            continue;
        }
        for regex in &extractor.patterns {
            for captures in regex.captures_iter(text) {
                let current = captures.name("current").ok_or("missing current capture")?;
                let source = serde_json::from_value(serde_json::Value::String(template(
                    &extractor.source,
                    &captures,
                )?))
                .map_err(|e| e.to_string())?;
                let scheme = serde_json::from_value(serde_json::Value::String(template(
                    &extractor.scheme,
                    &captures,
                )?))
                .map_err(|e| e.to_string())?;
                let package = template(&extractor.package, &captures)?;
                // A `digest` capture that takes part pins the dependency:
                // the tag and its digest move together. An empty one takes
                // no part.
                let digest = captures.name("digest").filter(|d| !d.is_empty());
                let form = match digest {
                    Some(digest) => {
                        let Some(kind) = patchula_config::captured_digest(source) else {
                            return Err(format!(
                                "a `digest` capture needs a datasource with digests, not {source}"
                            ));
                        };
                        if !crate::edit::captured_digest(kind, digest.as_str()) {
                            return Err(format!(
                                "the `digest` capture {:?} is no {} digest",
                                digest.as_str(),
                                source
                            ));
                        }
                        if digest.start() < current.end() && current.start() < digest.end() {
                            return Err("the `digest` capture overlaps `current`".into());
                        }
                        EditForm::Captured {
                            digest: digest.range(),
                        }
                    }
                    None => EditForm::Scalar(Syntax::Text),
                };
                out.push(Dependency {
                    cooldown: None,
                    manager: Manager::Regex,
                    file: path.into(),
                    location: Location::new(text, current.start(), current.end(), String::new()),
                    form,
                    name: template(&extractor.dependency, &captures)?,
                    package: package.clone(),
                    kind: DependencyKind::Production,
                    current: current.as_str().into(),
                    resolved: None,
                    digest: digest.map(|d| d.as_str().into()),
                    source,
                    scheme,
                    extract: extractor.extract.as_ref().map(|r| r.as_str().to_owned()),
                    lockfiles: Vec::new(),
                    subpath: None,
                    // An optional capture that did not take part, or is empty,
                    // means the source's public registry — an explicit public
                    // answer the `.npmrc` fallback must not override. A value
                    // the Count cannot read from is kept as written, so that
                    // one lookup fails instead of reading the public package
                    // of the name. Without a template, npm packages follow
                    // `.npmrc`.
                    registry: match &extractor.registry {
                        Some(registry) => match template(registry, &captures) {
                            Ok(raw) if raw.is_empty() => None,
                            Ok(raw) if source == Source::Npm => npm::extracted_registry(&raw),
                            Ok(raw) if source == Source::Pypi => pypi::named(&raw).registry(),
                            Ok(raw) => Some(Registry::Named(
                                registry_url(&raw).unwrap_or_else(|| patchula_mise::redacted(&raw)),
                            )),
                            Err(error) if error.starts_with("unmatched template capture") => None,
                            Err(error) => return Err(error),
                        },
                        None if source == Source::Npm => {
                            npm::named_for(path, &package, npmrcs).registry()
                        }
                        None => None,
                    },
                });
            }
        }
    }
    Ok(out)
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        // Only a captured digest has a place to be written.
        let captured = matches!(dep.form, EditForm::Captured { .. });
        let commit = captured
            && patchula_config::captured_digest(dep.source)
                == Some(patchula_config::CapturedDigest::Commit);
        Proposing {
            // The tag is written as the registry names it, so the digest
            // read for it is the digest of what the file holds.
            written: if captured {
                Written::Tag
            } else {
                Written::Range
            },
            pin: Pin {
                commit,
                needs_digest: captured,
                ..Proposing::BASE.pin
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, config: &Config, path: &str) -> bool {
        config.extractors.iter().any(|e| e.paths.matches(path))
    }
    fn prepare<'a>(
        &self,
        scanner: &'a Scanner,
        _files: &'a Files,
        shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        let extractors: &[Extractor] = &scanner.config.extractors;
        let npmrcs = &shared.npmrcs;
        Ok(Prepared {
            also: None,
            extract: Some(Box::new(move |path, text, out| {
                // A bad extractor fails the whole extraction, as before.
                let dependencies = extract(path, text, extractors, npmrcs)?;
                out.dependencies.extend(dependencies);
                Ok(())
            })),
            finish: None,
        })
    }
}
