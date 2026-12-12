//! Gradle: version catalogs (`libs.versions.toml`), literal coordinates and
//! plugin versions in Gradle scripts, and the wrapper distribution. Versions
//! held in variables are resolved by `gradle_vars`.
use crate::*;
use patchula_config::{join_package, split_package};
use regex::Regex;
use std::{collections::BTreeSet, sync::LazyLock};
use toml_edit::{Document, Item, Value};

const PORTAL: &str = "https://plugins.gradle.org/m2";

pub(super) fn plugin(id: &str) -> String {
    join_package(PORTAL, &format!("{id}:{id}.gradle.plugin"))
}
pub(super) fn maven(
    path: &str,
    text: &Lines<'_>,
    package: String,
    kind: DependencyKind,
    start: usize,
    version: &str,
    pointer: String,
) -> Dependency {
    Dependency {
        cooldown: None,
        manager: Manager::Gradle,
        file: path.into(),
        location: Location::new(text, start, start + version.len(), pointer),
        form: EditForm::Scalar(Syntax::Gradle),
        name: split_package(&package)
            .map_or(package.as_str(), |(_, c)| c)
            .to_string(),
        package,
        kind,
        current: version.into(),
        resolved: Some(version.into()),
        digest: None,
        source: Source::Maven,
        scheme: Scheme::Maven,
        extract: None,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
    }
}
/// Gradle dynamic and rich versions are not pins.
pub(super) fn literal(version: &str) -> bool {
    !version.is_empty()
        && version.starts_with(|c: char| c.is_ascii_digit())
        && !version.contains(['+', '$', ' ', '[', '(', ','])
}
/// The inner span of a TOML string value without escapes.
fn inner(text: &str, value: &Value) -> Option<(usize, String)> {
    let span = value.span()?;
    let raw = &text[span.clone()];
    let string = value.as_str()?;
    (matches!(raw.chars().next(), Some('"' | '\'')) && raw.len() == string.len() + 2)
        .then(|| (span.start + 1, string.to_string()))
}

fn catalog(path: &str, text: &Lines<'_>) -> Result<Vec<Dependency>, String> {
    let doc = Document::parse(text).map_err(|e| e.to_string())?;
    let versions = doc.get("versions").and_then(Item::as_table_like);
    let mut claimed = BTreeSet::new();
    let mut out = Vec::new();
    // A version.ref is edited in [versions], once, for its first user.
    let mut reference = |name: &str, package: String, kind, out: &mut Vec<Dependency>| {
        if !claimed.insert(name.to_string()) {
            return;
        }
        let Some(value) = versions.and_then(|v| v.get(name)).and_then(Item::as_value) else {
            return;
        };
        if let Some((start, version)) = inner(text, value).filter(|(_, v)| literal(v)) {
            out.push(maven(
                path,
                text,
                package,
                kind,
                start,
                &version,
                format!("/versions/{name}"),
            ));
        }
    };
    for (table, kind) in [
        ("libraries", DependencyKind::Production),
        ("plugins", DependencyKind::Build),
    ] {
        let Some(entries) = doc.get(table).and_then(Item::as_table_like) else {
            continue;
        };
        for (alias, entry) in entries.iter() {
            let pointer = format!("/{table}/{alias}");
            if let Some(value) = entry.as_value().filter(|v| v.is_str()) {
                // "group:artifact:version" or "plugin.id:version"
                let Some((start, coordinate)) = inner(text, value) else {
                    continue;
                };
                let Some((module, version)) = coordinate.rsplit_once(':') else {
                    continue;
                };
                if !literal(version) {
                    continue;
                }
                let package = if table == "plugins" {
                    plugin(module)
                } else if module.contains(':') {
                    module.to_string()
                } else {
                    continue;
                };
                out.push(maven(
                    path,
                    text,
                    package,
                    kind,
                    start + module.len() + 1,
                    version,
                    pointer,
                ));
                continue;
            }
            let package = if table == "plugins" {
                match entry.get("id").and_then(Item::as_str) {
                    Some(id) => plugin(id),
                    None => continue,
                }
            } else if let Some(module) = entry.get("module").and_then(Item::as_str) {
                module.to_string()
            } else if let (Some(group), Some(name)) = (
                entry.get("group").and_then(Item::as_str),
                entry.get("name").and_then(Item::as_str),
            ) {
                format!("{group}:{name}")
            } else {
                continue;
            };
            let Some(version) = entry.get("version") else {
                continue;
            };
            if let Some(name) = version.get("ref").and_then(Item::as_str) {
                reference(name, package, kind, &mut out);
            } else if let Some((start, v)) = version
                .as_value()
                .and_then(|v| inner(text, v))
                .filter(|(_, v)| literal(v))
            {
                out.push(maven(
                    path,
                    text,
                    package,
                    kind,
                    start,
                    &v,
                    format!("{pointer}/version"),
                ));
            }
        }
    }
    Ok(out)
}

