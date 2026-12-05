//! A `PklProject` read without evaluating it. A project is a Pkl module
//! the repository wrote, and `pkl project resolve` evaluates it, so the
//! Count reads the dependencies it declares from pklr's tokens instead,
//! and only in the one form whose meaning needs no evaluation:
//!
//! ```pkl
//! amends "pkl:Project"
//!
//! dependencies {
//!   ["name"] {
//!     uri = "package://host/path@1.2.3"
//!     checksums { sha256 = "<64 hex digits>" }
//!   }
//!   ["local"] = import("../other/PklProject")
//! }
//! ```
//!
//! Every name, URI and checksum is a string literal. Anything else that
//! touches `dependencies` (a computed value, a spread, a generator, an
//! annotation, a modifier, a second definition) or a module that amends
//! another module, which could set dependencies of its own, makes the
//! project unreadable: [`pkl_project`] says why, and no dependency is read
//! from it. pklr's parser checks the module as a whole, so a top-level
//! `dependencies` the token walk did not see cannot hide.
//!
//! [`render_pkl_project`] writes the project back from what was read, so
//! `pkl project resolve` can run on a module the Count wrote.
use std::ops::Range;

/// What a `PklProject` declares, as far as resolving its dependencies goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PklProject {
    /// The dependencies in the order the project writes them.
    pub dependencies: Vec<PklProjectDependency>,
}

/// One entry of a project's `dependencies`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PklProjectDependency {
    /// The name the project gives it, `["name"]`.
    pub name: String,
    /// The byte offset of the name's string literal.
    pub at: usize,
    pub source: PklProjectSource,
}

/// Where a project dependency comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PklProjectSource {
    /// A package: `uri`, and the SHA-256 its `checksums` block pins.
    Remote {
        uri: PklString,
        sha256: Option<PklString>,
    },
    /// Another project, `import("<path>")`.
    Local { path: String },
}

/// A string literal: what it reads as, and the byte range of its contents
/// in the module when they are written exactly as they read (one line, no
/// escapes), so an edit can replace them in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PklString {
    pub value: String,
    pub at: usize,
    pub range: Option<Range<usize>>,
}

const AMENDS: &str = "PklProject does not amend \"pkl:Project\" itself, so the module it amends may declare dependencies the Count cannot read without evaluating it";
const FORM: &str = "PklProject declares `dependencies` in a form the Count does not read without evaluating it; only `[\"name\"] { uri = \"…\" }` entries, with an optional `checksums { sha256 = \"…\" }`, and `[\"name\"] = import(\"…\")` written as plain strings are read";

/// The project `text` declares, or why it cannot be read without
/// evaluating it.
pub fn pkl_project(text: &str) -> Result<PklProject, String> {
    use pklr::lexer::TokenKind;
    let invalid = |e: pklr::Error| {
        let at = match &e {
            pklr::Error::Lex { span, .. } | pklr::Error::Parse { span, .. } => Some(span.offset()),
            _ => None,
        };
        match at.and_then(|at| text.get(..at)) {
            Some(before) => format!(
                "PklProject is not valid Pkl at line {}",
                before.matches('\n').count() + 1
            ),
            None => "PklProject is not valid Pkl".to_owned(),
        }
    };
    let tokens = pklr::lexer::lex(text).map_err(invalid)?;
    let module = pklr::parser::parse(&tokens).map_err(invalid)?;
    if module.amends.as_deref() != Some("pkl:Project") || module.extends.is_some() {
        return Err(AMENDS.into());
    }
    let defined: Vec<_> = module
        .body
        .iter()
        .filter_map(|entry| match entry {
            pklr::parser::Entry::Property(property) if &*property.name == "dependencies" => {
                Some(property)
            }
            _ => None,
        })
        .collect();
    let property = match defined.as_slice() {
        [] => return Ok(PklProject::default()),
        [property] => property,
        _ => return Err(FORM.into()),
    };
    let Some(body) = property
        .body
        .as_ref()
        .filter(|_| property.value.is_none() && property.modifiers.is_empty())
        .filter(|_| property.annotations.is_empty() && property.type_ann.is_none())
    else {
        return Err(FORM.into());
    };
    // Semicolons separate members anywhere, and doc comments attach to
    // them; neither changes what a member reads as.
    let tokens: Vec<_> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Semicolon | TokenKind::DocComment))
        .collect();
    // The member is a top-level `dependencies` followed by `{`. Any such
    // token outside a member's own position would be an expression that
    // amends a value called `dependencies`, so the member is the only one
    // when there is exactly one.
    let mut depth = 0usize;
    let mut candidates = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        match &token.kind {
            TokenKind::LBrace | TokenKind::LParen | TokenKind::LBracket => depth += 1,
            // `[[`, closed by two `]`.
            TokenKind::LPred => depth += 2,
            TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket => {
                depth = depth.saturating_sub(1);
            }
            TokenKind::Ident(name)
                if depth == 0
                    && name == "dependencies"
                    && tokens
                        .get(i + 1)
                        .is_some_and(|t| t.kind == TokenKind::LBrace)
                    && !i.checked_sub(1).is_some_and(|before| {
                        matches!(tokens[before].kind, TokenKind::Dot | TokenKind::QuestionDot)
                    }) =>
            {
                candidates.push(i + 1);
            }
            _ => {}
        }
    }
    let [open] = candidates.as_slice() else {
        return Err(FORM.into());
    };
    let mut walk = Walk {
        text,
        tokens: &tokens,
        at: *open,
    };
    let dependencies = walk.block().ok_or(FORM)?;
    let mut names: Vec<&str> = dependencies.iter().map(|d| d.name.as_str()).collect();
    names.sort_unstable();
    // Pkl refuses a name defined twice, and one holding `/`; pklr's own
    // parse must agree on how many entries the block holds.
    if names.windows(2).any(|pair| pair[0] == pair[1])
        || names.iter().any(|name| name.contains('/'))
        || dependencies.len() != body.len()
    {
        return Err(FORM.into());
    }
    Ok(PklProject { dependencies })
}

