//! Which values a Helm chart in the repository reads, so that a values file
//! gains a field, such as an image's `digest`, only when the chart beside it
//! uses that field. A chart whose `values.schema.json` rejects unknown keys
//! fails `helm install` on a field it does not declare, and one whose
//! templates never read the field deploys without it.
//!
//! Templates are not rendered. A field counts as read when the chart's own
//! `values.yaml` or its schema declares it, when a template action names it
//! as `.Values.<path>`, when a template passes the field's map to a helper
//! as a `dict` key and the helper reads the field from that key, or when a
//! helper a template runs with its own `.` or `$` (`include`, `template` or
//! `block`) reads it. A `block` is a definition of its helper and a
//! `template` call of it in place. Helm parses every template of the chart
//! tree into one set, and of several definitions of a helper only the one
//! parsed last runs, so only that one counts; the chart's own `define`s
//! that run count as reads of its root context, as charts pass them `.` or
//! `$`. Text outside actions, comments, `NOTES.txt` and the top level of
//! `_` partials never count, and neither does anything under a `with` or
//! `range` that moves `.` away from the values, outside the `else` branch
//! of a `with` or `range`, which sees the outer `.`. Values a template
//! reaches only through `merge` or another function's result, or a helper
//! given the map other than as a `dict` key or the whole `.`, do not count.
//!
//! A field under a subchart's values key, its dependency alias or else its
//! name, is the subchart's field without that key, read by the same rules
//! against the subchart's own files under `charts/`; a field under `global`
//! is also every subchart's. A values file of a vendored subchart is read
//! the same way against the subchart's templates, with the helpers of the
//! outermost chart's whole tree. A packaged subchart (`charts/*.tgz`) is
//! not read, and Helm skips directories under `charts/` whose names start
//! with `_` or `.`, so they are not either.
use crate::*;
use std::collections::{BTreeMap, BTreeSet};

/// The charts in the repository, by the directory holding `Chart.yaml`.
pub(crate) struct Charts<'a> {
    files: &'a Files,
}

/// Whether `leaf` names a Helm values file, by the Helm values manager's
/// default rule.
pub(crate) fn values_file(leaf: &str) -> bool {
    (leaf.starts_with("values") || leaf.ends_with("values.yaml") || leaf.ends_with("values.yml"))
        && (leaf.ends_with(".yaml") || leaf.ends_with(".yml"))
}

/// The directory part of `path`, with its trailing `/`, or `""` at the root.
fn directory(path: &str) -> &str {
    &path[..path.rfind('/').map_or(0, |i| i + 1)]
}

/// Whether Helm's chart loader skips the entry `name` under a chart's
/// `charts/`: it ignores names starting with `_` or `.`.
fn ignored(name: &str) -> bool {
    name.starts_with(['_', '.'])
}

/// `rest`, a path inside a chart's directory, split into the directory of
/// the unpacked subchart holding it, such as `charts/a/` or
/// `charts/a/charts/b/` (`""` for the chart's own files), and the path
/// inside that chart; `None` when it sits in a directory Helm skips.
fn split_chart(rest: &str) -> Option<(&str, &str)> {
    let mut at = 0;
    while let Some((name, _)) = rest[at..]
        .strip_prefix("charts/")
        .and_then(|sub| sub.split_once('/'))
    {
        if ignored(name) {
            return None;
        }
        at += "charts/".len() + name.len() + 1;
    }
    Some(rest.split_at(at))
}

/// The chart directory that vendors `dir` as an unpacked subchart, a
/// `charts/<name>/` below it, whatever its `Chart.yaml` says.
fn vendor(dir: &str) -> Option<&str> {
    let parent = dir.strip_suffix('/')?;
    let (parent, name) = parent.rsplit_once('/').unwrap_or(("", parent));
    if ignored(name) {
        return None;
    }
    let parent = if parent.is_empty() {
        parent
    } else {
        &dir[..parent.len() + 1]
    };
    parent
        .strip_suffix("charts/")
        .filter(|parent| parent.is_empty() || parent.ends_with('/'))
}

/// The outermost chart whose tree holds the chart in `dir`: Helm renders a
/// vendored subchart only as part of the chart that vendors it, whose
/// whole tree shares one set of helpers. An error with the chart file it
/// depends on when one along the way was not read.
fn outermost<'p>(files: &Files, dir: &'p str) -> Result<&'p str, (String, Unread)> {
    let mut root = dir;
    while let Some(parent) = vendor(root) {
        let chart = format!("{parent}Chart.yaml");
        match files.get(&chart).map(Text::read) {
            None => break,
            Some(Err(why)) => return Err((chart, why)),
            Some(Ok(_)) => root = parent,
        }
    }
    Ok(root)
}

/// Whether `inner`, a path inside a chart, is one Helm loads to render it:
/// its chart file, dependency list, default values, schema or a template.
fn chart_file(inner: &str) -> bool {
    inner.starts_with("templates/")
        || matches!(
            inner,
            "Chart.yaml" | "requirements.yaml" | "values.yaml" | "values.schema.json"
        )
}

/// The paths a chart beside any values file in `files` reads from: first
/// its `Chart.yaml`, `requirements.yaml`, default `values.yaml` and
/// `values.schema.json`, and the same files of each chart that may vendor
/// it as an unpacked subchart, then, once those chart files were read, the
/// templates and the same files of every chart in the outermost chart's
/// tree.
pub(crate) fn wanted(files: &Files) -> Option<PathPredicate<'_>> {
    let dirs: BTreeSet<&str> = files
        .keys()
        .filter(|path| values_file(roles::leaf(path)))
        .flat_map(|path| std::iter::successors(Some(directory(path)), |&dir| vendor(dir)))
        .collect();
    let charts: BTreeSet<&str> = dirs
        .iter()
        .copied()
        .filter(|dir| {
            files
                .get(&format!("{dir}Chart.yaml"))
                .is_some_and(|chart| chart.read().is_ok())
        })
        .filter_map(|dir| outermost(files, dir).ok())
        .collect();
    (!dirs.is_empty()).then(move || {
        Box::new(move |path: &str| {
            (dirs.contains(directory(path))
                && matches!(
                    roles::leaf(path),
                    "Chart.yaml" | "requirements.yaml" | "values.yaml" | "values.schema.json"
                ))
                || charts.iter().any(|dir| {
                    path.strip_prefix(dir)
                        .and_then(split_chart)
                        .is_some_and(|(_, inner)| chart_file(inner))
                })
        }) as PathPredicate<'_>
    })
}

/// The part of a `Chart.yaml` or `requirements.yaml` that names a chart's
/// values key and its subcharts'.
#[derive(Default, serde::Deserialize)]
struct ChartFile {
    name: Option<String>,
    dependencies: Option<Vec<ChartDependency>>,
}

#[derive(serde::Deserialize)]
struct ChartDependency {
    name: Option<String>,
    alias: Option<String>,
}