fn script(path: &str, text: &Lines<'_>) -> Result<Vec<Dependency>, String> {
    // Commented-out declarations are not dependencies. Blanking keeps byte
    // offsets, so `text` still locates what `stripped` matches.
    let stripped = &without_comments(path, text).ok_or(UNLEXED)?;
    static COORDINATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"["']([A-Za-z0-9_.-]+):([A-Za-z0-9_.-]+):([0-9][A-Za-z0-9_.+-]*)["']"#)
            .expect("coordinate pattern")
    });
    static PLUGIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\bid\s*\(?\s*["']([A-Za-z0-9_.-]+)["']\s*\)?\s*version\s*\(?\s*["']([0-9][A-Za-z0-9_.+-]*)["']"#)
            .expect("plugin pattern")
    });
    static NOTATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\bgroup\s*[:=]\s*["']([A-Za-z0-9_.-]+)["']\s*,\s*name\s*[:=]\s*["']([A-Za-z0-9_.-]+)["']\s*,\s*version\s*[:=]\s*["']([0-9][A-Za-z0-9_.+-]*)["']"#)
            .expect("notation pattern")
    });
    let mut out = Vec::new();
    for c in NOTATION.captures_iter(stripped) {
        let version = c.get(3).unwrap();
        if literal(version.as_str()) {
            let package = format!("{}:{}", &c[1], &c[2]);
            out.push(maven(
                path,
                text,
                package.clone(),
                DependencyKind::Production,
                version.start(),
                version.as_str(),
                format!("/{package}"),
            ));
        }
    }
    for c in COORDINATE.captures_iter(stripped) {
        let version = c.get(3).unwrap();
        // A group and artifact name something; "2020-07-01T12:34:56Z" does not.
        let named = |s: &str| s.bytes().any(|b| b.is_ascii_alphabetic());
        if literal(version.as_str()) && named(&c[1]) && named(&c[2]) {
            let package = format!("{}:{}", &c[1], &c[2]);
            out.push(maven(
                path,
                text,
                package.clone(),
                DependencyKind::Production,
                version.start(),
                version.as_str(),
                format!("/{package}"),
            ));
        }
    }
    for c in PLUGIN.captures_iter(stripped) {
        let version = c.get(2).unwrap();
        if literal(version.as_str()) {
            out.push(maven(
                path,
                text,
                plugin(&c[1]),
                DependencyKind::Build,
                version.start(),
                version.as_str(),
                format!("/plugins/{}", &c[1]),
            ));
        }
    }
    Ok(out)
}

/// Why a build script the lexer cannot read is skipped.
pub(crate) const UNLEXED: &str =
    "a comment, string or template does not end, or braces do not balance";

/// The wrapper's distribution version. A recorded `distributionSha256Sum`
/// is refreshed by the lockfile runner from Gradle's published checksum.
fn wrapper(path: &str, text: &Lines<'_>) -> Vec<Dependency> {
    static DISTRIBUTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?m)^distributionUrl=.*/gradle-([0-9][0-9.]*(?:-rc-[0-9]+)?)-(?:bin|all)\.zip\s*$",
        )
        .expect("distribution pattern")
    });
    let Some(version) = DISTRIBUTION.captures(text).and_then(|c| c.get(1)) else {
        return Vec::new();
    };
    vec![Dependency {
        cooldown: None,
        manager: Manager::Gradle,
        file: path.into(),
        location: Location::new(
            text,
            version.start(),
            version.end(),
            "/distributionUrl".into(),
        ),
        form: EditForm::Scalar(Syntax::Gradle),
        name: "gradle".into(),
        package: "gradle".into(),
        kind: DependencyKind::Toolchain,
        current: version.as_str().into(),
        resolved: Some(version.as_str().into()),
        digest: None,
        source: Source::Mise,
        scheme: Scheme::Loose,
        extract: None,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
    }]
}

pub(super) fn selected(path: &str) -> bool {
    let leaf = crate::roles::leaf(path);
    // Under a source tree only main sources are build logic (such as
    // buildSrc/src/main/kotlin/*.gradle.kts); test resources and docs hold
    // fixtures that pin old versions on purpose.
    if let Some(index) = path
        .find("src/")
        .filter(|i| *i == 0 || path.as_bytes()[i - 1] == b'/')
        && !path[index..].starts_with("src/main/")
    {
        return false;
    }
    leaf.ends_with(".versions.toml") && path.contains("gradle/")
        || leaf.ends_with(".gradle")
        || leaf.ends_with(".gradle.kts")
        || leaf == "gradle.properties"
        || path.ends_with("gradle/wrapper/gradle-wrapper.properties")
}

pub(super) fn extract(path: &str, text: &Lines<'_>) -> Result<Vec<Dependency>, String> {
    if path.ends_with(".versions.toml") {
        catalog(path, text)
    } else if path.ends_with("gradle-wrapper.properties") {
        Ok(wrapper(path, text))
    } else if path.ends_with("gradle.properties") {
        // Properties are only versions through a reference; see gradle_vars.
        Ok(Vec::new())
    } else {
        script(path, text)
    }
}

/// Maven Central, Google's Maven repository and the Gradle Plugin Portal,
/// for `crate::origins`: the public repositories Maven lookups use.
pub(crate) const MAVEN_PUBLIC: crate::origins::Public = crate::origins::Public {
    source: Source::Maven,
    label: "https://repo.maven.apache.org/maven2",
    hosts: &[
        "repo.maven.apache.org",
        "repo1.maven.org",
        "maven.google.com",
        "dl.google.com",
        "plugins.gradle.org",
    ],
};

/// Identifiers that add a repository, or could, in Gradle build logic.
/// `mavenCentral()`, `google()`, `gradlePluginPortal()` and `jcenter()` add
/// public ones and are not among them.
const REPOSITORY_CALLS: [&str; 6] = [
    "maven",
    "ivy",
    "flatDir",
    "mavenLocal",
    "mavenRepo",
    "exclusiveContent",
];

/// Folders conventionally holding a Gradle build's own build logic, whose
/// Kotlin, Groovy and Java sources the Count reads for repositories.
const BUILD_LOGIC: [&str; 4] = [
    "buildSrc/",
    "build-logic/",
    "build-conventions/",
    "gradle/plugins/",
];

/// Whether `path` is a folder Gradle build logic conventionally lives in.
pub(crate) fn logic_folder(path: &str) -> bool {
    let path = format!("{}/", path.trim_end_matches('/'));
    BUILD_LOGIC
        .iter()
        .any(|dir| path == *dir || path.ends_with(&format!("/{dir}")))
}

