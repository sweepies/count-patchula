//! `pyproject.toml` (PEP 621, PEP 735 groups, uv and Poetry tables) and
//! `.python-version`. `uv.lock` and `poetry.lock` resolve direct declarations.
use crate::*;
use toml_edit::{Document, Item, Value};

/// The name and the byte range of the version specifiers in one PEP 508
/// requirement. URL requirements and unversioned names have no specifier.
fn pep508(requirement: &str) -> Option<(&str, usize, usize)> {
    let name_end = requirement
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .unwrap_or(requirement.len());
    let name = &requirement[..name_end];
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return None;
    }
    let mut start = name_end;
    let skip = |at: usize| {
        at + requirement[at..]
            .find(|c: char| !c.is_whitespace())
            .unwrap_or_else(|| requirement.len() - at)
    };
    start = skip(start);
    if requirement[start..].starts_with('[') {
        start += requirement[start..].find(']')? + 1;
        start = skip(start);
    }
    let parenthesised = requirement[start..].starts_with('(');
    if parenthesised {
        start = skip(start + 1);
    }
    let rest = &requirement[start..];
    if !rest.starts_with(['=', '!', '<', '>', '~']) {
        return None;
    }
    let mut end = start + rest.find([';', ')']).unwrap_or(rest.len());
    end = start + requirement[start..end].trim_end().len();
    (end > start).then_some((name, start, end))
}

/// A lockfile's `[[package]]` versions by PEP 503 name: the first package
/// of each name, and its version when that package states one.
type LockIndex = std::collections::HashMap<String, Option<String>>;

/// The index of the lockfile `text`, parsed once however many projects
/// share it.
fn lock_index(text: &str) -> Result<LockIndex, String> {
    let lock = Document::parse(text).map_err(|e| toml_error(text, &e))?;
    let mut index = LockIndex::new();
    // uv and Poetry list `[[package]]`; a PEP 751 `pylock.toml` lists
    // `[[packages]]`.
    for package in ["package", "packages"]
        .into_iter()
        .filter_map(|key| lock.get(key).and_then(Item::as_array_of_tables))
        .flat_map(|packages| packages.iter())
    {
        if let Some(name) = package.get("name").and_then(Item::as_str) {
            index
                .entry(patchula_words::pep503(name))
                .or_insert_with(|| {
                    package
                        .get("version")
                        .and_then(Item::as_str)
                        .map(str::to_owned)
                });
        }
    }
    Ok(index)
}

fn resolved(lock: Option<&LockIndex>, package: &str) -> Option<String> {
    lock?.get(package)?.clone()
}

struct Scan<'a, 'b> {
    path: &'a str,
    text: &'a Lines<'b>,
    lock: Option<&'a LockIndex>,
    out: Vec<Dependency>,
    skipped: Vec<Skipped>,
}

/// Why a package from git, a path, a URL or a workspace member is skipped.
const NOT_FROM_AN_INDEX: &str = "comes from git, a path, a URL or a workspace member, not a package index, so it is not looked up on PyPI";

