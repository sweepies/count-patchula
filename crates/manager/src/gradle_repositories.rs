//! The repositories a Gradle build tries for each artifact, in Gradle's
//! order, read from its settings and build scripts without running them.
//!
//! What Gradle does, and this reproduces:
//!
//! - A project resolves from its own repositories: the root build script's
//!   `allprojects { repositories {} }` (and, for the other projects,
//!   `subprojects`) in the order the root script declares them, then the
//!   project script's own `repositories {}` blocks and those of the scripts
//!   it applies (`apply from`), in the order it declares them.
//! - A script the settings apply at their top level (`apply from`) is
//!   settings logic: its `include`, `pluginManagement` and
//!   `dependencyResolutionManagement` count where it is applied. One
//!   applied inside a block or a condition may include projects the Count
//!   cannot name, and fails every lookup if it adds repositories.
//! - The settings' `include` names the projects: one without a build script
//!   of its own (`include 'a:lib'` makes `:a` too) resolves from what the
//!   projects above it add. Where the settings include projects the Count
//!   cannot name, a project without a script may sit below any project.
//! - Under the default `repositoriesMode` (`PREFER_PROJECT`) a project that
//!   declares no repository resolves from the settings'
//!   `dependencyResolutionManagement { repositories {} }`; under
//!   `PREFER_SETTINGS` and `FAIL_ON_PROJECT_REPOS` every project does.
//! - `plugins {}` resolve from the settings' `pluginManagement {
//!   repositories {} }`, or the Gradle Plugin Portal when it declares none;
//!   `buildscript { dependencies {} }` from that script's own
//!   `buildscript { repositories {} }`.
//! - `content {}` and `mavenContent {}` limit what a repository serves:
//!   a module must match an include, when there is one, and no exclude.
//!   `exclusiveContent` gives the modules its filter matches to its
//!   repository alone. `mavenContent { snapshotsOnly() }` serves no release.
//! - `mavenLocal()` counts as a declared repository but serves nothing on
//!   the Count's machine, as on a fresh CI runner.
//!
//! The first repository that has a module answers. An artifact several
//! projects resolve — a version catalog entry, a variable — takes its
//! repositories from every project of the build that could use it, and its
//! lookup fails when they differ. Build logic that adds repositories any
//! other way (convention plugins, `afterEvaluate`, a repository built from
//! a variable list) fails every lookup of the build: the Count does not
//! run it to see.
use crate::gradle::{self, Scan};
use crate::origins::{Repositories, Tried};
use crate::*;
use patchula_config::{GOOGLE_MAVEN as GOOGLE, MAVEN_CENTRAL as CENTRAL, split_package};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

const JCENTER: &str = "https://jcenter.bintray.com";

/// Identifiers that name or touch a repository in build logic. Outside a
/// `repositories {}` block the Count reads, each one is build logic it
/// does not follow.
const WORDS: [&str; 12] = [
    "repositories",
    "maven",
    "ivy",
    "flatDir",
    "mavenLocal",
    "mavenRepo",
    "exclusiveContent",
    "mavenCentral",
    "google",
    "gradlePluginPortal",
    "jcenter",
    "repositoriesMode",
];

fn repository_word(word: &str) -> bool {
    WORDS.contains(&word)
        || word.contains("ArtifactRepository")
        || word.contains("RepositoryHandler")
}

// Tokens and blocks.

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Ident(String),
    /// A string's value, escapes read; none for one the Count cannot read
    /// exactly, such as one with a template.
    Str(Option<String>),
    Punct(u8),
    Newline,
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    at: usize,
}

/// A string's value from its literal text as the lexer keeps it (escapes
/// as written, `$` for each template), by the quote at `code[start..]`;
/// none when it holds a template or an escape the Count does not read, and
/// for Groovy's slashy strings, whose templates the lexer does not mark.
fn unescape(code: &str, start: usize, literal: &str, kotlin: bool) -> Option<String> {
    let rest = &code[start..];
    if rest.starts_with('/') || rest.starts_with("$/") || literal.contains('$') {
        return None;
    }
    if kotlin && rest.starts_with("\"\"\"") {
        return Some(literal.to_owned());
    }
    let mut out = String::new();
    let mut chars = literal.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            next @ ('\\' | '\'' | '"') => out.push(next),
            _ => return None,
        }
    }
    Some(out)
}

/// `code`'s tokens, each string one token: its templates' code is not
/// looked into.
fn tokenize(code: &str, strings: &[(usize, usize, String)], kotlin: bool) -> Vec<Token> {
    let bytes = code.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut out = Vec::new();
    let mut next = 0;
    let mut i = 0;
    while i < bytes.len() {
        while strings.get(next).is_some_and(|(start, _, _)| *start < i) {
            next += 1;
        }
        if let Some((start, end, literal)) = strings.get(next).filter(|(start, _, _)| *start == i) {
            out.push(Token {
                tok: Tok::Str(unescape(code, *start, literal, kotlin)),
                at: *start,
            });
            i = *end;
            continue;
        }
        let b = bytes[i];
        if b == b'\n' {
            out.push(Token {
                tok: Tok::Newline,
                at: i,
            });
            i += 1;
        } else if b.is_ascii_whitespace() {
            i += 1;
        } else if word(b) {
            let end = (i..bytes.len())
                .find(|&j| !word(bytes[j]))
                .unwrap_or(bytes.len());
            out.push(Token {
                tok: Tok::Ident(code[i..end].to_owned()),
                at: i,
            });
            i = end;
        } else {
            out.push(Token {
                tok: Tok::Punct(b),
                at: i,
            });
            i += 1;
        }
    }
    out
}

/// A `{ … }` and the call it belongs to.
#[derive(Debug)]
struct Block {
    /// The name called with it, as `repositories` in `repositories {` or
    /// `maven("…") {`; empty for a lambda or anything else.
    owner: String,
    /// Whether the name is called on something, as `project.repositories {`.
    qualified: bool,
    /// Token indices of the braces.
    open: usize,
    close: usize,
    parent: Option<usize>,
}

fn ident(tok: &Tok) -> Option<&str> {
    match tok {
        Tok::Ident(name) => Some(name),
        _ => None,
    }
}

fn punct(tok: &Tok, b: u8) -> bool {
    *tok == Tok::Punct(b)
}

/// The name called with the `{` at token `k`.
fn owner_before(toks: &[Token], k: usize) -> (String, bool) {
    let mut j = k;
    if j > 0 && punct(&toks[j - 1].tok, b')') {
        let mut depth = 0usize;
        loop {
            j -= 1;
            match toks[j].tok {
                Tok::Punct(b')') => depth += 1,
                Tok::Punct(b'(') => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            if j == 0 {
                return (String::new(), false);
            }
        }
    }
    match j.checked_sub(1).map(|i| &toks[i].tok) {
        Some(Tok::Ident(name)) => {
            let qualified = j >= 2 && punct(&toks[j - 2].tok, b'.');
            (name.clone(), qualified)
        }
        _ => (String::new(), false),
    }
}

fn blocks(toks: &[Token]) -> Option<Vec<Block>> {
    let mut out: Vec<Block> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for (k, token) in toks.iter().enumerate() {
        match token.tok {
            Tok::Punct(b'{') => {
                let (owner, qualified) = owner_before(toks, k);
                out.push(Block {
                    owner,
                    qualified,
                    open: k,
                    close: usize::MAX,
                    parent: stack.last().copied(),
                });
                stack.push(out.len() - 1);
            }
            Tok::Punct(b'}') => {
                let block = stack.pop()?;
                out[block].close = k;
            }
            _ => {}
        }
    }
    stack.is_empty().then_some(out)
}

/// The innermost block holding token `k`.
fn innermost(blocks: &[Block], k: usize) -> Option<usize> {
    blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| b.open < k && k < b.close)
        .max_by_key(|(_, b)| b.open)
        .map(|(i, _)| i)
}