/// Whether `path` is a source file build logic can be written in.
pub(crate) fn logic_source(path: &str) -> bool {
    let leaf = crate::roles::leaf(path);
    [".kt", ".kts", ".groovy", ".java", ".gradle"]
        .iter()
        .any(|suffix| leaf.ends_with(suffix))
}

/// Whether `path` is Gradle build logic the Count reads for repositories,
/// by its path alone: a script, or a source file in a build-logic folder.
/// Included builds elsewhere are read once the settings name them; see
/// `included_builds`.
pub(crate) fn build_logic(path: &str) -> bool {
    let leaf = crate::roles::leaf(path);
    // A build-logic folder at the root or after any `/`.
    let in_logic = || {
        BUILD_LOGIC.iter().any(|dir| {
            path.match_indices(dir)
                .any(|(at, _)| at == 0 || path.as_bytes()[at - 1] == b'/')
        })
    };
    ((leaf.ends_with(".gradle") || leaf.ends_with(".gradle.kts"))
        || logic_source(path) && in_logic())
        && !fixture(path)
}

/// Whether `path` is a source of build logic in an included build's folder:
/// a source file outside its test and resource source sets, whose sources
/// test the build logic rather than make it up.
fn included_logic(path: &str) -> bool {
    logic_source(path) && !fixture(path)
}

/// Whether `path` is in a source set's test or resource folder, where
/// build scripts are fixtures rather than the build's own: under
/// `src/<set>/` for a set named for tests, or `src/<set>/resources/` for
/// any set but `main`. A project that only lives in a folder named `src`
/// is not.
fn fixture(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    parts.windows(3).any(|window| {
        let [src, set, next] = window else {
            return false;
        };
        *src == "src" && *set != "main" && (test_set(set) || *next == "resources")
    })
}

/// Whether a source set is named for tests: `test`, `testFixtures`,
/// `functionalTest`, `integration-test`, `functional_tests`; not `latest`
/// or `contest`.
pub(crate) fn test_set(set: &str) -> bool {
    set.starts_with("test")
        || set.contains("Test")
        || set
            .split(['-', '_'])
            .any(|word| matches!(word, "test" | "tests"))
}

/// The folder an `includeBuild` in the settings script at `settings` names,
/// as a path prefix; none when it leaves the repository.
fn included_folder(settings: &str, named: &str) -> Option<String> {
    let mut parts: Vec<&str> = settings.split('/').collect();
    parts.pop();
    for part in named.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| format!("{}/", parts.join("/")))
}

/// What one piece of build logic points Gradle at besides itself.
enum Reference {
    /// A build it includes, as a folder prefix; none when the Count cannot
    /// resolve its name, such as one built from a template or a call.
    Build(Option<String>),
    /// A script it applies, as a repository path; none when the Count
    /// cannot resolve it, such as a URL or a computed name.
    Script(Option<String>),
}

/// The identifier ending just before `at` in `code`, past spaces and `(`.
fn word_before(code: &str, at: usize) -> &str {
    let head = code[..at].trim_end_matches(|c: char| c.is_whitespace() || c == '(');
    let start = head
        .char_indices()
        .rev()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
        .map_or(0, |(i, c)| i + c.len_utf8());
    &head[start..]
}

/// The string right after `end` in `code`, past spaces and `separators`.
fn string_after<'s>(
    code: &str,
    strings: &'s [(usize, String)],
    end: usize,
    separators: &[u8],
) -> Option<&'s str> {
    strings
        .iter()
        .find(|(at, _)| {
            *at >= end
                && code[end..*at]
                    .bytes()
                    .all(|b| b.is_ascii_whitespace() || separators.contains(&b))
        })
        .map(|(_, string)| string.as_str())
}

/// The folder of the build `path` belongs to: the nearest folder at or
/// above it with a settings script, as a path prefix.
fn root_folder(files: &Files, path: &str) -> Option<String> {
    // `buildSrc` is a build of its own, for its own scripts; its plugins
    // run in the main build.
    if let Some(at) = path
        .find("buildSrc/")
        .filter(|at| *at == 0 || path.as_bytes()[at - 1] == b'/')
    {
        let rest = &path[at + "buildSrc/".len()..];
        if !rest.contains('/')
            && (rest.starts_with("build.gradle") || rest.starts_with("settings.gradle"))
        {
            return Some(path[..at + "buildSrc/".len()].to_owned());
        }
    }
    let mut dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    loop {
        if ["settings.gradle", "settings.gradle.kts"]
            .iter()
            .any(|name| files.contains_key(&format!("{dir}{name}")))
        {
            return Some(dir.to_owned());
        }
        if dir.is_empty() {
            return None;
        }
        let parent = dir.trim_end_matches('/');
        dir = &parent[..parent.rfind('/').map_or(0, |i| i + 1)];
    }
}