impl<'a> Charts<'a> {
    pub(crate) fn new(files: &'a Files) -> Self {
        Self { files }
    }
    /// Whether the chart beside the values file at `values` reads the field
    /// at `pointer`, a JSON pointer from the values' root such as
    /// `/image/digest`; when not, why the field is not added.
    pub(crate) fn reads(&self, values: &str, pointer: &str) -> Result<(), String> {
        let dir = directory(values);
        let chart = format!("{dir}Chart.yaml");
        let shown = format!("`{}`", pointer.trim_start_matches('/').replace('/', "."));
        match self.files.get(&chart).map(Text::read) {
            None => {
                return Err(format!(
                    "no chart sits beside these values, so nothing shows the chart that reads them uses {shown}; put a {shown} key in the values where the chart reads it"
                ));
            }
            Some(Err(why)) => {
                return Err(format!(
                    "whether the chart uses {shown} is unknown: it depends on {}",
                    why.reason(&chart)
                ));
            }
            Some(Ok(_)) => {}
        }
        let root = outermost(self.files, dir).map_err(|(path, why)| {
            format!(
                "whether the chart uses {shown} is unknown: it depends on {}",
                why.reason(&path)
            )
        })?;
        let tokens: Vec<String> = pointer
            .split('/')
            .skip(1)
            .map(|token| token.replace("~1", "/").replace("~0", "~"))
            .collect();
        if Chart::new(self.files, root, &shown).reads(dir, &tokens)? {
            return Ok(());
        }
        Err(format!(
            "neither the chart in {dir} nor a subchart reads {shown} in its templates (as `.Values.{}` or through a helper) or declares it in its values.yaml or values.schema.json, so it would ignore the field or refuse it",
            tokens.join(".")
        ))
    }
}

/// One chart tree, rooted at the outermost chart holding the chart beside
/// a values file, asked about one field.
struct Chart<'a> {
    files: &'a Files,
    /// The directory of the outermost chart, whose tree shares one set of
    /// helpers.
    root: &'a str,
    /// The field as the user sees it, for reasons.
    shown: &'a str,
}

impl<'a> Chart<'a> {
    fn new(files: &'a Files, root: &'a str, shown: &'a str) -> Self {
        Self { files, root, shown }
    }
    fn unread(&self, why: Unread, path: &str) -> String {
        format!(
            "whether the chart uses {} is unknown: it depends on {}",
            self.shown,
            why.reason(path)
        )
    }
    /// Whether the chart in `dir`, the root or an unpacked subchart below
    /// it, reads the field at `tokens` of its own values. An error when it
    /// rejects the field, or the answer depends on a file not read.
    fn reads(&self, dir: &str, tokens: &[String]) -> Result<bool, String> {
        let schema = format!("{dir}values.schema.json");
        let schema = match self.files.get(&schema).map(Text::read) {
            None => None,
            Some(Err(why)) => return Err(self.unread(why, &schema)),
            Some(Ok(text)) => Some(
                serde_json::from_str::<serde_json::Value>(text)
                    .map_err(|e| format!("{schema} does not parse: {e}"))?,
            ),
        };
        match schema.as_ref().map(|schema| declared(schema, tokens)) {
            Some(Declared::Rejected) => {
                return Err(format!(
                    "the chart in {dir} rejects `{}`: its values.schema.json allows no keys it does not list there",
                    tokens.join(".")
                ));
            }
            Some(Declared::Unmodelled(keyword)) => {
                return Err(format!(
                    "the chart in {dir} may reject `{}`: its values.schema.json uses `{keyword}` on the way to it, which the Count does not evaluate",
                    tokens.join(".")
                ));
            }
            Some(Declared::Listed) => return Ok(true),
            Some(Declared::Silent) | None => {}
        }
        // A chart that hands its image map to a shared helper declares the
        // fields the helper reads among its defaults, as `digest: ""`.
        let defaults = format!("{dir}values.yaml");
        let defaults = match self.files.get(&defaults).map(Text::read) {
            None => None,
            Some(Err(why)) => Some(Err(self.unread(why, &defaults))),
            Some(Ok(text)) => Some(Ok(defaults_declare(text, tokens))),
        };
        if defaults == Some(Ok(true)) {
            return Ok(true);
        }
        // Helm shares one set of helpers across the whole tree; only the
        // chart's own templates read its values.
        let mut templates = Templates::default();
        for (chart, name) in self.tree()? {
            let start = format!("{chart}templates/");
            for (path, text) in self.files.range(start.clone()..) {
                let Some(inner) = path.strip_prefix(&start) else {
                    break;
                };
                let role = if chart == dir {
                    Role::of(inner)
                } else {
                    Role::Elsewhere
                };
                match text.read() {
                    Err(why) => return Err(self.unread(why, path)),
                    Ok(text) => templates.add(text, role, &format!("{name}/templates/{inner}")),
                }
            }
        }
        if templates.reads(tokens) {
            return Ok(true);
        }
        if let Some((first, rest)) = tokens.split_first()
            && !rest.is_empty()
        {
            for (sub, keys) in self.subcharts(dir)? {
                let read = if first == "global" {
                    self.reads(&sub, tokens)?
                } else {
                    keys.contains(first) && self.reads(&sub, rest)?
                };
                if read {
                    return Ok(true);
                }
            }
        }
        match defaults {
            Some(Err(why)) => Err(why),
            _ => Ok(false),
        }
    }
    /// Every chart in the tree, by directory, with the path Helm gives its
    /// templates below the root chart's name: `""` for the root and
    /// `/charts/<name>` for each level below, a subchart's name being its
    /// values key, the first of them when aliases give it several.
    fn tree(&self) -> Result<Vec<(String, String)>, String> {
        let mut tree = vec![(self.root.to_owned(), String::new())];
        let mut at = 0;
        while let Some((dir, name)) = tree.get(at).cloned() {
            for (sub, keys) in self.subcharts(&dir)? {
                if let Some(key) = keys.first() {
                    tree.push((sub, format!("{name}/charts/{key}")));
                }
            }
            at += 1;
        }
        Ok(tree)
    }
    /// The unpacked subcharts of the chart in `dir`, each with the values
    /// keys Helm gives it: a dependency's alias, or else the chart's name,
    /// for every dependency naming it, and its name when none does.
    fn subcharts(&self, dir: &str) -> Result<Vec<(String, BTreeSet<String>)>, String> {
        let start = format!("{dir}charts/");
        let mut found = Vec::new();
        for (path, text) in self.files.range(start.clone()..) {
            let Some(rest) = path.strip_prefix(&start) else {
                break;
            };
            let Some(sub) = rest
                .strip_suffix("/Chart.yaml")
                .filter(|sub| !sub.contains('/') && !ignored(sub))
            else {
                continue;
            };
            let name = self.chart_file(path, text)?.name;
            found.push((format!("{start}{sub}/"), name));
        }
        if found.is_empty() {
            return Ok(Vec::new());
        }
        // `requirements.yaml`, when it lists dependencies, replaces the
        // list in `Chart.yaml`, as Helm reads it after.
        let mut dependencies = Vec::new();
        for leaf in ["Chart.yaml", "requirements.yaml"] {
            let path = format!("{dir}{leaf}");
            if let Some(text) = self.files.get(&path)
                && let Some(listed) = self.chart_file(&path, text)?.dependencies
            {
                dependencies = listed;
            }
        }
        Ok(found
            .into_iter()
            .filter_map(|(sub, name)| {
                let name = name?;
                let mut keys: BTreeSet<String> = dependencies
                    .iter()
                    .filter(|dependency| dependency.name.as_deref() == Some(name.as_str()))
                    .map(|dependency| {
                        dependency
                            .alias
                            .clone()
                            .filter(|alias| !alias.is_empty())
                            .unwrap_or_else(|| name.clone())
                    })
                    .collect();
                if keys.is_empty() {
                    keys.insert(name);
                }
                Some((sub, keys))
            })
            .collect())
    }
    fn chart_file(&self, path: &str, text: &Text) -> Result<ChartFile, String> {
        let text = text.read().map_err(|why| self.unread(why, path))?;
        serde_yaml_ng::from_str::<Option<ChartFile>>(text)
            .map(Option::unwrap_or_default)
            .map_err(|e| format!("{path} does not parse: {e}"))
    }
}