/// The names of the blocks enclosing block `at` (itself excluded),
/// outermost first; a qualified one as `?`.
fn chain_of(blocks: &[Block], mut at: Option<usize>) -> Vec<&str> {
    let mut out = Vec::new();
    while let Some(i) = at {
        let block = &blocks[i];
        out.push(if block.qualified {
            "?"
        } else {
            block.owner.as_str()
        });
        at = block.parent;
    }
    out.reverse();
    out
}

/// The statements in tokens `range`, each a list of token indices without
/// line breaks: split at line ends and `;` outside brackets, except where
/// the next line goes on with `.` or `?.`, or the line ends in an operator.
fn statements(toks: &[Token], range: Range<usize>) -> Vec<Vec<usize>> {
    let mut out = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut depth = 0i64;
    for k in range.clone() {
        match toks[k].tok {
            Tok::Punct(b'(' | b'[' | b'{') => depth += 1,
            Tok::Punct(b')' | b']' | b'}') => depth -= 1,
            _ => {}
        }
        let end = match toks[k].tok {
            Tok::Punct(b';') if depth == 0 => true,
            Tok::Newline if depth == 0 => {
                let next = toks[k + 1..range.end]
                    .iter()
                    .find(|t| t.tok != Tok::Newline)
                    .map(|t| &t.tok);
                let last = current.last().map(|i| &toks[*i].tok);
                !(matches!(next, Some(Tok::Punct(b'.' | b'?')))
                    || matches!(
                        last,
                        Some(Tok::Punct(b'=' | b',' | b'.' | b'+' | b':' | b'('))
                    ))
            }
            _ => false,
        };
        if end {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
        } else if toks[k].tok != Tok::Newline {
            current.push(k);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// A call statement: `name(args) { body } rest`, every part optional
/// but the name.
struct Call {
    name: String,
    /// Each argument's token indices, when the call has parentheses.
    args: Option<Vec<Vec<usize>>>,
    /// The token range inside the braces of a trailing lambda or closure.
    body: Option<Range<usize>>,
    /// What follows: a Groovy command's arguments, or `= value`.
    rest: Vec<usize>,
}

/// The arguments in `view[from..to]`, split at top-level commas.
fn split_args(toks: &[Token], view: &[usize]) -> Vec<Vec<usize>> {
    let mut out = Vec::new();
    let mut current = Vec::new();
    let mut depth = 0i64;
    for &k in view {
        match toks[k].tok {
            Tok::Punct(b'(' | b'[' | b'{') => depth += 1,
            Tok::Punct(b')' | b']' | b'}') => depth -= 1,
            Tok::Punct(b',') if depth == 0 => {
                out.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(k);
    }
    if !current.is_empty() || !out.is_empty() {
        out.push(current);
    }
    out
}

/// The position in `view` just past the bracket at `view[open]`.
fn past(toks: &[Token], view: &[usize], open: usize) -> Option<usize> {
    let mut depth = 0i64;
    for (n, &k) in view.iter().enumerate().skip(open) {
        match toks[k].tok {
            Tok::Punct(b'(' | b'[' | b'{') => depth += 1,
            Tok::Punct(b')' | b']' | b'}') => {
                depth -= 1;
                if depth == 0 {
                    return Some(n + 1);
                }
            }
            _ => {}
        }
    }
    None
}

fn call(toks: &[Token], blocks: &[Block], view: &[usize]) -> Option<Call> {
    let name = ident(&toks[*view.first()?].tok)?.to_owned();
    let mut pos = 1;
    let mut args = None;
    if view.get(pos).is_some_and(|&k| punct(&toks[k].tok, b'(')) {
        let end = past(toks, view, pos)?;
        args = Some(split_args(toks, &view[pos + 1..end - 1]));
        pos = end;
    }
    let mut body = None;
    if let Some(&k) = view.get(pos).filter(|&&k| punct(&toks[k].tok, b'{')) {
        let block = blocks.iter().find(|b| b.open == k)?;
        body = Some(block.open + 1..block.close);
        pos = past(toks, view, pos)?;
    }
    Some(Call {
        name,
        args,
        body,
        rest: view[pos..].to_vec(),
    })
}

/// A value a build writes for a URL or a filter.
enum Value {
    Str(String),
    /// Anything else: a variable, a call, a local folder.
    Other,
}

/// The value tokens `view` write: a string, or one passed to `uri`, `URI`,
/// `java.net.URI`, `URI.create` or `new URI`.
fn value(toks: &[Token], view: &[usize]) -> Value {
    let t: Vec<&Tok> = view.iter().map(|&k| &toks[k].tok).collect();
    let string = |tok: &Tok| match tok {
        Tok::Str(s) => s.clone(),
        _ => None,
    };
    let wrapped = |prefix: &[&str]| -> Option<String> {
        let n = prefix.len();
        if t.len() != n + 3 || !punct(t[n], b'(') || !punct(t[n + 2], b')') {
            return None;
        }
        let names = prefix.iter().zip(&t[..n]).all(|(want, tok)| match tok {
            Tok::Ident(name) => name == want,
            Tok::Punct(b) => want.len() == 1 && want.as_bytes()[0] == *b,
            _ => false,
        });
        names.then(|| string(t[n + 1])).flatten()
    };
    if let [only] = t.as_slice()
        && let Some(s) = string(only)
    {
        return Value::Str(s);
    }
    for prefix in [
        &["uri"][..],
        &["URI"],
        &["java", ".", "net", ".", "URI"],
        &["URI", ".", "create"],
        &["new", "URI"],
    ] {
        if let Some(s) = wrapped(prefix) {
            return Value::Str(s);
        }
    }
    Value::Other
}

// Content filters.

#[derive(Clone, Debug)]
enum Rule {
    Group(String),
    GroupRegex(Regex),
    Subgroups(String),
    Module(String, String),
    ModuleRegex(Regex, Regex),
}

impl Rule {
    fn matches(&self, group: &str, artifact: &str) -> bool {
        match self {
            Rule::Group(g) => g == group,
            Rule::GroupRegex(g) => g.is_match(group),
            Rule::Subgroups(g) => {
                group == g
                    || group
                        .strip_prefix(g.as_str())
                        .is_some_and(|r| r.starts_with('.'))
            }
            Rule::Module(g, a) => g == group && a == artifact,
            Rule::ModuleRegex(g, a) => g.is_match(group) && a.is_match(artifact),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Filter {
    include: Vec<Rule>,
    exclude: Vec<Rule>,
}

impl Filter {
    fn allows(&self, group: &str, artifact: &str) -> bool {
        (self.include.is_empty() || self.include.iter().any(|r| r.matches(group, artifact)))
            && !self.exclude.iter().any(|r| r.matches(group, artifact))
    }
}

/// A Java regular expression Gradle matches in full. Java syntax the
/// regex crate does not have (lookaround, back references, possessive
/// quantifiers, `\\Q…\\E`) fails to compile, and the filter is unread.
fn full_regex(pattern: &str) -> Option<Regex> {
    Regex::new(&format!("^(?:{pattern})$")).ok()
}

/// The rules a `content`, `mavenContent` or `filter` body sets, and
/// whether it serves only snapshots; none when the Count cannot read one.
fn rules(toks: &[Token], blocks: &[Block], body: Range<usize>) -> Option<(Filter, bool)> {
    let mut filter = Filter::default();
    let mut snapshots = false;
    for statement in statements(toks, body) {
        let c = call(toks, blocks, &statement)?;
        if c.body.is_some() {
            return None;
        }
        let args = match c.args {
            Some(args) if c.rest.is_empty() => args,
            None => split_args(toks, &c.rest),
            Some(_) => return None,
        };
        let strings: Option<Vec<String>> = args
            .iter()
            .map(|arg| match value(toks, arg) {
                Value::Str(s) if matches!(arg.as_slice(), [k] if matches!(toks[*k].tok, Tok::Str(_))) => Some(s),
                _ => None,
            })
            .collect();
        let strings = strings?;
        let (list, kind) = if let Some(kind) = c.name.strip_prefix("include") {
            (&mut filter.include, kind)
        } else if let Some(kind) = c.name.strip_prefix("exclude") {
            (&mut filter.exclude, kind)
        } else {
            match (c.name.as_str(), strings.as_slice()) {
                ("releasesOnly", []) => continue,
                ("snapshotsOnly", []) => {
                    snapshots = true;
                    continue;
                }
                _ => return None,
            }
        };
        let rule = match (kind, strings.as_slice()) {
            ("Group", [g]) => Rule::Group(g.clone()),
            ("GroupByRegex", [g]) => Rule::GroupRegex(full_regex(g)?),
            ("GroupAndSubgroups", [g]) => Rule::Subgroups(g.clone()),
            ("Module", [g, a]) => Rule::Module(g.clone(), a.clone()),
            ("ModuleByRegex", [g, a]) => Rule::ModuleRegex(full_regex(g)?, full_regex(a)?),
            _ => return None,
        };
        list.push(rule);
    }
    Some((filter, snapshots))
}

// Repositories.

/// One repository a build declares, with what it serves.
#[derive(Clone, Debug)]
struct Entry {
    tried: Tried,
    /// Declared, but serves no release here: `mavenLocal()`,
    /// `snapshotsOnly()`.
    serves_nothing: bool,
    /// Every filter must allow a module.
    filters: Vec<Filter>,
    /// The modules `exclusiveContent` gives this repository alone.
    exclusive: Option<Filter>,
}

impl Entry {
    fn at(url: &str) -> Self {
        Entry {
            tried: Tried::of(url),
            serves_nothing: false,
            filters: Vec::new(),
            exclusive: None,
        }
    }
    fn allows(&self, group: &str, artifact: &str) -> bool {
        self.filters.iter().all(|f| f.allows(group, artifact))
            && self
                .exclusive
                .as_ref()
                .is_none_or(|f| f.allows(group, artifact))
    }
}

/// Whether a statement sets a repository's URL, and to what.
fn url_setter(toks: &[Token], view: &[usize]) -> Option<Value> {
    let t = |n: usize| view.get(n).map(|&k| &toks[k].tok);
    let name = ident(t(0)?)?;
    match name {
        "url" if t(1).is_some_and(|tok| punct(tok, b'=')) => Some(value(toks, &view[2..])),
        "url" | "setUrl"
            if t(1).is_some_and(|tok| punct(tok, b'('))
                && t(view.len() - 1).is_some_and(|tok| punct(tok, b')')) =>
        {
            Some(value(toks, &view[2..view.len() - 1]))
        }
        "url"
            if t(1).is_some_and(|tok| punct(tok, b'.'))
                && t(2).and_then(ident) == Some("set")
                && t(3).is_some_and(|tok| punct(tok, b'('))
                && t(view.len() - 1).is_some_and(|tok| punct(tok, b')')) =>
        {
            Some(value(toks, &view[4..view.len() - 1]))
        }
        "url" if view.len() > 1 => Some(value(toks, &view[1..])),
        _ => None,
    }
}

/// Statements in a repository's body that say nothing about where it
/// resolves from or what: its name, credentials, metadata sources,
/// protocol and artifact URLs, and an Ivy or flat directory layout.
const NEUTRAL: [&str; 14] = [
    "name",
    "setName",
    "credentials",
    "authentication",
    "metadataSources",
    "allowInsecureProtocol",
    "isAllowInsecureProtocol",
    "setAllowInsecureProtocol",
    "artifactUrls",
    "setArtifactUrls",
    "patternLayout",
    "layout",
    "dirs",
    "dir",
];

/// Read a repository's body into `entry`. In a repository the Count cannot
/// request anyway (`lenient`), only the filters count.
fn body(
    path: &str,
    toks: &[Token],
    blocks: &[Block],
    range: Range<usize>,
    entry: &mut Entry,
    lenient: bool,
) {
    let unread = || {
        Tried::Unusable(format!(
            "a repository {path} configures in a way the Count does not read"
        ))
    };
    for statement in statements(toks, range) {
        if let Some(url) = url_setter(toks, &statement) {
            if !lenient {
                entry.tried = match url {
                    Value::Str(url) => Tried::of(&url),
                    Value::Other => Tried::Unusable(format!("a URL {path} computes")),
                };
            }
            continue;
        }
        let Some(c) = call(toks, blocks, &statement) else {
            if !lenient {
                entry.tried = unread();
            }
            continue;
        };
        if NEUTRAL.contains(&c.name.as_str()) {
            continue;
        }
        match (c.name.as_str(), c.body) {
            ("content" | "mavenContent", Some(range)) if c.rest.is_empty() => {
                match rules(toks, blocks, range) {
                    Some((filter, snapshots)) => {
                        entry.filters.push(filter);
                        entry.serves_nothing |= snapshots;
                    }
                    None => {
                        entry.tried = Tried::Unusable(format!(
                            "a repository in {path} whose content filter the Count does not read"
                        ));
                    }
                }
            }
            _ if lenient => {}
            _ => entry.tried = unread(),
        }
    }
}

/// The repository a statement in a `repositories {}` block declares; an
/// error for a statement that is not one the Count reads.
fn entry(path: &str, toks: &[Token], blocks: &[Block], view: &[usize]) -> Result<Entry, String> {
    let unknown = || {
        let first = view.first().map(|&k| &toks[k].tok);
        let what = first
            .and_then(ident)
            .and_then(crate::origins::shown)
            .map_or_else(|| "a statement".to_owned(), |name| format!("`{name}`"));
        format!("{what} in a repositories block in {path}, which the Count does not read")
    };
    let c = call(toks, blocks, view).ok_or_else(unknown)?;
    if !c.rest.is_empty() {
        return Err(unknown());
    }
    let no_args = c
        .args
        .as_ref()
        .is_none_or(|a| a.is_empty() || a.iter().all(Vec::is_empty));
    let mut entry = match c.name.as_str() {
        "mavenCentral" | "google" | "gradlePluginPortal" | "jcenter" if no_args => {
            Entry::at(match c.name.as_str() {
                "mavenCentral" => CENTRAL,
                "google" => GOOGLE,
                "gradlePluginPortal" => gradle::PORTAL,
                _ => JCENTER,
            })
        }
        "mavenLocal" if no_args => Entry {
            serves_nothing: true,
            ..Entry::at(CENTRAL)
        },
        "maven" => {
            let mut entry = Entry {
                tried: Tried::Unusable(format!("a repository in {path} with no URL")),
                ..Entry::at(CENTRAL)
            };
            match c.args.as_deref() {
                None | Some([]) => {}
                Some([arg]) if arg.is_empty() => {}
                Some([arg]) => {
                    let named = arg.len() > 2
                        && toks[arg[0]].tok == Tok::Ident("url".into())
                        && matches!(toks[arg[1]].tok, Tok::Punct(b'=' | b':'));
                    let value = if named {
                        value(toks, &arg[2..])
                    } else {
                        value(toks, arg)
                    };
                    entry.tried = match value {
                        Value::Str(url) => Tried::of(&url),
                        Value::Other => Tried::Unusable(format!("a URL {path} computes")),
                    };
                }
                Some(_) => return Err(unknown()),
            }
            entry
        }
        "ivy" | "flatDir" => {
            let what = if c.name == "ivy" {
                "an Ivy"
            } else {
                "a flat directory"
            };
            let mut entry = Entry {
                tried: Tried::Unusable(format!("{what} repository in {path}")),
                ..Entry::at(CENTRAL)
            };
            if let Some(range) = c.body {
                body(path, toks, blocks, range, &mut entry, true);
            }
            return Ok(entry);
        }
        "exclusiveContent" => {
            let range = c.body.ok_or_else(unknown)?;
            let mut repository = None;
            let mut filter = None;
            for statement in statements(toks, range) {
                let inner = call(toks, blocks, &statement).ok_or_else(unknown)?;
                match (inner.name.as_str(), inner.body) {
                    ("forRepository", Some(range))
                        if inner.rest.is_empty() && inner.args.is_none() =>
                    {
                        let [only] = statements(toks, range).try_into().map_err(|_| unknown())?;
                        repository = Some(self::entry(path, toks, blocks, &only)?);
                    }
                    ("filter", Some(range)) if inner.rest.is_empty() && inner.args.is_none() => {
                        let (rules, _) = rules(toks, blocks, range).ok_or_else(|| {
                            format!("an exclusiveContent filter in {path} the Count does not read")
                        })?;
                        filter = Some(rules);
                    }
                    _ => return Err(unknown()),
                }
            }
            let (Some(mut repository), Some(filter)) = (repository, filter) else {
                return Err(unknown());
            };
            repository.exclusive = Some(filter);
            return Ok(repository);
        }
        _ => return Err(unknown()),
    };
    if let Some(range) = c.body {
        body(path, toks, blocks, range, &mut entry, false);
    }
    Ok(entry)
}

/// Whether the statement `view` is a bare call of a public repository,
/// as `mavenCentral()`: the only statement a `repositories {}` block may
/// hold for a build to stay public.
fn bare_public(toks: &[Token], view: &[usize]) -> bool {
    let t: Vec<&Tok> = view.iter().map(|&k| &toks[k].tok).collect();
    matches!(
        t.as_slice(),
        [Tok::Ident(name), Tok::Punct(b'('), Tok::Punct(b')')]
            if crate::gradle::PUBLIC_REPOS.contains(&name.as_str())
    )
}

/// Whether the build logic at `path` uses its repositories in any way
/// other than bare calls of the public ones, inside `repositories {}` or
/// as `repositories.mavenCentral()`, publishing targets aside. Anything
/// else (a plugin's repository type, a handler call, a filter) makes the
/// build's repositories something `parse` must read, and it fails closed
/// on what it does not know.
pub(crate) fn beyond_public(path: &str, text: &str) -> bool {
    let Some((code, strings)) = gradle::lexed(path, text) else {
        return true;
    };
    let kotlin = path.ends_with(".kt") || path.ends_with(".kts");
    let toks = tokenize(&code, &strings, kotlin);
    let Some(blocks) = blocks(&toks) else {
        return true;
    };
    let publishing: Vec<Range<usize>> = blocks
        .iter()
        .filter(|b| !b.qualified && matches!(b.owner.as_str(), "publishing" | "uploadArchives"))
        .map(|b| b.open..b.close + 1)
        .collect();
    let next = |k: usize| {
        toks[k + 1..]
            .iter()
            .position(|t| t.tok != Tok::Newline)
            .map(|n| k + 1 + n)
    };
    toks.iter().enumerate().any(|(k, token)| {
        if token.tok != Tok::Ident("repositories".into())
            || publishing.iter().any(|r| r.contains(&k))
        {
            return false;
        }
        match next(k).map(|n| (n, &toks[n].tok)) {
            Some((n, Tok::Punct(b'{'))) => {
                let Some(block) = blocks.iter().find(|b| b.open == n) else {
                    return true;
                };
                !statements(&toks, block.open + 1..block.close)
                    .iter()
                    .all(|statement| bare_public(&toks, statement))
            }
            Some((n, Tok::Punct(b'.'))) => {
                let view: Vec<usize> = (n + 1..toks.len().min(n + 4)).collect();
                let ends = toks
                    .get(n + 4)
                    .is_none_or(|t| matches!(t.tok, Tok::Newline | Tok::Punct(b';' | b'}')));
                !(ends && bare_public(&toks, &view))
            }
            _ => true,
        }
    })
}

// Scripts.

/// What kind of build logic a file is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Settings,
    Project,
    /// A script a project script, or one it applies, applies with
    /// `apply from`.
    Applied,
    /// A script settings logic applies with `apply from`: settings logic
    /// too.
    SettingsApplied,
    /// Anything else: convention plugins, plugin sources, scripts nothing
    /// applies.
    Other,
}

/// Where a repositories block or an applied script sits in its script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Site {
    Top,
    Buildscript,
    All,
    Sub,
    Plugins,
    Settings,
    /// A script settings logic applies at its top level, which counts
    /// where it is applied.
    Script,
    /// An applied script anywhere else, whose repositories the Count does
    /// not follow.
    Elsewhere,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    PreferProject,
    PreferSettings,
}

/// One script's repositories, by where it declares them.
#[derive(Default)]
struct Script {
    tokens: Vec<Token>,
    blocks: Vec<Block>,
    /// Repositories and applied scripts in source order, each with where
    /// it sits.
    items: Vec<(Site, Item)>,
    mode: Option<Mode>,
    /// Why plugin lookups fail: a `resolutionStrategy` maps plugins to
    /// modules.
    plugin_rules: Option<String>,
    /// The project paths a settings logic script's `include` names, as
    /// `a:lib`.
    includes: Vec<String>,
    /// Whether the settings include projects the Count cannot name: an
    /// `include` of anything but strings, inside a block or a condition, or
    /// an `includeFlat`.
    includes_unread: bool,
}

enum Item {
    Repository(Entry),
    Applied(String),
}

impl Script {
    fn entries(&self, site: Site) -> impl Iterator<Item = &Entry> {
        self.items.iter().filter_map(move |(s, item)| match item {
            Item::Repository(entry) if *s == site => Some(entry),
            _ => None,
        })
    }
    /// The block names enclosing byte `offset`, outermost first.
    fn context(&self, offset: usize) -> Vec<&str> {
        let k = self.tokens.partition_point(|t| t.at < offset);
        let mut chain = chain_of(&self.blocks, innermost(&self.blocks, k));
        chain.retain(|name| !name.is_empty());
        chain
    }
}

/// Whether a script of `kind` is evaluated as settings.
fn settings_logic(kind: Kind) -> bool {
    matches!(kind, Kind::Settings | Kind::SettingsApplied)
}

/// The site a block chain names in a script of `kind`; none where the
/// Count does not follow repositories.
fn site(kind: Kind, chain: &[&str]) -> Option<Site> {
    match (kind, chain) {
        (Kind::Settings | Kind::SettingsApplied, ["pluginManagement"]) => Some(Site::Plugins),
        (Kind::Settings | Kind::SettingsApplied, ["dependencyResolutionManagement"]) => {
            Some(Site::Settings)
        }
        (Kind::Settings | Kind::SettingsApplied | Kind::Project, ["buildscript"]) => {
            Some(Site::Buildscript)
        }
        (Kind::Project | Kind::Applied, []) => Some(Site::Top),
        (Kind::Project, ["allprojects"]) => Some(Site::All),
        (Kind::Project, ["subprojects"]) => Some(Site::Sub),
        _ => None,
    }
}

fn parse(files: &Files, path: &str, text: &str, kind: Kind) -> Result<Script, String> {
    let unread = || format!("build logic in {path} the Count cannot read");
    let (code, strings) = gradle::lexed(path, text).ok_or_else(unread)?;
    let kotlin = path.ends_with(".kt") || path.ends_with(".kts");
    let tokens = tokenize(&code, &strings, kotlin);
    let blocks = blocks(&tokens).ok_or_else(unread)?;
    let mut script = Script::default();
    // Token ranges whose repository words are read: publishing targets,
    // and the blocks and statements read below.
    let mut covered: Vec<Range<usize>> = blocks
        .iter()
        .filter(|b| !b.qualified && matches!(b.owner.as_str(), "publishing" | "uploadArchives"))
        .map(|b| b.open..b.close + 1)
        .collect();
    let ignored = covered.clone();
    let inside = |ranges: &[Range<usize>], k: usize| ranges.iter().any(|r| r.contains(&k));
    let mut items: Vec<(usize, Site, Item)> = Vec::new();
    for block in &blocks {
        if block.owner != "repositories" || block.qualified || inside(&ignored, block.open) {
            continue;
        }
        let chain = chain_of(&blocks, block.parent);
        let Some(site) = site(kind, &chain) else {
            return Err(format!(
                "a repository {path} adds where the Count does not follow"
            ));
        };
        for statement in statements(&tokens, block.open + 1..block.close) {
            let entry = entry(path, &tokens, &blocks, &statement)?;
            items.push((tokens[statement[0]].at, site, Item::Repository(entry)));
        }
        covered.push(block.open.saturating_sub(1)..block.close + 1);
    }
    // `repositoriesMode` in the settings' dependency resolution management.
    for (k, token) in tokens.iter().enumerate() {
        if token.tok != Tok::Ident("repositoriesMode".into()) || inside(&ignored, k) {
            continue;
        }
        let chain = chain_of(&blocks, innermost(&blocks, k));
        if !settings_logic(kind) || chain != ["dependencyResolutionManagement"] {
            return Err(format!(
                "a repositoriesMode in {path} the Count does not read"
            ));
        }
        let end = tokens[k..]
            .iter()
            .position(|t| matches!(t.tok, Tok::Newline | Tok::Punct(b';')))
            .map_or(tokens.len(), |n| k + n);
        let modes: Vec<&str> = tokens[k..end]
            .iter()
            .filter_map(|t| ident(&t.tok))
            .collect();
        script.mode = Some(if modes.contains(&"PREFER_PROJECT") {
            Mode::PreferProject
        } else if modes.contains(&"PREFER_SETTINGS") || modes.contains(&"FAIL_ON_PROJECT_REPOS") {
            Mode::PreferSettings
        } else {
            return Err(format!(
                "a repositoriesMode in {path} the Count does not read"
            ));
        });
        covered.push(k..end);
    }
    // A `resolutionStrategy` in `pluginManagement` maps plugins to modules.
    for (k, token) in tokens.iter().enumerate() {
        if token.tok == Tok::Ident("resolutionStrategy".into())
            && chain_of(&blocks, innermost(&blocks, k)).first() == Some(&"pluginManagement")
        {
            script.plugin_rules = Some(format!(
                "a pluginManagement resolutionStrategy in {path} maps plugins to modules, which the Count does not follow"
            ));
        }
    }
    if settings_logic(kind) {
        let all = statements(&tokens, 0..tokens.len());
        for (k, token) in tokens.iter().enumerate() {
            let Some(name @ ("include" | "includeFlat")) = ident(&token.tok) else {
                continue;
            };
            let names = (name == "include"
                && innermost(&blocks, k).is_none()
                && !(k > 0 && punct(&tokens[k - 1].tok, b'.')))
            .then(|| all.iter().find(|statement| statement.first() == Some(&k)))
            .flatten()
            .and_then(|statement| call(&tokens, &blocks, statement))
            .filter(|call| call.body.is_none())
            .and_then(|call| {
                let args = match call.args {
                    Some(args) if call.rest.is_empty() => args,
                    None => split_args(&tokens, &call.rest),
                    Some(_) => return None,
                };
                args.iter()
                    .map(|arg| match arg.as_slice() {
                        [only] => match &tokens[*only].tok {
                            Tok::Str(Some(path)) => Some(path.clone()),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect::<Option<Vec<String>>>()
            });
            match names {
                Some(names) => script.includes.extend(names),
                None => script.includes_unread = true,
            }
        }
    }
    // Scripts applied with `apply from`, where they apply.
    let pairs: Vec<(usize, String)> = strings
        .iter()
        .map(|(start, _, s)| (*start, s.clone()))
        .collect();
    for (k, token) in tokens.iter().enumerate() {
        if token.tok != Tok::Ident("from".into()) || inside(&ignored, k) {
            continue;
        }
        let before: Vec<&Tok> = tokens[..k]
            .iter()
            .rev()
            .filter(|t| t.tok != Tok::Newline)
            .take(2)
            .map(|t| &t.tok)
            .collect();
        let applied = matches!(before.first(), Some(Tok::Ident(name)) if name == "apply")
            || matches!(before.as_slice(), [Tok::Punct(b'('), Tok::Ident(name)] if name == "apply");
        if !applied {
            continue;
        }
        let Some(target) = gradle::applied_script(files, path, text, &code, &pairs, token.at + 4)
        else {
            continue;
        };
        let chain = chain_of(&blocks, innermost(&blocks, k));
        let site = match (kind, chain.as_slice()) {
            (Kind::Settings | Kind::SettingsApplied, []) => Site::Script,
            (Kind::Project | Kind::Applied, []) => Site::Top,
            (Kind::Project, ["allprojects"]) => Site::All,
            (Kind::Project, ["subprojects"]) => Site::Sub,
            _ => Site::Elsewhere,
        };
        items.push((token.at, site, Item::Applied(target)));
    }
    // Every other word that names a repository is build logic the Count
    // does not follow. A word between dots, as `maven` in
    // `org.apache.maven.model`, is part of a name.
    for (k, token) in tokens.iter().enumerate() {
        let word = match &token.tok {
            Tok::Ident(word) => {
                let dotted = k > 0
                    && punct(&tokens[k - 1].tok, b'.')
                    && !tokens
                        .get(k + 1)
                        .is_some_and(|t| matches!(t.tok, Tok::Punct(b'{' | b'(')));
                repository_word(word) && !(dotted && !word.starts_with("repositories"))
            }
            // A repository called by a quoted name, as Groovy allows.
            Tok::Str(word) => {
                word.as_deref().is_some_and(repository_word)
                    && tokens
                        .get(k + 1)
                        .is_some_and(|t| matches!(t.tok, Tok::Punct(b'{' | b'(')))
            }
            _ => false,
        };
        if word && !inside(&covered, k) {
            return Err(format!(
                "a repository {path} may add where the Count does not follow"
            ));
        }
    }
    // Code inside string templates is not tokenized; a repository word
    // there is not followed either, nor a script applied there, which
    // `gradle::references` sees in the template's code and reads.
    for (start, end, _) in &strings {
        let inner = &code[*start..*end];
        let words: Vec<&str> = inner
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .collect();
        if words.iter().copied().any(repository_word) {
            return Err(format!(
                "a repository {path} may add where the Count does not follow"
            ));
        }
        if words.contains(&"apply") && words.contains(&"from") {
            return Err(format!(
                "a script {path} applies inside a string template, which the Count does not follow"
            ));
        }
    }
    items.sort_by_key(|(at, _, _)| *at);
    script.items = items
        .into_iter()
        .map(|(_, site, item)| (site, item))
        .collect();
    script.tokens = tokens;
    script.blocks = blocks;
    Ok(script)
}

// Builds.

/// What a build's settings logic declares: the settings script and the
/// scripts it applies at its top level, in order.
#[derive(Default)]
struct Settings {
    /// The scripts, the settings script first.
    scripts: Vec<String>,
    mode: Option<Mode>,
    /// `dependencyResolutionManagement { repositories {} }`.
    central: Vec<Entry>,
    /// `pluginManagement { repositories {} }`.
    plugins: Vec<Entry>,
    plugin_rules: Option<String>,
    includes: Vec<String>,
    includes_unread: bool,
}

impl Settings {
    /// Add what the settings logic script at `path` declares, with the
    /// scripts it applies.
    fn read(
        &mut self,
        scripts: &BTreeMap<String, (Kind, Script)>,
        path: &str,
        depth: usize,
    ) -> Result<(), String> {
        if depth > 16 {
            return Err(format!("scripts {path} applies apply each other"));
        }
        let Some((_, script)) = scripts.get(path) else {
            return Ok(());
        };
        self.scripts.push(path.to_owned());
        if let Some(mode) = script.mode {
            if self.mode.is_some_and(|m| m != mode) {
                return Err(format!(
                    "repositoriesMode in {path} and another settings script, which the Count does not order"
                ));
            }
            self.mode = Some(mode);
        }
        if self.plugin_rules.is_none() {
            self.plugin_rules = script.plugin_rules.clone();
        }
        self.includes.extend(script.includes.iter().cloned());
        self.includes_unread |= script.includes_unread;
        for (site, item) in &script.items {
            match (site, item) {
                (Site::Settings, Item::Repository(entry)) => self.central.push(entry.clone()),
                (Site::Plugins, Item::Repository(entry)) => self.plugins.push(entry.clone()),
                (Site::Script, Item::Applied(target)) => self.read(scripts, target, depth + 1)?,
                // Applied inside a block or a condition: the Count cannot
                // tell whether it applies.
                (_, Item::Applied(target)) => {
                    let mut inner = Settings::default();
                    inner.read(scripts, target, depth + 1)?;
                    if inner.mode.is_some()
                        || inner.plugin_rules.is_some()
                        || !inner.central.is_empty()
                        || !inner.plugins.is_empty()
                    {
                        return Err(format!(
                            "{path} applies {target}, which adds repositories where the Count does not follow"
                        ));
                    }
                    self.includes_unread |= inner.includes_unread || !inner.includes.is_empty();
                    self.scripts.extend(inner.scripts);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// One Gradle build: its root folder, settings and projects.
struct Build {
    root: String,
    settings: Settings,
    /// The root project's script, when there is one.
    root_project: Option<String>,
    /// Each project but a root without a script: its build script, or for
    /// a project the settings include without one, its folder (ending in
    /// `/`), which adds no repositories of its own.
    projects: Vec<String>,
}

/// Every Gradle build in the repository, with its parsed scripts.
struct Model {
    scripts: BTreeMap<String, (Kind, Script)>,
    builds: Vec<Build>,
}

impl Model {
    fn script(&self, path: &str) -> Option<&Script> {
        self.scripts.get(path).map(|(_, script)| script)
    }

    /// The entries `path` declares at `site`, with those of the scripts it
    /// applies there, in order.
    fn expanded(&self, path: &str, sites: &[Site], depth: usize) -> Result<Vec<Entry>, String> {
        if depth > 16 {
            return Err(format!("scripts {path} applies apply each other"));
        }
        let Some(script) = self.script(path) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for (site, item) in &script.items {
            if !sites.contains(site) {
                continue;
            }
            match item {
                Item::Repository(entry) => out.push(entry.clone()),
                Item::Applied(applied) => {
                    out.extend(self.expanded(applied, &[Site::Top], depth + 1)?)
                }
            }
        }
        Ok(out)
    }

    /// The projects of `build` above `project`'s folder, the root
    /// project first, in the order Gradle evaluates them.
    fn ancestors<'b>(&self, build: &'b Build, project: &str) -> Vec<&'b str> {
        let folder = folder(project);
        let mut out: Vec<&str> = build
            .projects
            .iter()
            .map(String::as_str)
            .filter(|p| {
                let above = self::folder(p);
                above.len() < folder.len() && folder.starts_with(above)
            })
            .collect();
        out.sort_by_key(|p| folder_depth(p));
        out
    }

    /// The projects of `build` below `project`'s folder, those without a
    /// script of their own included.
    fn descendants<'b>(&self, build: &'b Build, project: &str) -> Vec<&'b str> {
        let folder = folder(project);
        build
            .projects
            .iter()
            .map(String::as_str)
            .filter(|p| {
                let below = self::folder(p);
                below.len() > folder.len() && below.starts_with(folder)
            })
            .collect()
    }

    /// The repositories `project` (one of `Build::projects`, or none for a
    /// build without a root script) resolves its dependencies from: each project
    /// above it adds its `allprojects` and `subprojects` repositories when
    /// Gradle evaluates it, the root first, in the order its script declares
    /// them; then the project's own script adds its `repositories` and
    /// `allprojects` ones, in its order.
    fn project(&self, build: &Build, project: Option<&str>) -> Result<Vec<Entry>, String> {
        // The root project without a script of its own declares nothing.
        let mut declared = Vec::new();
        if let Some(project) = project {
            for ancestor in self.ancestors(build, project) {
                declared.extend(self.expanded(ancestor, &[Site::All, Site::Sub], 0)?);
            }
            declared.extend(self.expanded(project, &[Site::Top, Site::All], 0)?);
        }
        Ok(self.resolved(build, declared))
    }

    /// The repositories a project without a script of its own below
    /// `parent` resolves from: what `parent` and the projects above it add
    /// to their subprojects.
    fn scriptless_below(&self, build: &Build, parent: &str) -> Result<Vec<Entry>, String> {
        let mut declared = Vec::new();
        for above in self.ancestors(build, parent).into_iter().chain([parent]) {
            declared.extend(self.expanded(above, &[Site::All, Site::Sub], 0)?);
        }
        Ok(self.resolved(build, declared))
    }

    /// What a project that declares `declared` resolves from, once the
    /// settings' `repositoriesMode` has its say.
    fn resolved(&self, build: &Build, declared: Vec<Entry>) -> Vec<Entry> {
        match build.settings.mode.unwrap_or_default() {
            Mode::PreferProject if !declared.is_empty() => declared,
            _ => build.settings.central.clone(),
        }
    }

    /// The repositories a build's `plugins {}` resolve from.
    fn plugins(&self, build: &Build) -> Result<Vec<Entry>, String> {
        if let Some(reason) = build.settings.plugin_rules.clone() {
            return Err(reason);
        }
        Ok(if build.settings.plugins.is_empty() {
            vec![Entry::at(gradle::PORTAL)]
        } else {
            build.settings.plugins.clone()
        })
    }

    /// The build whose root is `root`.
    fn build(&self, root: &str) -> Option<&Build> {
        self.builds.iter().find(|b| b.root == root)
    }

    /// The build a file of its own belongs to.
    fn owner(&self, files: &Files, path: &str) -> Option<&Build> {
        self.build(&build_root(files, path))
    }
}

/// The folder `path` sits in, as a path prefix.
fn folder(path: &str) -> &str {
    &path[..path.rfind('/').map_or(0, |i| i + 1)]
}

/// How many folders deep `path` sits.
fn folder_depth(path: &str) -> usize {
    folder(path).matches('/').count()
}

/// The root folder of the build `path` belongs to, as a path prefix: the
/// nearest folder with a settings script, `buildSrc`, or the script's own
/// folder.
fn build_root(files: &Files, path: &str) -> String {
    gradle::root_folder(files, path)
        .unwrap_or_else(|| path[..path.rfind('/').map_or(0, |i| i + 1)].to_owned())
}

fn settings_script(path: &str) -> bool {
    matches!(
        crate::roles::leaf(path),
        "settings.gradle" | "settings.gradle.kts"
    )
}

fn kind_of(path: &str, applied: &BTreeSet<String>, settings: &BTreeSet<String>) -> Kind {
    let leaf = crate::roles::leaf(path);
    if settings_script(path) {
        Kind::Settings
    } else if settings.contains(path) {
        Kind::SettingsApplied
    } else if applied.contains(path) {
        Kind::Applied
    } else if matches!(leaf, "build.gradle" | "build.gradle.kts")
        && !path.contains("/src/main/")
        && !path.starts_with("src/main/")
    {
        Kind::Project
    } else {
        Kind::Other
    }
}

fn model(files: &Files, scan: &Scan<'_>) -> Result<Model, String> {
    // Which scripts others apply, found by a first pass as plain scripts.
    let mut applies: Vec<(&str, String)> = Vec::new();
    for path in &scan.logic {
        let text = files[*path].read().map_err(|unread| unread.reason(path))?;
        if !path.ends_with(".gradle") && !path.ends_with(".gradle.kts") {
            continue;
        }
        let (code, strings) = gradle::lexed(path, text)
            .ok_or_else(|| format!("build logic in {path} the Count cannot read"))?;
        let pairs: Vec<(usize, String)> = strings
            .iter()
            .map(|(start, _, s)| (*start, s.clone()))
            .collect();
        for (at, _) in code.match_indices("from") {
            if let Some(target) = gradle::applied_script(files, path, text, &code, &pairs, at + 4)
                && code[..at]
                    .trim_end()
                    .trim_end_matches('(')
                    .trim_end()
                    .ends_with("apply")
            {
                applies.push((path, target));
            }
        }
    }
    // A script settings logic applies is settings logic too.
    let mut settings: BTreeSet<String> = BTreeSet::new();
    loop {
        let before = settings.len();
        for (from, target) in &applies {
            if settings_script(from) || settings.contains(*from) {
                settings.insert(target.clone());
            }
        }
        if settings.len() == before {
            break;
        }
    }
    let applied: BTreeSet<String> = applies.into_iter().map(|(_, target)| target).collect();
    let mut scripts = BTreeMap::new();
    for path in &scan.logic {
        let text = files[*path].read().map_err(|unread| unread.reason(path))?;
        let kind = kind_of(path, &applied, &settings);
        let script = parse(files, path, text, kind)?;
        scripts.insert((*path).to_owned(), (kind, script));
    }
    let partial = Model {
        scripts,
        builds: Vec::new(),
    };
    for (path, (kind, script)) in &partial.scripts {
        for (site, item) in &script.items {
            let Item::Applied(target) = item else {
                continue;
            };
            let followed = match kind {
                Kind::Project => matches!(site, Site::Top | Site::All | Site::Sub),
                Kind::Applied => *site == Site::Top,
                // `Settings::read` follows what settings logic applies.
                Kind::Settings | Kind::SettingsApplied => true,
                Kind::Other => false,
            };
            if !followed && !partial.expanded(target, &[Site::Top], 0)?.is_empty() {
                return Err(format!(
                    "{path} applies {target}, which adds repositories where the Count does not follow"
                ));
            }
        }
    }
    let scripts = partial.scripts;
    let mut builds: BTreeMap<String, Build> = BTreeMap::new();
    for (path, (kind, _)) in &scripts {
        if !matches!(kind, Kind::Settings | Kind::Project) {
            continue;
        }
        let root = build_root(files, path);
        let build = builds.entry(root.clone()).or_insert_with(|| Build {
            root: root.clone(),
            settings: Settings::default(),
            root_project: None,
            projects: Vec::new(),
        });
        let folder = &path[..path.rfind('/').map_or(0, |i| i + 1)];
        match kind {
            Kind::Settings => {
                let mut settings = Settings::default();
                settings.read(&scripts, path, 0)?;
                build.settings = settings;
            }
            _ => {
                if folder == root {
                    build.root_project = Some(path.clone());
                }
                build.projects.push(path.clone());
            }
        }
    }
    // Projects the settings include without a script of their own resolve
    // what the projects above them add to them. `include 'a:lib'` makes
    // `:a` too. Where the settings include projects the Count cannot name,
    // one may sit right below any project.
    for build in builds.values_mut() {
        let mut folders: Vec<String> = Vec::new();
        for path in &build.settings.includes {
            let mut folder = build.root.clone();
            for part in path.split(':').filter(|part| !part.is_empty()) {
                folder.push_str(part);
                folder.push('/');
                folders.push(folder.clone());
            }
        }
        if build.settings.includes_unread {
            let known: Vec<String> = std::iter::once(build.root.clone())
                .chain(build.projects.iter().map(|p| self::folder(p).to_owned()))
                .chain(folders.iter().cloned())
                .collect();
            folders.extend(known.into_iter().map(|folder| format!("{folder}*/")));
        }
        for folder in folders {
            let known =
                folder == build.root || build.projects.iter().any(|p| self::folder(p) == folder);
            if !known {
                build.projects.push(folder);
            }
        }
    }
    Ok(Model {
        scripts,
        builds: builds.into_values().collect(),
    })
}

/// The registry one module's lookup records, from the repositories a
/// project or plugin resolution tries.
fn decided(entries: &[Entry], package: &str) -> Result<Option<Registry>, String> {
    let coordinate = split_package(package).map_or(package, |(_, c)| c);
    let (group, artifact) = coordinate.split_once(':').unwrap_or((coordinate, ""));
    let tried: Vec<Tried> = entries
        .iter()
        .enumerate()
        .filter(|(i, entry)| {
            entry.allows(group, artifact)
                && !entries.iter().enumerate().any(|(j, other)| {
                    j != *i
                        && other
                            .exclusive
                            .as_ref()
                            .is_some_and(|f| f.allows(group, artifact))
                })
        })
        .filter(|(_, entry)| !entry.serves_nothing)
        .map(|(_, entry)| entry.tried.clone())
        .collect();
    crate::origins::tried_registry(&tried, package)
}

/// What the Gradle build `files` hold means for each of its lookups.
pub(crate) fn lookups(files: &Files) -> (Repositories, Option<Decider<'_>>) {
    let mut out = Repositories::default();
    let scan = match gradle::scan(files) {
        Ok(scan) => scan,
        Err(reason) => {
            out.close(reason);
            return (out, None);
        }
    };
    // Every repository is public: lookups go to the public repositories as
    // they always have.
    if !scan.private {
        return (out, None);
    }
    match model(files, &scan) {
        Ok(model) => (out, Some(Decider { files, model })),
        Err(reason) => {
            out.close(reason);
            (out, None)
        }
    }
}

/// Decides each Gradle dependency's registry from the build.
pub(crate) struct Decider<'a> {
    files: &'a Files,
    model: Model,
}

impl Decider<'_> {
    /// `dep`'s registry; `shared` for a version a variable holds, which any
    /// project may use.
    pub(crate) fn decide(
        &self,
        dep: &Dependency,
        shared: bool,
    ) -> Result<Option<Registry>, String> {
        let model = &self.model;
        let coordinate = split_package(&dep.package).map_or(dep.package.as_str(), |(_, c)| c);
        if !coordinate.contains(':') {
            return Err(format!("{} is no Maven coordinate", dep.package));
        }
        let package = dep.package.as_str();
        let plugin = dep.package.starts_with(&format!("{}|", gradle::PORTAL));
        let differ =
            || format!("projects of this build resolve {coordinate} from different repositories");
        let all: Vec<&Build> = model.builds.iter().collect();
        // The builds a file outside any build's own scripts serves.
        let serving = |path: &str| -> Vec<&Build> {
            let leaf = crate::roles::leaf(path);
            let folder = &path[..path.rfind('/').map_or(0, |i| i + 1)];
            let own = if leaf == "gradle.properties" {
                model.build(folder)
            } else if path.ends_with(".versions.toml") {
                folder
                    .strip_suffix("gradle/")
                    .and_then(|root| model.build(root))
            } else {
                None
            };
            // Another build may read a catalog by its file name.
            let named = model.builds.iter().any(|b| {
                Some(b.root.as_str()) != own.map(|o| o.root.as_str())
                    && b.settings.scripts.iter().any(|path| {
                        model.script(path).is_some_and(|s| {
                            s.tokens
                                .iter()
                                .any(|t| matches!(&t.tok, Tok::Str(Some(s)) if s.ends_with(leaf)))
                        })
                    })
            });
            match own {
                Some(own) if !named => vec![own],
                _ => all.clone(),
            }
        };
        let projects = |build: &Build| -> Vec<Result<Option<Registry>, String>> {
            let mut answers: Vec<_> = build
                .projects
                .iter()
                .map(|p| {
                    model
                        .project(build, Some(p))
                        .and_then(|e| decided(&e, package))
                })
                .collect();
            if build.root_project.is_none() {
                answers.push(
                    model
                        .project(build, None)
                        .and_then(|e| decided(&e, package)),
                );
            }
            answers
        };
        if plugin {
            let builds = match model.scripts.get(&dep.file) {
                _ if shared => all.clone(),
                Some(_) => model.owner(self.files, &dep.file).into_iter().collect(),
                None => serving(&dep.file),
            };
            let answers = builds
                .iter()
                .map(|b| model.plugins(b).and_then(|e| decided(&e, package)));
            return crate::origins::agreed(answers, differ);
        }
        if shared {
            let answers = all.iter().copied().flat_map(projects);
            return crate::origins::agreed(answers, differ);
        }
        let Some((kind, script)) = model.scripts.get(&dep.file) else {
            let answers = serving(&dep.file).into_iter().flat_map(projects);
            return crate::origins::agreed(answers, differ);
        };
        let Some(build) = model.owner(self.files, &dep.file) else {
            return Err(differ());
        };
        let context = script.context(dep.location.start);
        let one = |project: &str| {
            model
                .project(build, Some(project))
                .and_then(|e| decided(&e, package))
        };
        let answers: Vec<_> = if context.contains(&"buildscript") {
            let entries: Vec<Entry> = script.entries(Site::Buildscript).cloned().collect();
            vec![decided(&entries, package)]
        } else if *kind == Kind::Project && !context.contains(&"?") {
            // A project's `subprojects` block serves the projects below it,
            // its `allprojects` block those and itself.
            let below = model.descendants(build, &dep.file);
            let served: Vec<&str> = if context.contains(&"subprojects") {
                below
            } else if context.contains(&"allprojects") {
                std::iter::once(dep.file.as_str()).chain(below).collect()
            } else {
                vec![dep.file.as_str()]
            };
            if served.is_empty() {
                // Only projects without scripts of their own can use it.
                vec![
                    model
                        .scriptless_below(build, &dep.file)
                        .and_then(|e| decided(&e, package)),
                ]
            } else {
                served.into_iter().map(one).collect()
            }
        } else if matches!(kind, Kind::Project | Kind::Settings) {
            projects(build)
        } else {
            all.iter().copied().flat_map(projects).collect()
        };
        crate::origins::agreed(answers, differ)
    }
}