/// A cursor over the tokens of a `dependencies` block; every method
/// answers `None` for anything outside the grammar.
struct Walk<'a> {
    text: &'a str,
    tokens: &'a [&'a pklr::lexer::Token],
    at: usize,
}

impl Walk<'_> {
    fn next(&mut self) -> Option<&pklr::lexer::TokenKind> {
        let token = self.tokens.get(self.at)?;
        self.at += 1;
        Some(&token.kind)
    }
    fn peek(&self) -> Option<&pklr::lexer::TokenKind> {
        self.tokens.get(self.at).map(|t| &t.kind)
    }
    fn expect(&mut self, kind: &pklr::lexer::TokenKind) -> Option<()> {
        (self.next()? == kind).then_some(())
    }
    fn ident(&mut self) -> Option<&str> {
        match self.next()? {
            pklr::lexer::TokenKind::Ident(name) => Some(name),
            _ => None,
        }
    }
    fn string(&mut self) -> Option<PklString> {
        let token = self.tokens.get(self.at)?;
        let pklr::lexer::TokenKind::StringLit(value) = &token.kind else {
            return None;
        };
        self.at += 1;
        Some(PklString {
            value: value.clone(),
            at: token.offset,
            range: crate::imports::contents(self.text, token.offset..token.end, value),
        })
    }
    /// `{ entry* }`
    fn block(&mut self) -> Option<Vec<PklProjectDependency>> {
        use pklr::lexer::TokenKind;
        self.expect(&TokenKind::LBrace)?;
        let mut out = Vec::new();
        loop {
            if self.peek()? == &TokenKind::RBrace {
                self.at += 1;
                return Some(out);
            }
            out.push(self.entry()?);
        }
    }
    /// `["name"] { fields }` or `["name"] = import("path")`
    fn entry(&mut self) -> Option<PklProjectDependency> {
        use pklr::lexer::TokenKind;
        self.expect(&TokenKind::LBracket)?;
        let name = self.string()?;
        self.expect(&TokenKind::RBracket)?;
        let source = match self.next()? {
            TokenKind::LBrace => self.fields()?,
            TokenKind::Equals => {
                self.expect(&TokenKind::KwImport)?;
                self.expect(&TokenKind::LParen)?;
                let path = self.string()?.value;
                self.expect(&TokenKind::RParen)?;
                PklProjectSource::Local { path }
            }
            _ => return None,
        };
        Some(PklProjectDependency {
            name: name.value,
            at: name.at,
            source,
        })
    }
    /// `uri = "…"` and `checksums { sha256 = "…" }`, each at most once, then
    /// `}`.
    fn fields(&mut self) -> Option<PklProjectSource> {
        use pklr::lexer::TokenKind;
        let mut uri = None;
        let mut sha256 = None;
        loop {
            if self.peek()? == &TokenKind::RBrace {
                self.at += 1;
                return Some(PklProjectSource::Remote { uri: uri?, sha256 });
            }
            match self.ident()? {
                "uri" if uri.is_none() => {
                    self.expect(&TokenKind::Equals)?;
                    uri = Some(self.string()?);
                }
                "checksums" if sha256.is_none() => {
                    self.expect(&TokenKind::LBrace)?;
                    if self.ident()? != "sha256" {
                        return None;
                    }
                    self.expect(&TokenKind::Equals)?;
                    sha256 = Some(self.string()?);
                    self.expect(&TokenKind::RBrace)?;
                }
                _ => return None,
            }
        }
    }
}