/// What a values schema says about a field.
#[derive(Debug, PartialEq, Eq)]
enum Declared {
    /// The schema lists the field.
    Listed,
    /// The field's object lists its keys and allows no others.
    Rejected,
    /// The schema says nothing either way.
    Silent,
    /// On the way to the field the schema uses a keyword the Count does not
    /// evaluate, which Helm's validator does and may reject the field by.
    Unmodelled(&'static str),
}

/// Keywords that can decide whether an object accepts a key, beyond
/// `properties` and `additionalProperties`. A local `$ref` is followed.
const UNMODELLED: &[&str] = &[
    "$ref",
    "$dynamicRef",
    "$recursiveRef",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
    "patternProperties",
    "unevaluatedProperties",
    "propertyNames",
    "maxProperties",
    "dependencies",
    "dependentSchemas",
];

/// `node` with its local `$ref`s (`#/…`) followed, as long as it holds
/// nothing beside them that applies too.
fn resolve<'a>(
    root: &'a serde_json::Value,
    mut node: &'a serde_json::Value,
) -> &'a serde_json::Value {
    for _ in 0..16 {
        let Some(object) = node.as_object() else {
            return node;
        };
        let Some(target) = object
            .get("$ref")
            .and_then(serde_json::Value::as_str)
            .and_then(|r| r.strip_prefix('#'))
        else {
            return node;
        };
        // Beside `$ref`, other keywords apply as well in current drafts.
        if object
            .keys()
            .any(|key| UNMODELLED.contains(&key.as_str()) && key != "$ref")
        {
            return node;
        }
        match root.pointer(target) {
            Some(next) => node = next,
            None => return node,
        }
    }
    node
}

/// What `schema` says about the field at `tokens`, following `properties`
/// and local `$ref`s.
fn declared(schema: &serde_json::Value, tokens: &[String]) -> Declared {
    let mut node = resolve(schema, schema);
    for (i, token) in tokens.iter().enumerate() {
        if let Some(keyword) = node
            .as_object()
            .and_then(|object| UNMODELLED.iter().find(|k| object.contains_key(**k)))
        {
            return Declared::Unmodelled(keyword);
        }
        match node.get("properties").and_then(|p| p.get(token)) {
            Some(next) => node = resolve(schema, next),
            None if i + 1 == tokens.len() => {
                return match node.get("additionalProperties") {
                    Some(serde_json::Value::Bool(false)) => Declared::Rejected,
                    None | Some(serde_json::Value::Bool(true)) => Declared::Silent,
                    // A schema for every unlisted key may reject this one.
                    Some(_) => Declared::Unmodelled("additionalProperties"),
                };
            }
            None => return Declared::Silent,
        }
    }
    Declared::Listed
}

/// Whether the chart's default values `text` has a key at `tokens`, with
/// any value. Defaults that do not parse declare nothing.
fn defaults_declare(text: &str, tokens: &[String]) -> bool {
    let Ok(mut node) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(text) else {
        return false;
    };
    if node.apply_merge().is_err() {
        return false;
    }
    let mut node = &node;
    for token in tokens {
        match node.as_mapping().and_then(|map| map.get(token.as_str())) {
            Some(next) => node = next,
            None => return false,
        }
    }
    !tokens.is_empty()
}

/// How a template file's actions count, by its path in the chart tree.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// A rendered template of the chart's own: everything counts.
    Rendered,
    /// The chart's own partial or `NOTES.txt`: only its helpers count, and
    /// what they read counts as read.
    Partial,
    /// Another chart's template in the tree: only its helpers count, as
    /// helpers, since what it reads as `.Values` is that chart's values.
    Elsewhere,
}

impl Role {
    /// The role of `inner`, a path under the chart's own `templates/`.
    fn of(inner: &str) -> Self {
        let leaf = roles::leaf(inner);
        if leaf.starts_with('_') || leaf == "NOTES.txt" {
            Self::Partial
        } else {
            Self::Rendered
        }
    }
}

/// What one stretch of template reads, relative to the dot it runs with:
/// a rendered template's top level, or a helper's body. Every chain is a
/// field chain without its leading `.` or `$.`.
#[derive(Default)]
struct Scope {
    /// The chains it reads.
    chains: Vec<String>,
    /// Each `include`, `template` or `block` of a helper with a `dict`: the
    /// helper's name, a key and the chain its value is.
    calls: Vec<(String, String, String)>,
    /// The helpers it runs with its own dot, as `include "name" .`,
    /// `template "name" $` or `block "name" .`.
    runs: Vec<String>,
}

/// One definition of a helper: a `define`, or a `block`'s body.
struct Definition {
    scope: Scope,
    /// Where Helm parses the file holding it: Helm parses every template in
    /// the tree into one set, deepest paths first and, at one depth, in
    /// reverse order of their paths, and the definition parsed last is the
    /// one that runs.
    order: (usize, String),
    /// A `define` in the chart's own templates, whose `.Values` is taken as
    /// the root's, as charts pass `.` or `$` to such helpers.
    own: bool,
}

/// What the chart's templates read, gathered from their actions.
#[derive(Default)]
struct Templates {
    /// The top level of the chart's own rendered templates, run with the
    /// chart's root context.
    root: Scope,
    /// Each definition of a helper, by name.
    helpers: BTreeMap<String, Vec<Definition>>,
}

/// A block an action opens, closed by `{{ end }}`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    /// A helper's definition: a `define`, or a `block`'s body.
    Define,
    /// An `if`, which keeps `.`.
    Kept,
    /// A `with` or `range`, which moves `.`.
    Moved,
    /// A definition Go rejects: nothing inside counts.
    Opaque,
}