/// The script an `apply from` ending at `end` applies, as a repository
/// path: a plain string, a project's or the root project's `file(…)`, or a
/// string starting with the project's or root project's folder (`$rootDir`,
/// `${rootDir}`, `$projectDir`, `${projectDir}`); none for anything else.
fn applied_script(
    files: &Files,
    path: &str,
    text: &str,
    code: &str,
    strings: &[(usize, String)],
    end: usize,
) -> Option<String> {
    let (start, literal) = strings.iter().find(|(at, _)| *at >= end)?;
    let between: String = code[end..*start].split_whitespace().collect();
    let between = between.trim_start_matches([':', '=', '(']);
    let mut root = match between {
        "" | "file(" | "project.file(" => false,
        "rootProject.file(" => true,
        _ => return None,
    };
    let raw = text.get(start + 1..)?;
    if text[*start..].starts_with("\"\"\"") || text[*start..].starts_with("'''") {
        return None;
    }
    let mut tail = literal.as_str();
    for (prefix, folded, at_root) in [
        ("${rootDir}/", "$/", true),
        ("${rootProject.rootDir}/", "$/", true),
        ("${projectDir}/", "$/", false),
        ("$rootDir/", "$rootDir/", true),
        ("$projectDir/", "$projectDir/", false),
    ] {
        if raw.starts_with(prefix) {
            tail = literal.strip_prefix(folded)?;
            root = at_root;
            break;
        }
    }
    if tail.contains('$') || tail.contains("://") {
        return None;
    }
    let resolve = |base: &str| {
        included_folder(&format!("{base}x"), tail).map(|f| f.trim_end_matches('/').to_owned())
    };
    if root {
        return resolve(&root_folder(files, path)?);
    }
    // Relative to the project's folder: a build or settings script's own;
    // for a script another applies, either its own folder or the build's,
    // which must not name two different files.
    let own = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    let leaf = crate::roles::leaf(path);
    if leaf.starts_with("build.gradle") || leaf.starts_with("settings.gradle") {
        return resolve(own);
    }
    let mut candidates: Vec<String> = [Some(own.to_owned()), root_folder(files, path)]
        .into_iter()
        .flatten()
        .filter_map(|base| resolve(&base))
        .collect();
    candidates.dedup();
    let existing: Vec<&String> = candidates
        .iter()
        .filter(|c| files.contains_key(*c))
        .collect();
    match existing.as_slice() {
        [one] => Some((*one).clone()),
        [] => candidates.into_iter().next(),
        _ => None,
    }
}

/// The builds and scripts the build logic at `path` names. Settings name
/// included builds relative to their own folder; anywhere else the Count
/// does not resolve them.
fn references(
    files: &Files,
    path: &str,
    text: &str,
    code: &str,
    strings: &[(usize, String)],
) -> Vec<Reference> {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = code.as_bytes();
    let leaf = crate::roles::leaf(path);
    let settings = matches!(leaf, "settings.gradle" | "settings.gradle.kts");
    let plain = |s: &str| !s.contains('$') && !s.contains("://");
    let mut out = Vec::new();
    for (name, at) in ["includeBuild", "from"]
        .iter()
        .flat_map(|name| code.match_indices(name).map(move |(at, _)| (*name, at)))
    {
        let end = at + name.len();
        if (at > 0 && word(bytes[at - 1])) || bytes.get(end).is_some_and(|b| word(*b)) {
            continue;
        }
        match name {
            "includeBuild" => {
                let named = string_after(code, strings, end, b"(").filter(|s| plain(s));
                let folder = named
                    .filter(|_| settings)
                    .and_then(|named| included_folder(path, named));
                out.push(Reference::Build(folder));
            }
            _ if word_before(code, at) == "apply" => {
                let script = applied_script(files, path, text, code, strings, end);
                out.push(Reference::Script(script));
            }
            _ => {}
        }
    }
    // An `apply` whose line names `from` any other way, such as
    // `apply(mapOf("from" to …))` or `apply to: p, from: …`, applies a
    // script the Count does not follow.
    for (at, _) in code.match_indices("apply") {
        let end = at + "apply".len();
        if (at > 0 && word(bytes[at - 1])) || bytes.get(end).is_some_and(|b| word(*b)) {
            continue;
        }
        // A call of Gradle's `apply`, not a method of that name on an
        // object (`.apply { … }`) or its definition.
        let before = code[..at].trim_end();
        let next = code[end..].trim_start().bytes().next();
        if before.ends_with('.')
            || ["fun", "def", "void"].iter().any(|w| before.ends_with(w))
            || next == Some(b'{')
        {
            continue;
        }
        let line_end = code[end..].find('\n').map_or(code.len(), |n| end + n);
        let line = &code[end..line_end];
        let direct = line
            .trim_start_matches(|c: char| c.is_whitespace() || c == '(')
            .starts_with("from");
        let named_from = line.match_indices("from").any(|(n, _)| {
            let b = line.as_bytes();
            !(n > 0 && word(b[n - 1])) && !b.get(n + 4).is_some_and(|c| word(*c))
        }) || strings
            .iter()
            .any(|(start, s)| *start >= end && *start < line_end && s == "from");
        if named_from && !direct {
            out.push(Reference::Script(None));
        }
    }
    out
}

/// The files the build logic among `files` names that the Count must read
/// too: the sources of included builds and scripts applied by name.
pub(crate) fn wanted(files: &Files) -> (Vec<String>, Vec<String>) {
    let mut builds = Vec::new();
    let mut scripts = Vec::new();
    for (path, text) in files.iter().filter(|(path, _)| logic_source(path)) {
        // An unread script names nothing more to read; `private_repositories`
        // fails its lookups.
        let Ok(text) = text.read() else {
            continue;
        };
        let Some((code, strings)) = code(path, text) else {
            continue;
        };
        for reference in references(files, path, text, &code, &strings) {
            match reference {
                Reference::Build(Some(folder)) => builds.push(folder),
                Reference::Script(Some(script)) => scripts.push(script),
                _ => {}
            }
        }
    }
    (builds, scripts)
}