/// A `PklProject` that declares exactly `dependencies`: each name with its
/// package URI and the SHA-256 its `checksums` block pins, in order.
pub fn render_pkl_project<'a>(
    dependencies: impl IntoIterator<Item = (&'a str, &'a str, Option<&'a str>)>,
) -> String {
    let mut out = String::from("amends \"pkl:Project\"\n\ndependencies {\n");
    for (name, uri, sha256) in dependencies {
        out.push_str(&format!(
            "  [{}] {{\n    uri = {}\n",
            pkl_literal(name),
            pkl_literal(uri)
        ));
        if let Some(sha256) = sha256 {
            out.push_str(&format!(
                "    checksums {{\n      sha256 = {}\n    }}\n",
                pkl_literal(sha256)
            ));
        }
        out.push_str("  }\n");
    }
    out.push_str("}\n");
    out
}

/// `value` as a Pkl string literal that reads back as exactly `value`:
/// every backslash (which would start an escape or an interpolation),
/// quote and control character escaped.
pub fn pkl_literal(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(project: &PklProject) -> Vec<(&str, &str, Option<&str>)> {
        project
            .dependencies
            .iter()
            .filter_map(|d| match &d.source {
                PklProjectSource::Remote { uri, sha256 } => Some((
                    d.name.as_str(),
                    uri.value.as_str(),
                    sha256.as_ref().map(|s| s.value.as_str()),
                )),
                PklProjectSource::Local { .. } => None,
            })
            .collect()
    }

    const HEX: &str = "ab5ec52c453bda3db3b4cb7302a8700ddb4565febc532d5173c0b97e317785d1";

    #[test]
    fn literal_dependencies_are_read_with_their_spans() {
        let text = format!(
            "/// The project.\namends \"pkl:Project\"\n\npackage {{ name = \"x\" }}\n\ndependencies {{\n  // TOML.\n  [\"toml\"] {{ uri = \"package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0\" }}\n  [\"k8s\"] {{\n    uri = #\"package://pkg.pkl-lang.org/pkl-k8s/k8s@1.0.1\"#; checksums {{ sha256 = \"{HEX}\" }}\n  }}\n  [\"lib\"] = import(\"../lib/PklProject\")\n}}\n// dependencies {{ [\"x\"] = 1 }}\n"
        );
        let project = pkl_project(&text).unwrap();
        assert_eq!(
            remote(&project),
            [
                (
                    "toml",
                    "package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0",
                    None
                ),
                (
                    "k8s",
                    "package://pkg.pkl-lang.org/pkl-k8s/k8s@1.0.1",
                    Some(HEX)
                ),
            ]
        );
        assert_eq!(
            project.dependencies[2].source,
            PklProjectSource::Local {
                path: "../lib/PklProject".into()
            }
        );
        for dep in &project.dependencies {
            if let PklProjectSource::Remote { uri, sha256 } = &dep.source {
                let range = uri.range.clone().unwrap();
                assert_eq!(&text[range], uri.value);
                if let Some(sha256) = sha256 {
                    assert_eq!(&text[sha256.range.clone().unwrap()], HEX);
                }
            }
        }
    }

    #[test]
    fn a_project_without_dependencies_reads_as_none() {
        for text in [
            "amends \"pkl:Project\"\n",
            "amends \"pkl:Project\"\npackage { name = \"x\"; version = \"1.0.0\" }\n",
            "amends \"pkl:Project\"\ndependencies {}\n",
        ] {
            assert_eq!(pkl_project(text).unwrap().dependencies, [], "{text}");
        }
    }

    /// Escapes are read for their value, but leave no span to edit.
    #[test]
    fn an_escaped_uri_reads_without_a_span() {
        let text = "amends \"pkl:Project\"\ndependencies { [\"a\"] { uri = \"package://example.com/a\\u{40}1.0.0\" } }\n";
        let project = pkl_project(text).unwrap();
        let PklProjectSource::Remote { uri, .. } = &project.dependencies[0].source else {
            panic!()
        };
        assert_eq!(uri.value, "package://example.com/a@1.0.0");
        assert_eq!(uri.range, None);
    }

    #[test]
    fn anything_that_needs_evaluating_is_unreadable() {
        let uri = "\"package://example.com/a@1.0.0\"";
        for text in [
            format!("amends \"../base/PklProject\"\ndependencies {{ [\"a\"] {{ uri = {uri} }} }}\n"),
            format!("dependencies {{ [\"a\"] {{ uri = {uri} }} }}\n"),
            format!("extends \"pkl:Project\"\ndependencies {{ [\"a\"] {{ uri = {uri} }} }}\n"),
            "amends \"pkl:Project\"\nlocal base = \"package://example.com/a\"\ndependencies { [\"a\"] { uri = \"\\(base)@1.0.0\" } }\n".to_string(),
            "amends \"pkl:Project\"\nlocal v = \"1.0.0\"\ndependencies { [\"a\"] { uri = \"package://example.com/a@\" + v } }\n".to_string(),
            format!("amends \"pkl:Project\"\ndependencies = new Mapping {{ [\"a\"] {{ uri = {uri} }} }}\n"),
            format!("amends \"pkl:Project\"\ndependencies {{ [\"a\"] = new {{ uri = {uri} }} }}\n"),
            format!("amends \"pkl:Project\"\ndependencies {{ for (n in List(\"a\")) {{ [n] {{ uri = {uri} }} }} }}\n"),
            format!("amends \"pkl:Project\"\ndependencies {{ when (true) {{ [\"a\"] {{ uri = {uri} }} }} }}\n"),
            "amends \"pkl:Project\"\nimport \"other.pkl\"\ndependencies { ...other.deps }\n".to_string(),
            format!("amends \"pkl:Project\"\nlocal n = \"a\"\ndependencies {{ [n] {{ uri = {uri} }} }}\n"),
            format!("amends \"pkl:Project\"\ndependencies {{ [\"a\"] {{ uri = {uri}; uri = {uri} }} }}\n"),
            format!("amends \"pkl:Project\"\ndependencies {{ [\"a\"] {{ uri = {uri} }}; [\"a\"] {{ uri = {uri} }} }}\n"),
            format!("amends \"pkl:Project\"\ndependencies {{ [\"a/b\"] {{ uri = {uri} }} }}\n"),
            format!("amends \"pkl:Project\"\ndependencies {{ [\"a\"] {{ uri = {uri}; checksums {{ sha256 = sum() }} }} }}\n"),
            format!("amends \"pkl:Project\"\ndependencies {{ [\"a\"] {{ uri = {uri}; extra = 1 }} }}\n"),
            "amends \"pkl:Project\"\ndependencies { [\"a\"] = import(\"../x/PklProject\").dependencies[\"b\"] }\n".to_string(),
            format!("amends \"pkl:Project\"\ndependencies {{ [\"a\"] {{ uri = {uri} }} }}\ndependencies {{ [\"b\"] {{ uri = {uri} }} }}\n"),
            format!("amends \"pkl:Project\"\nhidden dependencies {{ [\"a\"] {{ uri = {uri} }} }}\n"),
            format!("amends \"pkl:Project\"\n@Deprecated\ndependencies {{ [\"a\"] {{ uri = {uri} }} }}\n"),
            format!("amends \"pkl:Project\"\ndependencies {{ @Deprecated [\"a\"] {{ uri = {uri} }} }}\n"),
            format!("amends \"pkl:Project\"\ndependencies {{ [\"a\"] {{ uri = {uri} }}\n"),
        ] {
            assert!(pkl_project(&text).is_err(), "{text}");
        }
    }

    /// A property called `dependencies` inside another object, or a
    /// value amended from the member, is not the member.
    #[test]
    fn a_nested_dependencies_is_not_the_member() {
        let uri = "\"package://example.com/a@1.0.0\"";
        let text = format!(
            "amends \"pkl:Project\"\nlocal helper = new Dynamic {{ dependencies {{ [\"b\"] {{ uri = {uri} }} }} }}\nlocal more = (module.dependencies) {{ [\"c\"] {{ uri = {uri} }} }}\ndependencies {{ [\"a\"] {{ uri = {uri} }} }}\n"
        );
        let project = pkl_project(&text).unwrap();
        assert_eq!(
            remote(&project),
            [("a", "package://example.com/a@1.0.0", None)]
        );
    }

    #[test]
    fn a_rendered_project_reads_back_as_rendered() {
        let deps = [
            ("plain", "package://example.com/a@1.0.0", None),
            ("we\"ird\\(x)\n", "package://example.com/b@2.0.0", Some(HEX)),
        ];
        let text = render_pkl_project(deps);
        let project = pkl_project(&text).unwrap();
        assert_eq!(remote(&project), deps);
    }
}