impl Templates {
    /// Gather what template `text` reads, the file Helm names `name` in the
    /// chart tree.
    fn add(&mut self, text: &str, role: Role, name: &str) {
        let order = (name.matches('/').count(), name.to_owned());
        let mut frames: Vec<Frame> = Vec::new();
        // The definitions open around the current action, innermost last.
        let mut open: Vec<(String, Definition)> = Vec::new();
        for action in actions(text) {
            let tokens = lex(action);
            let keyword = match tokens.first() {
                Some(Token::Word(word)) => *word,
                _ => "",
            };
            if keyword == "end" {
                if frames.pop() == Some(Frame::Define)
                    && let Some((name, definition)) = open.pop()
                {
                    self.helpers.entry(name).or_default().push(definition);
                }
                continue;
            }
            // An `else` branch, and the pipeline of an `else if` or
            // `else with`, see the dot from outside the block.
            let otherwise = keyword == "else";
            if otherwise && let Some(top @ (Frame::Kept | Frame::Moved)) = frames.last_mut() {
                *top = Frame::Kept;
            }
            // Helm runs only the top level of a rendered template, and a
            // helper only when something calls it.
            let counted =
                !frames.contains(&Frame::Opaque) && (!open.is_empty() || role == Role::Rendered);
            if counted {
                // The dot is the innermost definition's, unless a `with` or
                // `range` inside it moved it.
                let inner = frames
                    .iter()
                    .rposition(|frame| *frame == Frame::Define)
                    .map_or(0, |i| i + 1);
                let kept = !frames[inner..].contains(&Frame::Moved);
                let chain = |word: &str| -> Option<String> {
                    word.strip_prefix("$.")
                        .or_else(|| word.strip_prefix('.').filter(|_| kept))
                        .filter(|chain| !chain.is_empty())
                        .map(str::to_owned)
                };
                let scope = match open.last_mut() {
                    Some((_, definition)) => &mut definition.scope,
                    None => &mut self.root,
                };
                scope
                    .chains
                    .extend(tokens.iter().filter_map(|token| match token {
                        Token::Word(word) => chain(word),
                        _ => None,
                    }));
                calls(&tokens, &chain, kept, scope);
            }
            // `else with` moves the dot for its branch. Go has no
            // `else range`; one fails to parse, so nothing under it counts.
            if otherwise
                && let Some(Token::Word(next @ ("with" | "range"))) = tokens.get(1)
                && let Some(top) = frames.last_mut()
            {
                *top = if *next == "with" {
                    Frame::Moved
                } else {
                    Frame::Opaque
                };
            }
            // `{{ block "name" pipeline }}body{{ end }}` is a definition of
            // the helper and a `template` of it with that pipeline, which
            // `calls` took above. Go allows `define` only at the top level.
            match (keyword, tokens.get(1)) {
                ("define", Some(Token::Text(name))) if frames.is_empty() => {
                    frames.push(Frame::Define);
                    let own = role != Role::Elsewhere;
                    open.push((
                        name.clone(),
                        Definition {
                            scope: Scope::default(),
                            order: order.clone(),
                            own,
                        },
                    ));
                }
                ("block", Some(Token::Text(name))) => {
                    frames.push(Frame::Define);
                    open.push((
                        name.clone(),
                        Definition {
                            scope: Scope::default(),
                            order: order.clone(),
                            own: false,
                        },
                    ));
                }
                ("define" | "block", _) => frames.push(Frame::Opaque),
                ("with" | "range", _) => frames.push(Frame::Moved),
                ("if", _) => frames.push(Frame::Kept),
                _ => {}
            }
        }
    }
    /// The definition of helper `name` that Helm runs.
    fn winner(&self, name: &str) -> Option<&Definition> {
        self.helpers
            .get(name)?
            .iter()
            .min_by(|a, b| a.order.cmp(&b.order))
    }
    /// Whether the templates read the field at `tokens`.
    fn reads(&self, tokens: &[String]) -> bool {
        let identifier = |token: &String| {
            token
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        };
        let Some((field, map)) = tokens.split_last() else {
            return false;
        };
        if !tokens.iter().all(identifier) {
            return false;
        }
        // A chain names the field whole, or a field below it.
        let names = |chain: &str, target: &str| {
            chain
                .strip_prefix(target)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        };
        let direct = format!("Values.{}", tokens.join("."));
        let map = (!map.is_empty()).then(|| format!("Values.{}", map.join(".")));
        // What runs with the chart's root context as its dot: the rendered
        // templates, the chart's own helpers that run, and every helper
        // those run with their own dot.
        let mut pending: Vec<&Scope> = vec![&self.root];
        pending.extend(
            self.helpers
                .keys()
                .filter_map(|name| self.winner(name))
                .filter(|definition| definition.own)
                .map(|definition| &definition.scope),
        );
        let mut followed = BTreeSet::new();
        while let Some(scope) = pending.pop() {
            if scope.chains.iter().any(|chain| names(chain, &direct)) {
                return true;
            }
            if let Some(map) = &map
                && scope.calls.iter().any(|(name, key, value)| {
                    let read = format!("{key}.{field}");
                    value == map
                        && self.winner(name).is_some_and(|definition| {
                            definition
                                .scope
                                .chains
                                .iter()
                                .any(|chain| names(chain, &read))
                        })
                })
            {
                return true;
            }
            for name in &scope.runs {
                if followed.insert(name.as_str())
                    && let Some(definition) = self.winner(name)
                {
                    pending.push(&definition.scope);
                }
            }
        }
        false
    }
}