/// A lexer for Groovy and Kotlin build logic: comments and the literal text
/// of strings blanked, keeping offsets, while code inside `${ … }`
/// templates stays code, so it is scanned like any other.
struct Lexer<'a> {
    bytes: &'a [u8],
    out: Vec<u8>,
    /// The text with only comments blanked, from the same pass, so both
    /// views agree on where every comment and string is.
    kept: Vec<u8>,
    /// Each string's start and literal text, with `$` standing for each
    /// template.
    strings: Vec<(usize, String)>,
    /// Kotlin: raw strings take no escapes, and backticks quote names.
    kotlin: bool,
    /// Java: strings hold no templates, and there are no slashy strings.
    java: bool,
    /// How many `${ … }` templates enclose the lexer now. Each costs stack,
    /// so text nested deeper than [`MAX_NESTING`] does not lex.
    nesting: usize,
}

/// The deepest templates may nest: far past real build logic, and well within
/// the stack.
const MAX_NESTING: usize = 32;

impl Lexer<'_> {
    /// Blank a comment in both views.
    fn blank(&mut self, from: usize, to: usize) {
        for out in [&mut self.out, &mut self.kept] {
            for b in &mut out[from..to] {
                if *b != b'\n' {
                    *b = b' ';
                }
            }
        }
    }
    /// Blank part of a string, or a quoted name, in the code view only.
    fn blank_literal(&mut self, from: usize, to: usize) {
        for b in &mut self.out[from..to] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    }

    /// Code from `i`: to the end, or, in a template, past the `}` that
    /// closes it. None when a comment, string or template does not end.
    fn code(&mut self, i: usize, template: bool) -> Option<usize> {
        if !template {
            return self.code_in(i, false);
        }
        if self.nesting >= MAX_NESTING {
            return None;
        }
        self.nesting += 1;
        let end = self.code_in(i, true);
        self.nesting -= 1;
        end
    }

    fn code_in(&mut self, mut i: usize, template: bool) -> Option<usize> {
        let bytes = self.bytes;
        let mut depth = 0usize;
        while i < bytes.len() {
            let rest = &bytes[i..];
            if rest.starts_with(b"//") {
                let end = rest
                    .iter()
                    .position(|b| *b == b'\n')
                    .map_or(bytes.len(), |n| i + n);
                self.blank(i, end);
                i = end;
            } else if rest.starts_with(b"/*") {
                let end = i + 2 + rest[2..].windows(2).position(|w| w == b"*/")? + 2;
                self.blank(i, end);
                i = end;
            } else if rest.starts_with(b"\"\"\"") || rest.starts_with(b"'''") {
                i = self.string(i, 3)?;
            } else if matches!(rest[0], b'"' | b'\'') {
                i = self.string(i, 1)?;
            } else if self.kotlin && rest[0] == b'`' {
                // A name in backticks: one a plain name could be, such as
                // `maven`, stays code; any other, such as the plugin
                // `maven-publish`, is blanked.
                let end = i + 1 + rest[1..].iter().position(|b| matches!(b, b'`' | b'\n'))?;
                if bytes[end] != b'`' {
                    return None;
                }
                let name = &bytes[i + 1..end];
                let plain = name
                    .first()
                    .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
                    && name.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_');
                if plain {
                    self.blank_literal(i, i + 1);
                    self.blank_literal(end, end + 1);
                } else {
                    self.blank_literal(i, end + 1);
                }
                i = end + 1;
            } else if !self.java && rest.starts_with(b"$/") {
                i = self.slashy(i, b"$/", b"/$")?;
            } else if !self.java && rest[0] == b'/' && self.slashy_starts(i) {
                i = self.slashy(i, b"/", b"/")?;
            } else {
                match rest[0] {
                    b'{' => depth += 1,
                    b'}' if template && depth == 0 => return Some(i + 1),
                    b'}' => depth = depth.checked_sub(1)?,
                    _ => {}
                }
                i += 1;
            }
        }
        // The end of the text ends the code only outside templates, with every
        // brace closed.
        (!template && depth == 0).then_some(bytes.len())
    }

    /// Whether a `/` at `i` opens a Groovy slashy string rather than
    /// dividing: where an expression is expected, before anything but a
    /// comment or a space.
    fn slashy_starts(&self, i: usize) -> bool {
        let next = self.bytes.get(i + 1).copied().unwrap_or(b' ');
        let before = self.out[..i]
            .iter()
            .rev()
            .find(|b| !b.is_ascii_whitespace())
            .copied();
        // Or after a keyword that takes an expression, as in `return /re/`.
        let word: Vec<u8> = self.out[..i]
            .iter()
            .rev()
            .skip_while(|b| b.is_ascii_whitespace())
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
            .copied()
            .collect();
        let keyword = [
            &b"return"[..],
            b"println",
            b"print",
            b"assert",
            b"case",
            b"in",
            b"throw",
            b"yield",
            b"else",
            b"do",
        ]
        .iter()
        .any(|k| word.iter().rev().eq(k.iter()));
        !matches!(next, b'/' | b'*')
            && !next.is_ascii_whitespace()
            && (keyword || before.is_none_or(|b| b"=~(,:[{}!&|?;+-*/%^<>".contains(&b)))
    }

    /// A Groovy slashy (`/…/`) or dollar-slashy (`$/…/$`) string from
    /// `start`; past its end. Its text is blanked, and its `${ … }`
    /// templates stay code.
    fn slashy(&mut self, start: usize, open: &[u8], close: &[u8]) -> Option<usize> {
        let bytes = self.bytes;
        let mut literal = Vec::new();
        let mut i = start + open.len();
        loop {
            if i >= bytes.len() {
                return None;
            }
            if bytes[i..].starts_with(close) {
                self.strings
                    .push((start, String::from_utf8_lossy(&literal).into_owned()));
                return Some(i + close.len());
            }
            let escape: &[u8] = if open == b"/" { b"\\/" } else { b"$/" };
            if bytes[i..].starts_with(escape) || (open != b"/" && bytes[i..].starts_with(b"$$")) {
                literal.extend_from_slice(&bytes[i..i + 2]);
                self.blank_literal(i, i + 2);
                i += 2;
            } else if bytes[i..].starts_with(b"${") {
                self.blank_literal(i, i + 2);
                let end = self.code(i + 2, true)?;
                self.blank_literal(end - 1, end);
                i = end;
            } else {
                literal.push(bytes[i]);
                self.blank_literal(i, i + 1);
                i += 1;
            }
        }
    }

    /// The string starting at `start` with a quote `width` long; past its
    /// end. Double-quoted strings hold `${ … }` templates; single-quoted
    /// ones (Groovy strings, Kotlin characters) do not.
    fn string(&mut self, start: usize, width: usize) -> Option<usize> {
        let bytes = self.bytes;
        let quote = &bytes[start..start + width];
        let templates = quote[0] == b'"' && !self.java;
        let mut literal = Vec::new();
        let mut i = start + width;
        loop {
            if i >= bytes.len() || (width == 1 && bytes[i] == b'\n') {
                return None;
            }
            if bytes[i..].starts_with(quote) {
                self.strings
                    .push((start, String::from_utf8_lossy(&literal).into_owned()));
                return Some(i + width);
            }
            let raw = self.kotlin && width == 3;
            if bytes[i] == b'\\' && !raw && i + 1 < bytes.len() {
                literal.extend_from_slice(&bytes[i..i + 2]);
                self.blank_literal(i, i + 2);
                i += 2;
            } else if templates && bytes[i..].starts_with(b"${") {
                // The template's code stays; its braces are the template's.
                literal.push(b'$');
                self.blank_literal(i, i + 2);
                let end = self.code(i + 2, true)?;
                self.blank_literal(end - 1, end);
                i = end;
            } else {
                literal.push(bytes[i]);
                self.blank_literal(i, i + 1);
                i += 1;
            }
        }
    }
}