impl Scan<'_, '_> {
    /// Report a package that does not come from an index, at `at`.
    fn skip(&mut self, at: usize, name: &str) {
        self.skipped.push(Skipped {
            manager: Manager::Pyproject,
            file: self.path.into(),
            line: Some(self.text.line_column(at.min(self.text.len())).0),
            value: name.into(),
            reason: NOT_FROM_AN_INDEX.into(),
        });
    }
    /// PEP 508 strings, edited inside the TOML string at the specifier only.
    fn requirements(&mut self, values: Option<&Item>, pointer: &str, kind: DependencyKind) {
        let Some(array) = values.and_then(Item::as_array) else {
            return;
        };
        for (index, value) in array.iter().enumerate() {
            let (Value::String(string), Some(span)) = (value, value.span()) else {
                continue;
            };
            let raw = &self.text[span.clone()];
            // Escapes and multiline strings would shift offsets; skip them.
            let quote = raw.chars().next();
            if !matches!(quote, Some('"' | '\''))
                || raw.starts_with("\"\"\"")
                || raw.starts_with("'''")
                || (quote == Some('"') && raw.contains('\\'))
            {
                continue;
            }
            let requirement = string.value();
            if let Some(name) = crate::pypi::settings::direct_reference(requirement) {
                self.skip(span.start, &name);
                continue;
            }
            let Some((name, start, end)) = pep508(requirement) else {
                continue;
            };
            let offset = span.start + 1;
            let current = &requirement[start..end];
            let package = patchula_words::pep503(name);
            self.out.push(Dependency {
                cooldown: None,
                manager: Manager::Pyproject,
                file: self.path.into(),
                location: Location::new(
                    self.text,
                    offset + start,
                    offset + end,
                    format!("{pointer}/{index}"),
                ),
                form: EditForm::Scalar(Syntax::InnerToken),
                name: name.into(),
                resolved: resolved(self.lock, &package),
                package,
                kind,
                current: current.into(),
                digest: None,
                source: Source::Pypi,
                scheme: Scheme::Pep440,
                extract: None,
                lockfiles: Vec::new(),
                subpath: None,
                registry: None,
            });
        }
    }
    /// Poetry tables map names to a constraint string or a table with `version`.
    fn poetry(&mut self, table: Option<&Item>, pointer: &str, kind: DependencyKind) {
        let Some(table) = table.and_then(Item::as_table_like) else {
            return;
        };
        for (name, value) in table.iter() {
            if name == "python" {
                continue;
            }
            let version = if value.is_str() {
                Some(value)
            } else {
                if ["git", "path", "url", "file", "directory"]
                    .iter()
                    .any(|key| value.get(key).is_some())
                {
                    if let Some(span) = value.span() {
                        self.skip(span.start, name);
                    }
                    continue;
                }
                value.get("version")
            };
            let (Some(version), Some(current)) = (version, version.and_then(Item::as_str)) else {
                continue;
            };
            let Some(span) = version.span() else {
                continue;
            };
            if current.trim() == "*" {
                continue;
            }
            let package = patchula_words::pep503(name);
            self.out.push(Dependency {
                cooldown: None,
                manager: Manager::Pyproject,
                file: self.path.into(),
                location: Location::new(
                    self.text,
                    span.start,
                    span.end,
                    format!("{pointer}/{name}"),
                ),
                form: EditForm::Scalar(Syntax::Toml),
                name: name.into(),
                resolved: resolved(self.lock, &package),
                package,
                kind,
                current: current.into(),
                digest: None,
                source: Source::Pypi,
                scheme: Scheme::Poetry,
                extract: None,
                lockfiles: Vec::new(),
                subpath: None,
                registry: None,
            });
        }
    }
}

pub(super) fn extract(
    path: &str,
    text: &Lines<'_>,
    files: &Files,
    locks: &mut BTreeMap<String, Result<LockIndex, String>>,
    skipped: &mut Vec<Skipped>,
) -> Result<Vec<Dependency>, String> {
    if path.ends_with(".python-version") {
        return Ok(python_version(path, text));
    }
    if !path.ends_with("pyproject.toml") {
        return Ok(Vec::new());
    }
    let doc = Document::parse(text).map_err(|e| toml_error(text, &e))?;
    let discovery = crate::pypi::settings::discover(path, files);
    // The lockfile whose versions are the project's: its own, or its uv
    // workspace root's; a lock above belongs to another project.
    let lock = match discovery
        .resolved_lock
        .as_ref()
        .and_then(|lock| Some((lock, files.get(lock)?)))
    {
        Some((path, text)) => {
            let index = locks.entry(path.clone()).or_insert_with(|| {
                let text = text
                    .read()
                    .map_err(|_| "its lockfile, which the Count could not read".to_owned())?;
                lock_index(text)
            });
            Some(index.as_ref().map_err(Clone::clone)?)
        }
        None => None,
    };
    let mut scan = Scan {
        path,
        text,
        lock,
        out: Vec::new(),
        skipped: Vec::new(),
    };
    let project = doc.get("project");
    scan.requirements(
        project.and_then(|p| p.get("dependencies")),
        "/project/dependencies",
        DependencyKind::Production,
    );
    if let Some(extras) = project
        .and_then(|p| p.get("optional-dependencies"))
        .and_then(Item::as_table_like)
    {
        for (extra, values) in extras.iter() {
            scan.requirements(
                Some(values),
                &format!("/project/optional-dependencies/{extra}"),
                DependencyKind::Optional,
            );
        }
    }
    if let Some(groups) = doc.get("dependency-groups").and_then(Item::as_table_like) {
        for (group, values) in groups.iter() {
            scan.requirements(
                Some(values),
                &format!("/dependency-groups/{group}"),
                DependencyKind::Development,
            );
        }
    }
    let tool = doc.get("tool");
    let uv = tool.and_then(|t| t.get("uv"));
    for (key, kind) in [
        ("dev-dependencies", DependencyKind::Development),
        ("constraint-dependencies", DependencyKind::Production),
        ("override-dependencies", DependencyKind::Production),
    ] {
        scan.requirements(
            uv.and_then(|u| u.get(key)),
            &format!("/tool/uv/{key}"),
            kind,
        );
    }
    let poetry = tool.and_then(|t| t.get("poetry"));
    scan.poetry(
        poetry.and_then(|p| p.get("dependencies")),
        "/tool/poetry/dependencies",
        DependencyKind::Production,
    );
    scan.poetry(
        poetry.and_then(|p| p.get("dev-dependencies")),
        "/tool/poetry/dev-dependencies",
        DependencyKind::Development,
    );
    if let Some(groups) = poetry
        .and_then(|p| p.get("group"))
        .and_then(Item::as_table_like)
    {
        for (group, table) in groups.iter() {
            scan.poetry(
                table.get("dependencies"),
                &format!("/tool/poetry/group/{group}/dependencies"),
                DependencyKind::Development,
            );
        }
    }
    skipped.extend(origins::skipped(
        Manager::Pyproject,
        discovery.origins.assign(&mut scan.out, &crate::pypi::PYPI),
        NOT_FROM_AN_INDEX,
    ));
    skipped.extend(scan.skipped);
    Ok(scan.out)
}