/// Record each helper call in `tokens` in `scope`: every
/// `include "name" (dict "key" value …)`, or `template` or `block` of the
/// same shape, with each key whose value is a chain (a later duplicate key
/// replaces an earlier one, as `dict` does), and every call that hands the
/// helper the scope's own dot, `$` or a `.` that `kept` says is still it.
fn calls(
    tokens: &[Token<'_>],
    chain: &dyn Fn(&str) -> Option<String>,
    kept: bool,
    scope: &mut Scope,
) {
    for (i, token) in tokens.iter().enumerate() {
        let (Token::Word("include" | "template" | "block"), Some(Token::Text(name))) =
            (token, tokens.get(i + 1))
        else {
            continue;
        };
        let dot = match tokens.get(i + 2) {
            Some(Token::Word("$")) => true,
            Some(Token::Word(".")) => kept,
            _ => false,
        };
        match (tokens.get(i + 2), tokens.get(i + 3)) {
            _ if dot => scope.runs.push(name.clone()),
            (Some(Token::Open), Some(Token::Word("dict"))) => {
                let mut pairs: BTreeMap<&str, Option<String>> = BTreeMap::new();
                let mut at = i + 4;
                let closed = loop {
                    let (Some(Token::Text(key)), Some(value)) =
                        (tokens.get(at), tokens.get(at + 1))
                    else {
                        break matches!(tokens.get(at), Some(Token::Close));
                    };
                    at += 2;
                    let value = match value {
                        Token::Word(word) => chain(word),
                        Token::Open => {
                            let mut depth = 1;
                            while depth > 0 {
                                match tokens.get(at) {
                                    Some(Token::Open) => depth += 1,
                                    Some(Token::Close) => depth -= 1,
                                    Some(_) => {}
                                    None => break,
                                }
                                at += 1;
                            }
                            None
                        }
                        Token::Close => break false,
                        _ => None,
                    };
                    pairs.insert(key, value);
                };
                if closed {
                    scope
                        .calls
                        .extend(pairs.into_iter().filter_map(|(key, value)| {
                            value.map(|value| (name.clone(), key.to_owned(), value))
                        }));
                }
            }
            _ => {}
        }
    }
}

/// The bodies of the actions in template `text`, between `{{` and `}}`,
/// without comments.
fn actions(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("{{") {
        let body = &rest[at + 2..];
        let inner = body
            .strip_prefix('-')
            .filter(|inner| inner.starts_with(|c: char| c.is_ascii_whitespace()))
            .unwrap_or(body)
            .trim_start();
        if let Some(comment) = inner.strip_prefix("/*") {
            let Some(end) = comment.find("*/") else {
                break;
            };
            let after = &comment[end + 2..];
            let Some(close) = after.find("}}") else {
                break;
            };
            rest = &after[close + 2..];
            continue;
        }
        let Some(end) = action_end(body) else {
            break;
        };
        // Without the trim markers, `{{- ` and ` -}}`.
        let action = body[..end].trim_end();
        let action = action
            .strip_suffix('-')
            .filter(|action| action.ends_with(|c: char| c.is_ascii_whitespace()))
            .unwrap_or(action);
        let start = body.len() - inner.len();
        out.push(body.get(start..action.len()).unwrap_or(""));
        rest = &body[end + 2..];
    }
    out
}

/// Where the action `body` ends, at its `}}`, outside quoted strings.
fn action_end(body: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'"' | b'\'' | b'`') => i = quoted_end(bytes, i, quote),
            b'}' if bytes.get(i + 1) == Some(&b'}') => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// The index past the quoted string or character opening at `start`.
fn quoted_end(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quote != b'`' => i += 2,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// A token inside an action.
#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    /// A quoted string's contents.
    Text(String),
    /// A word: a keyword, function, variable or field chain such as
    /// `.Values.image` or `$.Values.image`.
    Word(&'a str),
    Open,
    Close,
    /// Anything else, including a field chain on a parenthesised result.
    Other,
}

/// The tokens of action `body`.
fn lex(body: &str) -> Vec<Token<'_>> {
    let word = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'$');
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'"' | b'`') => {
                let end = quoted_end(bytes, i, quote);
                let inner = &body[i + 1..end.saturating_sub(1).max(i + 1)];
                let text = if quote == b'"' {
                    inner.replace("\\\"", "\"").replace("\\\\", "\\")
                } else {
                    inner.to_owned()
                };
                out.push(Token::Text(text));
                i = end;
            }
            b'\'' => {
                out.push(Token::Other);
                i = quoted_end(bytes, i, b'\'');
            }
            b'(' => {
                out.push(Token::Open);
                i += 1;
            }
            b')' => {
                out.push(Token::Close);
                i += 1;
            }
            c if word(c) => {
                let start = i;
                while i < bytes.len() && word(bytes[i]) {
                    i += 1;
                }
                // `(…).field` reads a field of the result, not of `.`.
                if start > 0 && bytes[start - 1] == b')' {
                    out.push(Token::Other);
                } else {
                    out.push(Token::Word(&body[start..i]));
                }
            }
            c if c.is_ascii_whitespace() => i += 1,
            _ => {
                out.push(Token::Other);
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_files(entries: &[(&str, &str)]) -> Files {
        entries
            .iter()
            .map(|(path, text)| ((*path).to_owned(), Text::from(*text)))
            .collect()
    }

    #[test]
    fn a_field_counts_when_a_template_names_it_or_the_schema_lists_it() {
        let files = read_files(&[
            ("chart/Chart.yaml", "name: app\n"),
            ("chart/values.yaml", ""),
            (
                "chart/templates/deployment.yaml",
                "image: {{ .Values.image.repository }}@{{ $.Values.image.digest }}\n",
            ),
            (
                "chart/templates/_helpers.tpl",
                "{{ .Values.sidecar.digestPin }}",
            ),
        ]);
        let charts = Charts::new(&files);
        assert!(charts.reads("chart/values.yaml", "/image/digest").is_ok());
        let error = charts
            .reads("chart/values.yaml", "/sidecar/digest")
            .unwrap_err();
        assert!(error.contains("nor a subchart"), "{error}");
        let files = read_files(&[
            ("Chart.yaml", "name: app\n"),
            (
                "values.schema.json",
                r#"{"properties": {"image": {"properties": {"digest": {"type": "string"}}}, "job": {"additionalProperties": false, "properties": {"tag": {}}}}}"#,
            ),
        ]);
        let charts = Charts::new(&files);
        assert!(charts.reads("values-prod.yaml", "/image/digest").is_ok());
        let error = charts.reads("values.yaml", "/job/digest").unwrap_err();
        assert!(error.contains("rejects"), "{error}");
    }

    #[test]
    fn a_schema_the_count_cannot_evaluate_holds_the_field() {
        let template = "image: {{ .Values.image.repository }}@{{ .Values.image.digest }}\n";
        let reads = |schema: &str| {
            let files = read_files(&[
                ("Chart.yaml", "name: app\n"),
                ("templates/deployment.yaml", template),
                ("values.schema.json", schema),
            ]);
            Charts::new(&files).reads("values.yaml", "/image/digest")
        };
        // Helm's validator rejects the field through each of these.
        for schema in [
            r#"{"allOf": [{"properties": {"image": {"additionalProperties": false, "properties": {"tag": {}}}}}]}"#,
            r#"{"properties": {"image": {"anyOf": [{"additionalProperties": false}]}}}"#,
            r#"{"properties": {"image": {"$ref": "other.json"}}}"#,
            r#"{"properties": {"image": {"additionalProperties": {"type": "object"}}}}"#,
            r#"{"properties": {"image": {"patternProperties": {"^tag$": {}}, "additionalProperties": false}}}"#,
            r##"{"$ref": "#/definitions/values", "definitions": {"values": {"properties": {"image": {"additionalProperties": false, "properties": {"tag": {}}}}}}}"##,
        ] {
            assert!(reads(schema).is_err(), "{schema}");
        }
        // A local `$ref` is followed: it lists the field, or says nothing.
        for schema in [
            r##"{"$ref": "#/definitions/values", "definitions": {"values": {"properties": {"image": {"$ref": "#/definitions/image"}}}, "image": {"additionalProperties": false, "properties": {"digest": {}}}}}"##,
            r##"{"properties": {"image": {"$ref": "#/$defs/image"}}, "$defs": {"image": {"properties": {"tag": {}}}}}"##,
            r#"{"properties": {"image": {"additionalProperties": true}}}"#,
        ] {
            assert!(reads(schema).is_ok(), "{schema}");
        }
    }

    #[test]
    fn comments_plain_text_and_moved_dots_are_not_reads() {
        for template in [
            "{{/* .Values.image.digest */}}",
            "{{- /* {{ .Values.image.digest }} */ -}}",
            "# image: .Values.image.digest\n",
            "image: {{ printf \".Values.image.digest\" }}",
            "{{ with .Values.sidecar }}{{ .Values.image.digest }}{{ end }}",
            "{{ range .Values.jobs }}{{ .Values.image.digest }}{{ end }}",
            "{{ (index .Values \"x\").Values.image.digest }}",
            "{{ $x.Values.image.digest }}",
            "{{ .Values.image.digestFor }}",
            "{{ range .Values.jobs }}{{ with .x }}{{ else }}{{ .Values.image.digest }}{{ end }}{{ end }}",
            "{{ with .Values.a }}{{ else with .Values.b }}{{ .Values.image.digest }}{{ end }}",
            "{{ with (merge .Values.image dict) }}{{ .digest }}{{ end }}",
        ] {
            let files = read_files(&[
                ("Chart.yaml", ""),
                ("templates/a.yaml", template),
                (
                    "templates/NOTES.txt",
                    "Pinned to {{ .Values.image.digest }}",
                ),
                ("templates/_helpers.tpl", "{{ .Values.image.digest }}"),
            ]);
            assert!(
                Charts::new(&files)
                    .reads("values.yaml", "/image/digest")
                    .is_err(),
                "{template}"
            );
        }
        for template in [
            "{{- if .Values.image.digest -}}@{{ .Values.image.digest }}{{- end }}",
            "{{ range .Values.jobs }}{{ $.Values.image.digest }}{{ end }}",
            "{{ with .Values.image.digest }}@{{ . }}{{ end }}",
            "{{/* image */}}{{ .Values.image.digest | quote }}",
            "{{ with .Values.sidecar }}{{ .x }}{{ else }}{{ .Values.image.digest }}{{ end }}",
            "{{ range .Values.jobs }}{{ .x }}{{- else -}}{{ .Values.image.digest }}{{ end }}",
            "{{ with .Values.a }}{{ else with .Values.b }}{{ .c }}{{ else }}{{ .Values.image.digest }}{{ end }}",
            "{{ with .Values.a }}{{ else with .Values.image.digest }}{{ . }}{{ end }}",
            "{{ with .Values.a }}{{ else if .Values.image.digest }}@{{ end }}",
        ] {
            let files = read_files(&[("Chart.yaml", ""), ("templates/a.yaml", template)]);
            assert!(
                Charts::new(&files)
                    .reads("values.yaml", "/image/digest")
                    .is_ok(),
                "{template}"
            );
        }
    }

    /// Bitnami-style charts pass the image map to a shared helper, which
    /// reads `.imageRoot.digest`, and declare `digest: ""` in their defaults.
    #[test]
    fn a_helper_given_the_image_map_or_the_defaults_count() {
        let helper = r#"{{- define "common.images.image" -}}
{{- $termination := .imageRoot.tag | toString -}}
{{- if .imageRoot.digest }}{{ $termination = .imageRoot.digest }}{{ end -}}
{{- printf "%s:%s" .imageRoot.repository $termination -}}
{{- end -}}"#;
        let caller = r#"{{- define "app.image" -}}
{{ include "common.images.image" (dict "imageRoot" .Values.image "global" .Values.global) }}
{{- end -}}"#;
        let defaults = "image:\n  repository: bitnami/nginx\n  tag: 1.25.0\n";
        let chart = |helper: &str, caller: &str, defaults: &str| {
            read_files(&[
                ("chart/Chart.yaml", "name: app\n"),
                ("chart/values.yaml", defaults),
                ("chart/charts/common/Chart.yaml", "name: common\n"),
                ("chart/charts/common/templates/_images.tpl", helper),
                ("chart/templates/_helpers.tpl", caller),
                (
                    "chart/templates/deployment.yaml",
                    "image: {{ include \"app.image\" . }}",
                ),
            ])
        };
        let reads = |files: &Files| {
            Charts::new(files)
                .reads("chart/values-prod.yaml", "/image/digest")
                .is_ok()
        };
        assert!(reads(&chart(helper, caller, defaults)));
        // The defaults declare it, wherever the helper is.
        let declared = "image:\n  repository: bitnami/nginx\n  digest: \"\"\n";
        assert!(reads(&chart("", "", declared)));
        // The helper reads another key, or only under a moved `.`.
        assert!(!reads(&chart(
            helper,
            &caller.replace("\"imageRoot\"", "\"image\""),
            defaults
        )));
        assert!(!reads(&chart(
            "{{ define \"common.images.image\" }}{{ with .global }}{{ .imageRoot.digest }}{{ end }}{{ end }}",
            caller,
            defaults
        )));
        // A later duplicate key replaces the image map.
        assert!(!reads(&chart(
            helper,
            "{{ include \"common.images.image\" (dict \"imageRoot\" .Values.image \"imageRoot\" .Values.other) }}",
            defaults
        )));
        // The chart's own definition is parsed last, so it is the one that
        // runs.
        let files = {
            let mut files = chart(helper, caller, defaults);
            files.insert(
                "chart/templates/_override.tpl".into(),
                Text::from("{{ define \"common.images.image\" }}{{ .imageRoot.tag }}{{ end }}"),
            );
            files
        };
        assert!(!reads(&files));
        // A subchart's own reads of `.Values` are the subchart's.
        assert!(!reads(&read_files(&[
            ("chart/Chart.yaml", ""),
            (
                "chart/charts/sub/templates/a.yaml",
                "{{ .Values.image.digest }}"
            ),
        ])));
    }

    /// A parent chart's values under a subchart's key are the subchart's
    /// values, read by the subchart's own templates, helpers and defaults.
    #[test]
    fn a_subchart_reads_its_key_of_the_parent_values() {
        let helpers = r#"{{- define "prometheus-node-exporter.image" -}}
{{- if .Values.image.digest -}}
{{- printf "%s@%s" .Values.image.repository .Values.image.digest -}}
{{- else -}}
{{- printf "%s:%s" .Values.image.repository .Values.image.tag -}}
{{- end -}}
{{- end -}}"#;
        let common = r#"{{- define "common.images.image" -}}
{{- if .imageRoot.digest }}@{{ .imageRoot.digest }}{{ end -}}
{{- end -}}"#;
        let tree = |parent: &str, requirements: Option<&str>| {
            let mut files = read_files(&[
                ("prometheus/Chart.yaml", parent),
                (
                    "prometheus/values.yaml",
                    "prometheus-node-exporter:\n  enabled: true\n",
                ),
                (
                    "prometheus/templates/deployment.yaml",
                    "image: {{ .Values.server.image.repository }}",
                ),
                (
                    "prometheus/charts/prometheus-node-exporter/Chart.yaml",
                    "apiVersion: v2\nname: prometheus-node-exporter\nversion: 4.60.0\n",
                ),
                (
                    "prometheus/charts/prometheus-node-exporter/values.yaml",
                    "image:\n  repository: quay.io/prometheus/node-exporter\n",
                ),
                (
                    "prometheus/charts/prometheus-node-exporter/templates/_helpers.tpl",
                    helpers,
                ),
                (
                    "prometheus/charts/prometheus-node-exporter/templates/daemonset.yaml",
                    "image: {{ include \"prometheus-node-exporter.image\" . }}\nregistry: {{ .Values.global.image.digest }}",
                ),
                // Vendored under another directory name: the key is the
                // chart's name, or its dependency's alias.
                (
                    "prometheus/charts/ksm-vendored/Chart.yaml",
                    "name: kube-state-metrics\n",
                ),
                (
                    "prometheus/charts/ksm-vendored/templates/deployment.yaml",
                    "image: {{ include \"common.images.image\" (dict \"imageRoot\" .Values.image) }}",
                ),
                (
                    "prometheus/charts/ksm-vendored/charts/sidecar/Chart.yaml",
                    "name: sidecar\n",
                ),
                (
                    "prometheus/charts/ksm-vendored/charts/sidecar/values.yaml",
                    "image:\n  digest: \"\"\n",
                ),
                ("prometheus/charts/common/Chart.yaml", "name: common\n"),
                ("prometheus/charts/common/templates/_images.tpl", common),
            ]);
            if let Some(requirements) = requirements {
                files.insert(
                    "prometheus/requirements.yaml".into(),
                    Text::from(requirements),
                );
            }
            files
        };
        let aliased = "name: prometheus\ndependencies:\n  - name: prometheus-node-exporter\n    version: 4.60.0\n  - name: kube-state-metrics\n    alias: ksm\n    version: 6.0.0\n";
        let reads = |files: &Files, pointer: &str| {
            Charts::new(files).reads("prometheus/values-prod.yaml", pointer)
        };
        let files = tree(aliased, None);
        for pointer in [
            "/prometheus-node-exporter/image/digest",
            "/ksm/image/digest",
            "/ksm/sidecar/image/digest",
            "/global/image/digest",
        ] {
            assert!(reads(&files, pointer).is_ok(), "{pointer}");
        }
        for pointer in [
            "/kube-state-metrics/image/digest",
            "/ksm-vendored/image/digest",
            "/prometheus-node-exporter/server/image/digest",
            "/image/digest",
            "/common/image/digest",
        ] {
            let error = reads(&files, pointer).unwrap_err();
            assert!(error.contains("nor a subchart"), "{pointer}: {error}");
        }
        // Without the alias, the chart's name is its key.
        let files = tree("name: prometheus\n", None);
        assert!(reads(&files, "/kube-state-metrics/image/digest").is_ok());
        assert!(reads(&files, "/ksm/image/digest").is_err());
        // An apiVersion v1 chart lists dependencies in requirements.yaml.
        let files = tree(
            "apiVersion: v1\nname: prometheus\n",
            Some("dependencies:\n  - name: kube-state-metrics\n    alias: ksm\n"),
        );
        assert!(reads(&files, "/ksm/image/digest").is_ok());
        assert!(reads(&files, "/kube-state-metrics/image/digest").is_err());
        // A subchart's schema that rejects the field rejects it.
        let mut files = tree(aliased, None);
        files.insert(
            "prometheus/charts/ksm-vendored/values.schema.json".into(),
            Text::from(
                r#"{"properties": {"image": {"additionalProperties": false, "properties": {"tag": {}}}}}"#,
            ),
        );
        let error = reads(&files, "/ksm/image/digest").unwrap_err();
        assert!(error.contains("rejects"), "{error}");
        // A subchart whose chart file was not read leaves it unknown.
        let mut files = tree(aliased, None);
        files.insert(
            "prometheus/charts/ksm-vendored/Chart.yaml".into(),
            Text::Unread(Unread::Failed),
        );
        let error = reads(&files, "/ksm/image/digest").unwrap_err();
        assert!(error.contains("ksm-vendored/Chart.yaml"), "{error}");
    }

    /// `{{ block "name" pipeline }}body{{ end }}` defines the helper and runs
    /// it in place with that pipeline as `.`, unless a definition Helm
    /// parses later replaces the body. Each case was checked against
    /// `helm template` with Helm 4.
    #[test]
    fn a_block_runs_its_body_or_the_definition_that_replaces_it() {
        let reads = |templates: &[(&str, &str)]| {
            let mut files = read_files(&[
                ("chart/Chart.yaml", "name: app\n"),
                ("chart/charts/common/Chart.yaml", "name: common\n"),
            ]);
            for (path, text) in templates {
                files.insert(format!("chart/{path}"), Text::from(*text));
            }
            Charts::new(&files)
                .reads("chart/values.yaml", "/image/digest")
                .is_ok()
        };
        let body = "{{ .Values.image.repository }}@{{ .Values.image.digest }}";
        let tag = "{{ define \"app.image\" }}{{ .Values.image.repository }}:{{ .Values.image.tag }}{{ end }}";
        for pipeline in [".", "$"] {
            let block =
                format!("image: {{{{ block \"app.image\" {pipeline} }}}}{body}{{{{ end }}}}");
            assert!(reads(&[("templates/cm.yaml", &block)]), "{block}");
            // A definition deeper in the tree, or later at the same depth,
            // is parsed first, so the block's body still runs.
            for (path, text) in [
                ("templates/sub/_helpers.tpl", tag),
                ("templates/zz.tpl", tag),
                ("charts/common/templates/_x.tpl", tag),
            ] {
                assert!(
                    reads(&[("templates/cm.yaml", &block), (path, text)]),
                    "{path}"
                );
            }
            // One earlier at the same depth is parsed last and replaces it.
            assert!(!reads(&[
                ("templates/cm.yaml", &block),
                ("templates/_helpers.tpl", tag)
            ]));
        }
        for template in [
            // `.` moved by `with`, so the body reads that value's fields.
            "{{ with .Values.sidecar }}{{ block \"app.image\" . }}{{ .Values.image.digest }}{{ end }}{{ end }}",
            // A block in a partial defines the helper but never runs.
            "{{ define \"x\" }}{{ end }}",
        ] {
            assert!(
                !reads(&[
                    ("templates/cm.yaml", template),
                    (
                        "templates/_blocks.tpl",
                        "{{ block \"y\" . }}{{ .Values.image.digest }}{{ end }}"
                    ),
                ]),
                "{template}"
            );
        }
        assert!(reads(&[(
            "templates/cm.yaml",
            "{{ with .Values.sidecar }}{{ block \"app.image\" $ }}{{ .Values.image.digest }}{{ end }}{{ end }}"
        )]));
        // A block handed the image map as a `dict` key.
        assert!(reads(&[(
            "templates/cm.yaml",
            "{{ block \"app.image\" (dict \"imageRoot\" .Values.image) }}{{ .imageRoot.digest }}{{ end }}"
        )]));
        // The block's body runs a helper with its own dot.
        assert!(reads(&[
            (
                "templates/cm.yaml",
                "{{ block \"a\" . }}{{ include \"b\" . }}{{ end }}"
            ),
            (
                "charts/common/templates/_b.tpl",
                "{{ define \"b\" }}{{ .Values.image.digest }}{{ end }}"
            ),
        ]));
    }

    /// Of several definitions at one depth in different subcharts, Helm
    /// parses last the one whose chart name, its dependency alias when it
    /// has one, sorts first, whatever the directory is called.
    #[test]
    fn the_definition_that_runs_follows_helm_chart_names() {
        let tree = |parent: &str| {
            read_files(&[
                ("chart/Chart.yaml", parent),
                ("chart/templates/cm.yaml", "{{ include \"x\" . }}"),
                ("chart/charts/aaa/Chart.yaml", "name: zzz\n"),
                (
                    "chart/charts/aaa/templates/_x.tpl",
                    "{{ define \"x\" }}{{ .Values.image.digest }}{{ end }}",
                ),
                ("chart/charts/bbb/Chart.yaml", "name: bbb\n"),
                (
                    "chart/charts/bbb/templates/_x.tpl",
                    "{{ define \"x\" }}{{ .Values.image.tag }}{{ end }}",
                ),
            ])
        };
        let reads = |files: &Files| {
            Charts::new(files)
                .reads("chart/values.yaml", "/image/digest")
                .is_ok()
        };
        assert!(!reads(&tree("name: app\n")));
        assert!(reads(&tree(
            "name: app\ndependencies:\n  - name: bbb\n    alias: zzzz\n"
        )));
    }

    /// Helm's loader skips directories under `charts/` whose names start
    /// with `_` or `.`, at any depth.
    #[test]
    fn subchart_directories_helm_skips_are_not_read() {
        let files = read_files(&[
            ("chart/Chart.yaml", "name: app\n"),
            ("chart/charts/_skip/Chart.yaml", "name: skip\n"),
            (
                "chart/charts/_skip/templates/a.yaml",
                "{{ .Values.image.digest }}",
            ),
            ("chart/charts/.hidden/Chart.yaml", "name: hidden\n"),
            (
                "chart/charts/.hidden/templates/a.yaml",
                "{{ .Values.image.digest }}",
            ),
            ("chart/charts/sub/Chart.yaml", "name: sub\n"),
            ("chart/charts/sub/charts/_deep/Chart.yaml", "name: deep\n"),
            (
                "chart/charts/sub/charts/_deep/templates/a.yaml",
                "{{ .Values.image.digest }}",
            ),
            (
                "chart/templates/a.yaml",
                "{{ include \"common.images.image\" (dict \"imageRoot\" .Values.image) }}",
            ),
            (
                "chart/charts/_lib/templates/_images.tpl",
                "{{ define \"common.images.image\" }}{{ .imageRoot.digest }}{{ end }}",
            ),
            ("chart/charts/_lib/Chart.yaml", "name: lib\n"),
        ]);
        let charts = Charts::new(&files);
        for pointer in [
            "/skip/image/digest",
            "/hidden/image/digest",
            "/sub/deep/image/digest",
            "/image/digest",
        ] {
            let error = charts.reads("chart/values.yaml", pointer).unwrap_err();
            assert!(error.contains("nor a subchart"), "{pointer}: {error}");
        }
        let wanted_files = read_files(&[
            ("chart/Chart.yaml", "name: app\n"),
            ("chart/values.yaml", ""),
        ]);
        let wanted = wanted(&wanted_files).unwrap();
        assert!(wanted("chart/charts/sub/templates/a.yaml"));
        assert!(!wanted("chart/charts/_skip/templates/a.yaml"));
        assert!(!wanted("chart/charts/.hidden/Chart.yaml"));
        assert!(!wanted("chart/charts/sub/charts/_deep/templates/a.yaml"));
    }

    /// A vendored subchart's own values file is read against the
    /// subchart's templates, with the helpers of the whole tree of the
    /// outermost chart that vendors it, as Bitnami charts share
    /// `charts/common`.
    #[test]
    fn a_vendored_subchart_values_file_sees_the_whole_tree_helpers() {
        let tree = read_files(&[
            ("app/Chart.yaml", "name: app\n"),
            (
                "app/templates/cm.yaml",
                "{{ .Values.sidecar.image.digest }}",
            ),
            (
                "app/charts/common/Chart.yaml",
                "name: common\ntype: library\n",
            ),
            (
                "app/charts/common/templates/_images.tpl",
                r#"{{- define "common.images.image" -}}
{{- $termination := .imageRoot.tag | toString -}}
{{- if .imageRoot.digest }}{{ $termination = printf "@%s" .imageRoot.digest }}{{ end -}}
{{- printf "%s%s" .imageRoot.repository $termination -}}
{{- end -}}"#,
            ),
            ("app/charts/sub/Chart.yaml", "name: sub\n"),
            (
                "app/charts/sub/values.yaml",
                "image:\n  repository: bitnami/nginx\n  tag: \"1.25\"\n",
            ),
            (
                "app/charts/sub/templates/deployment.yaml",
                "image: {{ include \"common.images.image\" (dict \"imageRoot\" .Values.image) }}",
            ),
        ]);
        let charts = Charts::new(&tree);
        assert!(
            charts
                .reads("app/charts/sub/values.yaml", "/image/digest")
                .is_ok()
        );
        // The parent's own reads are of the parent's values.
        let error = charts
            .reads("app/charts/sub/values.yaml", "/sidecar/image/digest")
            .unwrap_err();
        assert!(error.contains("nor a subchart"), "{error}");
        // A parent chart file that was not read leaves it unknown.
        let mut files = tree.clone();
        files.insert("app/Chart.yaml".into(), Text::Unread(Unread::Failed));
        let error = Charts::new(&files)
            .reads("app/charts/sub/values.yaml", "/image/digest")
            .unwrap_err();
        assert!(error.contains("app/Chart.yaml"), "{error}");
        // Without the vendoring chart's `Chart.yaml`, the subchart stands
        // alone and its helper is not defined.
        let mut files = tree.clone();
        files.remove("app/Chart.yaml");
        assert!(
            Charts::new(&files)
                .reads("app/charts/sub/values.yaml", "/image/digest")
                .is_err()
        );
        // The vendoring chart's files are asked for, then its whole tree.
        let first_files = read_files(&[
            ("app/charts/sub/values.yaml", ""),
            ("app/charts/sub/Chart.yaml", "name: sub\n"),
        ]);
        let first = wanted(&first_files).unwrap();
        assert!(first("app/Chart.yaml"));
        assert!(first("app/requirements.yaml"));
        assert!(!first("app/charts/common/templates/_images.tpl"));
        let second_files = read_files(&[
            ("app/Chart.yaml", "name: app\n"),
            ("app/charts/sub/values.yaml", ""),
            ("app/charts/sub/Chart.yaml", "name: sub\n"),
        ]);
        let second = wanted(&second_files).unwrap();
        assert!(second("app/charts/common/templates/_images.tpl"));
        assert!(second("app/templates/_helpers.tpl"));
    }

    #[test]
    fn values_without_a_chart_beside_them_or_with_an_unread_template_are_not_read() {
        let files = read_files(&[("deploy/values.yaml", "")]);
        let error = Charts::new(&files)
            .reads("deploy/values.yaml", "/image/digest")
            .unwrap_err();
        assert!(error.contains("no chart"), "{error}");
        let mut files = read_files(&[
            ("chart/Chart.yaml", ""),
            ("chart/templates/a.yaml", "{{ .Values.image.digest }}"),
        ]);
        files.insert(
            "chart/templates/b.yaml".into(),
            Text::Unread(Unread::Failed),
        );
        let error = Charts::new(&files)
            .reads("chart/values.yaml", "/image/digest")
            .unwrap_err();
        assert!(error.contains("chart/templates/b.yaml"), "{error}");
    }

    #[test]
    fn a_chart_asks_for_its_templates_only_once_its_chart_file_was_read() {
        let files = read_files(&[
            ("chart/values-prod.yaml", ""),
            ("deploy/values.yaml", ""),
            ("other/README.md", ""),
        ]);
        let first = wanted(&files).unwrap();
        assert!(first("chart/Chart.yaml"));
        assert!(first("chart/values.yaml"));
        assert!(first("chart/values.schema.json"));
        assert!(!first("chart/templates/_helpers.tpl"));
        assert!(!first("other/Chart.yaml"));
        let files = read_files(&[
            ("chart/Chart.yaml", "name: app\n"),
            ("chart/values-prod.yaml", ""),
            ("deploy/values.yaml", ""),
        ]);
        let second = wanted(&files).unwrap();
        assert!(second("chart/templates/_helpers.tpl"));
        assert!(second("chart/requirements.yaml"));
        assert!(second("chart/charts/common/templates/_images.tpl"));
        assert!(second("chart/charts/common/Chart.yaml"));
        assert!(second("chart/charts/common/values.schema.json"));
        assert!(second("chart/charts/common/charts/x/templates/a.yaml"));
        assert!(second("chart/charts/common/charts/x/values.yaml"));
        assert!(!second("chart/charts/common/README.md"));
        assert!(!second("chart/charts/common-1.0.0.tgz"));
        assert!(!second("deploy/templates/a.yaml"));
    }
}