/// Code with comments and the literal text of strings blanked, keeping
/// offsets, and the strings' literal text with where they start; none when
/// a comment, string or template does not end, or braces do not balance.
fn code(path: &str, text: &str) -> Option<(String, Vec<(usize, String)>)> {
    let mut lexer = Lexer {
        bytes: text.as_bytes(),
        out: text.as_bytes().to_vec(),
        kept: text.as_bytes().to_vec(),
        strings: Vec::new(),
        kotlin: path.ends_with(".kt") || path.ends_with(".kts"),
        java: path.ends_with(".java"),
        nesting: 0,
    };
    lexer.code(0, false)?;
    // Blanking replaced whole bytes, so a multi-byte character inside a
    // string becomes spaces and the rest stays as it was.
    let code = String::from_utf8(lexer.out).ok()?;
    Some((code, lexer.strings))
}

/// `text` with only its comments blanked, keeping offsets and strings, for
/// the readers that match declarations inside strings; none when a comment,
/// string or template does not end, or braces do not balance.
pub(crate) fn without_comments(path: &str, text: &str) -> Option<String> {
    let mut lexer = Lexer {
        bytes: text.as_bytes(),
        out: text.as_bytes().to_vec(),
        kept: text.as_bytes().to_vec(),
        strings: Vec::new(),
        kotlin: path.ends_with(".kt") || path.ends_with(".kts"),
        java: path.ends_with(".java"),
        nesting: 0,
    };
    lexer.code(0, false)?;
    String::from_utf8(lexer.kept).ok()
}

/// `code` with each `publishing { … }` block blanked, since it says where
/// the build publishes, not where it resolves from; none when braces do not
/// balance.
fn without_publishing(code: &str) -> Option<String> {
    let bytes = code.as_bytes();
    let mut out = bytes.to_vec();
    let mut depth = 0i64;
    for b in bytes {
        match b {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return None;
        }
    }
    if depth != 0 {
        return None;
    }
    let mut from = 0;
    while let Some(at) = code[from..].find("publishing") {
        let start = from + at;
        let end = start + "publishing".len();
        from = end;
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        if (start > 0 && word(bytes[start - 1])) || bytes.get(end).is_some_and(|b| word(*b)) {
            continue;
        }
        let Some(open) = code[end..]
            .find(|c: char| !c.is_whitespace())
            .map(|n| end + n)
        else {
            continue;
        };
        if bytes[open] != b'{' {
            continue;
        }
        let mut depth = 0;
        let mut close = open;
        for (n, b) in bytes[open..].iter().enumerate() {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        close = open + n;
                        break;
                    }
                }
                _ => {}
            }
        }
        for b in &mut out[start..=close] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
        from = close + 1;
    }
    String::from_utf8(out).ok()
}

/// The index of the first byte at or after `i` that is not whitespace.
fn skip_ws(code: &str, mut i: usize) -> usize {
    while code
        .as_bytes()
        .get(i)
        .is_some_and(|b| b.is_ascii_whitespace())
    {
        i += 1;
    }
    i
}

/// Whether the word at `start` begins a statement: only spaces and tabs
/// stand between it and the start of the file, a line or a `;`.
fn statement_start(bytes: &[u8], start: usize) -> bool {
    let before = bytes[..start]
        .iter()
        .rposition(|b| !matches!(b, b' ' | b'\t' | b'\r'));
    before.is_none_or(|at| matches!(bytes[at], b'\n' | b';'))
}

/// Where a `package` or `import` keyword ending at `end` stops, when the
/// rest of its statement is only a qualified name, with `static`, `as` and
/// an alias or a `*` (`import static a.b.C.*`, `import a.b.C as D`); none
/// when anything else follows, such as a call `import(…)` in Kotlin, where
/// `import` is a soft keyword.
fn qualified_statement(bytes: &[u8], end: usize) -> Option<usize> {
    if !bytes.get(end).is_some_and(|b| matches!(b, b' ' | b'\t')) {
        return None;
    }
    let stop = (end..bytes.len())
        .find(|&j| matches!(bytes[j], b';' | b'\n'))
        .unwrap_or(bytes.len());
    let name = &bytes[end..stop];
    (name.iter().any(u8::is_ascii_alphabetic)
        && name.iter().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'*' | b' ' | b'\t' | b'\r')
        }))
    .then_some(stop)
}