/// `.python-version` pins CPython with a numeric version; names such as
/// `pypy3.10` or `system` are not CPython versions.
fn python_version(path: &str, text: &Lines<'_>) -> Vec<Dependency> {
    let Some(token) = text.split_whitespace().next() else {
        return Vec::new();
    };
    if !token
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return Vec::new();
    }
    let start = text.find(token).expect("token from text");
    vec![Dependency {
        cooldown: None,
        manager: Manager::Pyproject,
        file: path.into(),
        location: Location::new(text, start, start + token.len(), "/python".into()),
        form: EditForm::Scalar(Syntax::InnerToken),
        name: "python".into(),
        package: "python".into(),
        kind: DependencyKind::Toolchain,
        current: token.into(),
        resolved: Some(token.into()),
        digest: None,
        source: Source::Mise,
        scheme: Scheme::Loose,
        extract: None,
        lockfiles: Vec::new(),
        subpath: None,
        registry: None,
    }]
}

/// A TOML parse error without the source line toml_edit quotes, which may
/// hold an index URL's credentials.
fn toml_error(text: &str, error: &toml_edit::TomlError) -> String {
    let line = error
        .span()
        .and_then(|span| text.get(..span.start))
        .map_or(0, |before| before.matches('\n').count())
        + 1;
    format!("invalid TOML at line {line}: {}", error.message())
}

pub(crate) static DESCRIPTOR: Descriptor = Descriptor;

pub(crate) struct Descriptor;

impl crate::Ecosystem for Descriptor {
    fn proposing(&self, dep: &Dependency) -> Proposing {
        Proposing {
            lock: Lock {
                keeps_ranges: true,
                movable: dep.source == Source::Pypi,
                ..Proposing::BASE.lock
            },
            ..Proposing::BASE
        }
    }
    fn selected(&self, _config: &Config, path: &str) -> bool {
        use crate::roles::{POETRY_LOCK, PYPROJECT, PYTHON_VERSION, UV_LOCK};
        matches!(
            crate::roles::leaf(path),
            PYPROJECT | UV_LOCK | POETRY_LOCK | PYTHON_VERSION
        )
    }
    fn prepare<'a>(
        &self,
        _scanner: &'a Scanner,
        files: &'a Files,
        _shared: &'a Shared<'a>,
    ) -> Result<Prepared<'a>, String> {
        // Each lockfile parsed once, for every project it resolves.
        let mut locks = BTreeMap::new();
        Ok(Prepared::each(move |path, text, skipped| {
            extract(path, text, files, &mut locks, skipped)
        }))
    }
}