/// Whether the word from `start` to `end` is a segment of a qualified name
/// rather than a call: a qualifier, followed by `.` (`org.apache.maven.X`),
/// or the last segment after a `.` with nothing a call takes after it
/// (`…kafka.maven;`). A call after a `.` with a block, arguments or a
/// command argument (`repositories.maven { … }`,
/// `repositories.flatDir dirs: …`) is not one.
fn name_segment(code: &str, start: usize, end: usize) -> bool {
    let bytes = code.as_bytes();
    let next = skip_ws(code, end);
    if bytes.get(next) == Some(&b'.') && bytes.get(next + 1) != Some(&b'.') {
        return true;
    }
    let after_dot = bytes[..start]
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .is_some_and(|at| bytes[at] == b'.');
    after_dot && bytes.get(next).is_none_or(|b| b";),]}>".contains(b))
}

/// The index just past the bracket at `open` (`{` or `(`); none when it
/// never closes. Strings and comments are blanked in `code`, so plain
/// counting finds the match.
fn matching(code: &str, open: usize) -> Option<usize> {
    let (left, right) = match code.as_bytes()[open] {
        b'{' => (b'{', b'}'),
        b'(' => (b'(', b')'),
        _ => return None,
    };
    let mut depth = 0usize;
    for (n, b) in code.as_bytes()[open..].iter().enumerate() {
        match b {
            _ if *b == left => depth += 1,
            _ if *b == right => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + n + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// The literal of the string starting at `at`, when one does.
fn string_at(strings: &[(usize, String)], at: usize) -> Option<&str> {
    strings
        .iter()
        .find(|(start, _)| *start == at)
        .map(|(_, s)| s.as_str())
}

/// Calls that name a public repository: `mavenCentral()`, `google()`,
/// `gradlePluginPortal()` and `jcenter()`. Given a body —
/// `mavenCentral { url = "…" }` — they name one the Count does not read.
const PUBLIC_REPOS: [&str; 4] = ["mavenCentral", "google", "gradlePluginPortal", "jcenter"];

/// Whether the `repositories` call ending at `end` mutates the handler —
/// `repositories.all { … }`, `repositories.add(…)` — which the Count does
/// not read.
fn handler_mutation(code: &str, end: usize) -> bool {
    let bytes = code.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    if bytes.get(skip_ws(code, end)) != Some(&b'.') {
        return false;
    }
    let j = skip_ws(code, skip_ws(code, end) + 1);
    let e = (j..code.len())
        .find(|&k| !word(bytes[k]))
        .unwrap_or(code.len());
    matches!(&code[j..e], "all" | "add" | "addAll")
}

/// The address a repository call names, for the warning that says why the
/// build's lookups fail: the literal a `url` or `setUrl` statement gives
/// in its argument list or block — `url = "…"`, `setUrl("…")`,
/// `url = uri("…")` — `maven "…"` bare, or the one literal an argument
/// list holds, as `maven("…")`. `None` when the Count reads no address
/// there; the lookups fail either way.
fn repo_url(code: &str, strings: &[(usize, String)], end: usize) -> Option<String> {
    let bytes = code.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = skip_ws(code, end);
    if matches!(bytes.get(i), Some(b'"' | b'\'')) {
        return string_at(strings, i)
            .filter(|url| !url.contains('$'))
            .map(str::to_owned);
    }
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    if bytes.get(i) == Some(&b'(') {
        let close = matching(code, i)?;
        ranges.push(i + 1..close - 1);
        i = skip_ws(code, close);
    }
    if bytes.get(i) == Some(&b'{') {
        let close = matching(code, i)?;
        ranges.push(i + 1..close - 1);
    }
    if ranges.is_empty() {
        return None;
    }
    for range in &ranges {
        let mut j = range.start;
        while j < range.end {
            if !word(bytes[j]) || (j > range.start && word(bytes[j - 1])) {
                j += 1;
                continue;
            }
            let e = (j..range.end)
                .find(|&k| !word(bytes[k]))
                .unwrap_or(range.end);
            if matches!(&code[j..e], "url" | "setUrl") {
                let mut k = skip_ws(code, e);
                if matches!(bytes.get(k), Some(b'=' | b':' | b'(')) {
                    k = skip_ws(code, k + 1);
                }
                // `url = uri("…")` and `setUrl(uri("…"))`.
                if code[k..].starts_with("uri") && !bytes.get(k + 3).is_some_and(|b| word(*b)) {
                    k = skip_ws(code, k + 3);
                    if bytes.get(k) == Some(&b'(') {
                        k = skip_ws(code, k + 1);
                    }
                }
                if let Some(url) = string_at(strings, k).filter(|url| !url.contains('$')) {
                    return Some(url.to_owned());
                }
            }
            j = e;
        }
    }
    // `maven("…")`: the one literal a lone argument list holds.
    let [range] = ranges.as_slice() else {
        return None;
    };
    if bytes[range.start - 1] != b'(' {
        return None;
    }
    let mut in_range = strings.iter().filter(|(at, _)| range.contains(at));
    let (Some((at, url)), None) = (in_range.next(), in_range.next()) else {
        return None;
    };
    let past = code[*at + 1..range.end]
        .find(bytes[*at] as char)
        .map(|n| at + n + 2)
        .unwrap_or(range.end);
    (code[range.start..*at].trim().is_empty()
        && code[past..range.end].trim().is_empty()
        && !url.contains('$'))
    .then(|| url.clone())
}

/// Why a repository call ending at `end` in `path` fails the build's
/// lookups: the address it names where the Count reads one, redacted.
fn repository_reason(code: &str, strings: &[(usize, String)], end: usize, path: &str) -> String {
    match repo_url(code, strings, end) {
        Some(url) => format!(
            "a repository in {path} at {}",
            patchula_mise::redacted(&url)
        ),
        None => format!("a repository {path} may add"),
    }
}

/// Why a Gradle build's Maven lookups cannot be taken to be public, and
/// the warnings that say so once per build: build logic that could add a
/// repository besides Maven Central, Google's and the Gradle Plugin
/// Portal, a build it includes or a script it applies that the Count does
/// not read, or a file it cannot read. Gradle tries repositories in order
/// and filters them by content; the Count does not follow that, so any
/// other repository anywhere — however it is filtered — makes every
/// lookup fail.
///
/// Build logic is read from the scripts and build-logic folders, then from
/// what they include and apply, until nothing new is named.
pub(crate) fn private_repositories(files: &Files) -> Option<crate::origins::Repositories> {
    let mut out = crate::origins::Repositories::default();
    let mut queue: Vec<&str> = files
        .keys()
        .filter(|path| build_logic(path))
        .map(String::as_str)
        .collect();
    let mut seen: BTreeSet<&str> = queue.iter().copied().collect();
    while let Some(path) = queue.pop() {
        let text = match files[path].read() {
            Ok(text) => text,
            Err(unread) => {
                out.close(unread.reason(path));
                return Some(out);
            }
        };
        let unread = || format!("build logic in {path} the Count cannot read");
        let Some((code, strings)) = code(path, text) else {
            out.close(unread());
            return Some(out);
        };
        let Some(code) = without_publishing(&code) else {
            out.close(unread());
            return Some(out);
        };
        for reference in references(files, path, text, &code, &strings) {
            let named: Vec<&str> = match reference {
                Reference::Build(Some(folder)) => files
                    .keys()
                    .filter(|p| p.starts_with(folder.as_str()) && included_logic(p))
                    .map(String::as_str)
                    .collect(),
                Reference::Script(Some(script)) => files
                    .get_key_value(&script)
                    .map(|(p, _)| p.as_str())
                    .into_iter()
                    .collect(),
                Reference::Build(None) | Reference::Script(None) => Vec::new(),
            };
            if named.is_empty() {
                out.close(format!(
                    "a build or script {path} names, which the Count does not read"
                ));
                return Some(out);
            }
            for next in named {
                if seen.insert(next) {
                    queue.push(next);
                }
            }
        }
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let bytes = code.as_bytes();
        let len = bytes.len();
        let mut i = 0;
        while i < len {
            if !word(bytes[i]) || (i > 0 && word(bytes[i - 1])) {
                i += 1;
                continue;
            }
            let end = (i..len).find(|&j| !word(bytes[j])).unwrap_or(len);
            let token = &code[i..end];
            // `package` and `import` statements name packages and types,
            // such as `org.apache.maven.plugin`, never a repository.
            if matches!(token, "package" | "import")
                && statement_start(bytes, i)
                && let Some(stop) = qualified_statement(bytes, end)
            {
                i = stop;
                continue;
            }
            if REPOSITORY_CALLS.contains(&token) && !name_segment(&code, i, end) {
                out.close(repository_reason(&code, &strings, end, path));
            } else if PUBLIC_REPOS.contains(&token) {
                // `mavenCentral { url = "…" }` configures a repository the
                // Count does not read; the bare `mavenCentral()` calls
                // stay public.
                if bytes.get(skip_ws(&code, end)) == Some(&b'{') {
                    out.close(format!("a repository in {path} the Count does not read"));
                }
            } else if token.contains("ArtifactRepository")
                || token.contains("RepositoryHandler")
                || token == "repositories" && handler_mutation(&code, end)
            {
                out.close(format!("a repository {path} may add"));
            }
            i = end;
        }
        // A repository call by a quoted name, as Groovy allows:
        // `'maven' { … }`.
        for (at, string) in &strings {
            let after = at + string.len() + 2;
            let next = code
                .get(after..)
                .and_then(|rest| rest.trim_start().bytes().next());
            if REPOSITORY_CALLS.contains(&string.as_str()) && matches!(next, Some(b'{' | b'('))
                || PUBLIC_REPOS.contains(&string.as_str()) && next == Some(b'{')
            {
                out.close(repository_reason(&code, &strings, after, path));
            }
        }
    }
    out.any().then_some(out)
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, _dep: &Dependency) -> Proposing {
        Proposing::BASE
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        selected(path)
    }
    fn more<'a>(&self, _config: &Config, files: &'a Files) -> Option<crate::PathPredicate<'a>> {
        let (included, applied) = wanted(files);
        Some(Box::new(move |path| {
            included_logic(path)
                && included
                    .iter()
                    .any(|folder| path.starts_with(folder.as_str()))
                || applied.iter().any(|script| script == path)
        }))
    }
    fn prepare<'a>(
        &self,
        scanner: &'a Scanner,
        files: &'a Files,
        _shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        Ok(Prepared::per_file(extract).with_finish(move |out| {
            match gradle_vars::extract(files, |path| scanner.selected(Manager::Gradle, path)) {
                Ok(dependencies) => out.dependencies.extend(dependencies),
                Err(warning) => out.warnings.push(warning),
            }
            if let Some(repositories) = private_repositories(files) {
                repositories.apply(Manager::Gradle, out);
            }
            Ok(())
        }))
    }
}
