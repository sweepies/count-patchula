//! Targeted mise.lock updates: mise places and layers the selected tools'
//! declarations in an allowlisted copy of the repository's layout
//! (`scratch`), and the Count checks what it wrote.
use super::*;
use serde_json::{Value, json};

pub(super) mod scratch;
pub(super) use scratch::idiomatic_file;

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[],
    tools: &[],
    install: Install::Mise,
    proof: Proof::None,
    run: Run::Mise,
    output: Output::Default,
};

/// A tool pin one mise configuration file declares.
pub(super) enum Pin {
    /// `.tool-versions`: the version words on the line, in order.
    Words(Vec<String>),
    /// `mise.toml` or `.mise.toml`: the `[tools]` declaration as written.
    Spec(toml_edit::Item),
}

/// The tool pins `path`'s text declares, the one parse `versions` and
/// `mise_lock` share: `.tool-versions` lines give a name plus its version
/// words; a TOML config's `[tools]` table gives each entry's item.
pub(super) fn pins(path: &str, text: &str) -> Result<Vec<(String, Pin)>, String> {
    if path.ends_with(".tool-versions") {
        return Ok(text
            .lines()
            .filter_map(|line| {
                let mut words = line.split('#').next().unwrap_or("").split_whitespace();
                let name = words.next()?;
                Some((
                    name.to_owned(),
                    Pin::Words(words.map(str::to_owned).collect()),
                ))
            })
            .collect());
    }
    // A `DocumentMut` so each spec's decor survives the clone into `Pin`.
    let doc = toml_edit::Document::parse(text)
        .map_err(|e| e.to_string())?
        .into_mut();
    Ok(doc
        .get("tools")
        .and_then(toml_edit::Item::as_table_like)
        .into_iter()
        .flat_map(|tools| tools.iter())
        .map(|(name, spec)| (name.to_owned(), Pin::Spec(spec.clone())))
        .collect())
}

fn value(value: &toml_edit::Value) -> Value {
    if let Some(v) = value.as_str() {
        json!(v)
    } else if let Some(v) = value.as_integer() {
        json!(v)
    } else if let Some(v) = value.as_float() {
        json!(v)
    } else if let Some(v) = value.as_bool() {
        json!(v)
    } else if let Some(v) = value.as_array() {
        Value::Array(v.iter().map(self::value).collect())
    } else if let Some(v) = value.as_inline_table() {
        Value::Object(v.iter().map(|(k, v)| (k.into(), self::value(v))).collect())
    } else {
        json!(value.to_string())
    }
}
fn item(item: &toml_edit::Item) -> Value {
    if let Some(v) = item.as_value() {
        value(v)
    } else if let Some(v) = item.as_array_of_tables() {
        Value::Array(
            v.iter()
                .map(|table| {
                    Value::Object(
                        table
                            .iter()
                            .map(|(k, v)| (k.into(), self::item(v)))
                            .collect(),
                    )
                })
                .collect(),
        )
    } else if let Some(v) = item.as_table_like() {
        Value::Object(v.iter().map(|(k, v)| (k.into(), self::item(v))).collect())
    } else {
        Value::Null
    }
}
fn parsed(text: &str) -> Result<Value, String> {
    let doc = toml_edit::Document::parse(text).map_err(|e| format!("invalid mise.lock: {e}"))?;
    Ok(Value::Object(
        doc.iter().map(|(k, v)| (k.into(), item(v))).collect(),
    ))
}
/// The top-level keys that differ between two parsed lockfiles.
fn changed(before: &Value, after: &Value) -> Vec<String> {
    let empty = serde_json::Map::new();
    let keys = |value: &Value| -> BTreeSet<String> {
        value
            .as_object()
            .unwrap_or(&empty)
            .keys()
            .cloned()
            .collect()
    };
    keys(before)
        .union(&keys(after))
        .filter(|key| before.get(key.as_str()) != after.get(key.as_str()))
        .cloned()
        .collect()
}

/// What `mise lock` runs with for its followed tools: the variables, the
/// credentials they hold, and the files written for the run, removed when
/// dropped.
type FollowedRun = (Variables, credentials::Held, context::Private);

/// Environment variables for a run, by name.
type Variables = Vec<(String, String)>;

/// The sources the project's configuration sends the selected tools to,
/// which `mise lock` runs without, by lock key.
#[derive(Default)]
struct Sources {
    /// npm tools: the package and the registry it is installed from.
    npm: BTreeMap<String, (String, String)>,
    /// pypi and pipx tools: their recorded Python index list
    /// (`pypi_indexes`).
    pypi: BTreeMap<String, String>,
    /// go tools: the `GOPROXY` list mise lists them from.
    go: BTreeMap<String, String>,
}

/// `url` when it is an https URL without credentials, as a followed source
/// is.
fn https(url: &str) -> Option<reqwest::Url> {
    reqwest::Url::parse(url).ok().filter(|url| {
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
    })
}

/// The Python indexes of a recorded index list, as `mise lock` 2026.12.0
/// reads them: the first, `pypi.registry_url`'s simple form, which mise
/// lists the tool from and makes uv's default index when it runs `uv lock`
/// for the tool's dependency graph, and the uv index strategy across all of
/// them, when there are several. `None` unless each is an https URL without
/// credentials.
fn pypi_indexes(recorded: &str) -> Option<(Option<&str>, Vec<String>)> {
    let (strategy, indexes) = patchula_mise::python_indexes(recorded);
    let indexes = indexes
        .into_iter()
        .map(|index| https(index).map(|_| index.trim_end_matches('/').to_owned()))
        .collect::<Option<Vec<_>>>()?;
    Some((strategy, indexes))
}

/// The proxies of a recorded `GOPROXY` list, when each entry is `direct`,
/// `off` or an https proxy.
fn go_proxies(chain: &str) -> Option<Vec<&str>> {
    // mise reads the list up to `off` (`parse_goproxy_value`).
    chain
        .split([',', '|'])
        .take_while(|entry| *entry != "off")
        .filter(|entry| *entry != "direct")
        .map(|proxy| https(proxy).map(|_| proxy))
        .collect()
}

/// The one source the selected tools of a backend (`kind`, by manifest name)
/// are installed from, where any is `followed`: each tool's followed source,
/// or `public`. mise reads one per run, so two fail. `None` when it is the
/// public one.
fn one_source<'a>(
    selected: &BTreeSet<String>,
    manifest: &BTreeMap<String, String>,
    kind: fn(patchula_mise::Followed<'_>) -> bool,
    followed: &'a BTreeMap<String, String>,
    public: &'a str,
    sources: &str,
) -> Result<Option<&'a str>, String> {
    if !followed.keys().any(|key| selected.contains(key)) {
        return Ok(None);
    }
    let mut found: Option<(&str, &str)> = None;
    for key in selected {
        if !manifest
            .get(key)
            .and_then(|name| patchula_mise::followed(name))
            .is_some_and(kind)
        {
            continue;
        }
        let source = followed.get(key).map_or(public, String::as_str);
        match found {
            Some((other, known)) if known != source => {
                return Err(format!(
                    "mise.lock is not regenerated: {key} and {other} are installed from different {sources}, {source} and {known}"
                ));
            }
            Some(_) => {}
            None => found = Some((key, source)),
        }
    }
    Ok(found
        .map(|(_, source)| source)
        .filter(|source| *source != public))
}

/// The variables that send `mise lock` to the Python indexes and Go module
/// proxies `sources` sends the selected tools to, and the URLs it fetches
/// there, whose credentials go with the run. mise 2026.12.0 lists a pypi
/// tool from `pypi.registry_url` and a go tool from `GOPROXY` itself, and
/// locks an exact version without listing it, wherever it is served. It
/// reads a pypi tool's own files for its dependency graph from that first
/// index alone, and runs `uv lock` for the rest with that index as the
/// default, the lowest priority, passing uv's own variables through:
/// `UV_INDEX` with every index in order puts them ahead of it, first index
/// first, as uv asks them when mise installs the tool, and
/// `UV_INDEX_STRATEGY` keeps the recorded strategy. A cargo tool needs
/// none: mise lists cargo versions from crates.io's index whatever the
/// registry, and runs no `cargo` to lock one.
fn followed_sources(
    selected: &BTreeSet<String>,
    manifest: &BTreeMap<String, String>,
    sources: &Sources,
) -> Result<(Variables, Vec<String>), String> {
    use patchula_mise::Followed;
    let mut env = Vec::new();
    let mut urls = Vec::new();
    if let Some(recorded) = one_source(
        selected,
        manifest,
        |kind| matches!(kind, Followed::Pypi(_)),
        &sources.pypi,
        patchula_mise::PYPI_SIMPLE,
        "Python indexes",
    )? {
        let (strategy, indexes) = pypi_indexes(recorded).ok_or_else(|| {
            format!(
                "mise.lock is not regenerated: {recorded} is not a list of https Python indexes"
            )
        })?;
        env.push((
            "MISE_PYPI_REGISTRY_URL".into(),
            format!("{}/{{}}/", indexes[0]),
        ));
        if let Some(strategy) = strategy {
            env.push(("UV_INDEX".into(), indexes.join(" ")));
            env.push(("UV_INDEX_STRATEGY".into(), strategy.to_owned()));
        }
        urls.extend(indexes);
    }
    if let Some(chain) = one_source(
        selected,
        manifest,
        |kind| matches!(kind, Followed::Go(_)),
        &sources.go,
        patchula_mise::DEFAULT_GOPROXY,
        "Go module proxies",
    )? {
        env.push(("GOPROXY".into(), chain.to_owned()));
        urls.extend(go_proxies(chain).into_iter().flatten().map(str::to_owned));
    }
    Ok((env, urls))
}

/// The npm user configuration that sends `mise lock` to the registries the
/// selected tools are `followed` to (lock key to npm package and registry):
/// the default registry for unscoped packages and each scope's own, with the
/// credentials among `credentials` a request there would use. Two registries
/// for the default or one scope fail, since one configuration cannot send
/// them both. `None` when no selected tool is followed.
fn followed_npmrc<'a>(
    credentials: &'a [patchula_http::Credential],
    selected: &BTreeSet<String>,
    followed: &BTreeMap<String, (String, String)>,
) -> Result<Option<(String, Vec<&'a patchula_http::Credential>)>, String> {
    let mut registries: BTreeMap<Option<&str>, &str> = BTreeMap::new();
    for (key, (package, url)) in followed.iter().filter(|(key, _)| selected.contains(*key)) {
        let scope = package
            .split_once('/')
            .map(|(scope, _)| scope)
            .filter(|scope| scope.starts_with('@'));
        if let Some(other) = registries.insert(scope, url)
            && other != url
        {
            return Err(format!(
                "mise.lock is not regenerated: {key} and another tool are installed from different registries, {url} and {other}"
            ));
        }
    }
    if registries.is_empty() {
        return Ok(None);
    }
    let mut entries: Vec<&patchula_http::Credential> = Vec::new();
    let mut npmrc = String::new();
    for (scope, url) in &registries {
        match scope {
            None => npmrc.push_str(&format!("registry={url}\n")),
            Some(scope) => npmrc.push_str(&format!("{scope}:registry={url}\n")),
        }
        if let Some(entry) = patchula_http::entry_for(credentials, url)
            && !entries.iter().any(|known| known.scope() == entry.scope())
        {
            entries.push(entry);
        }
    }
    let auth: Vec<patchula_http::Credential> = entries.iter().map(|e| (*e).clone()).collect();
    npmrc.push_str(&super::node::npm_auth(&auth));
    Ok(Some((npmrc, entries)))
}

/// The key mise records a tool under in `mise.lock`: its `BackendArg` short
/// name, which drops the bracketed options and any leading `core:`, and
/// unaliases `nodejs`, `golang` and `dotnet-core` (`BackendArg::from`,
/// `strip_opts` and `unalias_backend` in mise's source). Registry shorthands
/// stay as written: `gh` is recorded as `gh`. Only meaningful for a name
/// `patchula_mise::check` admits, whose brackets close at its end.
fn lock_key(tool: &str) -> String {
    let name = patchula_mise::split(tool).0;
    let name = name.trim_start_matches("core:");
    match name {
        "nodejs" => "node",
        "golang" => "go",
        "dotnet-core" => "dotnet",
        name => name,
    }
    .to_owned()
}

/// A parsed lockfile without its `tools` table.
fn without_tools(lock: &Value) -> Value {
    let mut lock = lock.clone();
    if let Some(top) = lock.as_object_mut() {
        top.remove("tools");
    }
    lock
}

/// The backends whose `package-pins` row the committed lock keeps and the
/// generated one dropped because a selected tool's new entry now names that
/// pin's repository itself: mise writes a kept pin only while every entry of
/// its package lacks one (`package_pins_to_write` in mise's source).
fn carried_pins(before: &Value, after: &Value, selected: &BTreeSet<String>) -> BTreeSet<String> {
    let empty = serde_json::Map::new();
    let kept = after["package-pins"].as_object().unwrap_or(&empty);
    before["package-pins"]
        .as_object()
        .unwrap_or(&empty)
        .iter()
        .filter(|(backend, pin)| {
            !kept.contains_key(*backend)
                && selected
                    .iter()
                    .filter_map(|key| after["tools"][key].as_array())
                    .flatten()
                    .any(|entry| {
                        entry["backend"].as_str() == Some(backend.as_str())
                            && entry["provenance"] == **pin
                    })
        })
        .map(|(backend, _)| backend.clone())
        .collect()
}

/// `lock` without the `package-pins` rows of `backends`, and without the
/// table once it is empty, as mise writes it.
fn without_pins(lock: &Value, backends: &BTreeSet<String>) -> Value {
    let mut lock = lock.clone();
    if let Some(top) = lock.as_object_mut()
        && let Some(pins) = top.get_mut("package-pins").and_then(Value::as_object_mut)
    {
        pins.retain(|backend, _| !backends.contains(backend));
        if pins.is_empty() {
            top.remove("package-pins");
        }
    }
    lock
}

/// Whether `after` is `before` with nothing changed but table keys left out,
/// as a mise that does not know a field writes an entry back. Arrays keep
/// their length and scalars their value.
fn omits_only(before: &Value, after: &Value) -> bool {
    match (before, after) {
        (Value::Object(before), Value::Object(after)) => after.iter().all(|(key, after)| {
            before
                .get(key)
                .is_some_and(|before| omits_only(before, after))
        }),
        (Value::Array(before), Value::Array(after)) => {
            before.len() == after.len()
                && before
                    .iter()
                    .zip(after)
                    .all(|(before, after)| omits_only(before, after))
        }
        (before, after) => before == after,
    }
}

/// One table section of a lockfile: its header line through the line before
/// the next header, the `tools` entry it belongs to, if any, and the backend
/// of the `package-pins` row it holds, if it is one.
struct Section<'a> {
    tool: Option<String>,
    pin: Option<String>,
    text: &'a str,
}

/// `text` split at its table headers: what precedes the first header, then
/// each section. A header starts in the first column, as mise writes it; a
/// first-column `[` line that is no header is refused rather than guessed.
fn sections(text: &str) -> Result<(&str, Vec<Section<'_>>), String> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with('[') {
            let header = line.trim_end();
            let inner = header
                .strip_prefix("[[")
                .and_then(|rest| rest.strip_suffix("]]"))
                .or_else(|| {
                    header
                        .strip_prefix('[')
                        .and_then(|rest| rest.strip_suffix(']'))
                })
                .ok_or_else(|| format!("mise.lock: unreadable table header {header}"))?;
            let keys = toml_edit::Key::parse(inner.trim())
                .map_err(|e| format!("mise.lock: unreadable table header {header}: {e}"))?;
            let tool = match keys.as_slice() {
                [tools, tool, ..] if tools.get() == "tools" => Some(tool.get().to_owned()),
                _ => None,
            };
            let pin = match keys.as_slice() {
                [pins, backend] if pins.get() == "package-pins" => Some(backend.get().to_owned()),
                _ => None,
            };
            starts.push((offset, tool, pin));
        }
        offset += line.len();
    }
    let preamble = &text[..starts.first().map_or(text.len(), |(start, ..)| *start)];
    let sections = starts
        .iter()
        .enumerate()
        .map(|(i, (start, tool, pin))| Section {
            tool: tool.clone(),
            pin: pin.clone(),
            text: &text[*start..starts.get(i + 1).map_or(text.len(), |(next, ..)| *next)],
        })
        .collect();
    Ok((preamble, sections))
}

/// `text`, a lockfile `mise lock` wrote, without each entry of a tool in
/// `requested` whose recorded requests (`specifiers`) are none of the ones
/// its declaration makes, along with that entry's platform tables. Relocking
/// one tool to a new version, mise keeps the old version's entry beside the
/// new one for some backends (`packslip:` among them, as of 2026.12), where a
/// whole-configuration `mise lock` prunes it as no longer requested. A tool
/// whose entries are all unrequested, or one with no readable request, is
/// left for the caller's checks to refuse.
fn without_unrequested(
    text: &str,
    requested: &BTreeMap<String, BTreeSet<String>>,
) -> Result<String, String> {
    let lock = parsed(text)?;
    let mut stale: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
    for (key, requests) in requested
        .iter()
        .filter(|(_, requests)| !requests.is_empty())
    {
        let Some(entries) = lock["tools"][key.as_str()].as_array() else {
            continue;
        };
        let unrequested: BTreeSet<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry["specifiers"].as_array().is_some_and(|specifiers| {
                    !specifiers
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|specifier| requests.contains(specifier))
                })
            })
            .map(|(i, _)| i)
            .collect();
        if !unrequested.is_empty() && unrequested.len() < entries.len() {
            stale.insert(key, unrequested);
        }
    }
    if stale.is_empty() {
        return Ok(text.to_owned());
    }
    let (preamble, sections) = sections(text)?;
    let mut out = String::from(preamble);
    // Each tool's entries in file order, and whether the current one goes.
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    let mut dropping: BTreeMap<&str, bool> = BTreeMap::new();
    for section in &sections {
        if let Some(tool) = section.tool.as_deref()
            && let Some(unrequested) = stale.get(tool)
        {
            if section.text.starts_with("[[") {
                let index = seen.entry(tool).or_default();
                dropping.insert(tool, unrequested.contains(index));
                *index += 1;
            }
            if dropping.get(tool).copied().unwrap_or(false) {
                continue;
            }
        }
        out.push_str(section.text);
    }
    Ok(out)
}

/// The committed lockfile with each `take` tool's sections replaced by the
/// generated lockfile's and the `package-pins` rows of `unpin` removed, every
/// other byte kept. A taken tool the committed lock lacks is inserted before
/// the first tool that sorts after it.
fn graft(
    original: &str,
    generated: &str,
    take: &BTreeSet<String>,
    unpin: &BTreeSet<String>,
) -> Result<String, String> {
    let (preamble, committed) = sections(original)?;
    let rows: BTreeSet<&str> = committed.iter().filter_map(|s| s.pin.as_deref()).collect();
    if unpin.iter().any(|backend| !rows.contains(backend.as_str())) {
        return Err("mise lock dropped a package pin in a form the Count cannot graft".into());
    }
    let (_, fresh) = sections(generated)?;
    let mut blocks: BTreeMap<&str, String> = BTreeMap::new();
    for section in &fresh {
        if let Some(tool) = section.tool.as_deref().filter(|tool| take.contains(*tool)) {
            let block = blocks.entry(tool).or_default();
            block.push_str(section.text);
        }
    }
    // A block cut from the end of the generated file may lack the blank
    // line that separates it from the next section.
    for block in blocks.values_mut() {
        if !block.ends_with("\n\n") {
            block.push_str(if block.ends_with('\n') { "\n" } else { "\n\n" });
        }
    }
    let present: BTreeSet<&str> = committed.iter().filter_map(|s| s.tool.as_deref()).collect();
    let mut inserts: Vec<&str> = blocks
        .keys()
        .copied()
        .filter(|tool| !present.contains(tool))
        .collect();
    inserts.reverse();
    let mut out = String::from(preamble);
    let mut emitted = BTreeSet::new();
    for section in &committed {
        if section
            .pin
            .as_ref()
            .is_some_and(|backend| unpin.contains(backend))
        {
            continue;
        }
        if let Some(tool) = section.tool.as_deref() {
            while inserts.last().is_some_and(|insert| *insert < tool) {
                out.push_str(&blocks[inserts.pop().unwrap()]);
            }
            if take.contains(tool) {
                if emitted.insert(tool) {
                    out.push_str(blocks.get(tool).ok_or(
                        "mise lock wrote a selected tool in a form the Count cannot graft",
                    )?);
                }
                continue;
            }
        }
        out.push_str(section.text);
    }
    while let Some(insert) = inserts.pop() {
        out.push_str(&blocks[insert]);
    }
    // The file ends as the committed one does.
    let ending = if original.ends_with('\n') { "\n" } else { "" };
    Ok(format!("{}{ending}", out.trim_end()))
}

fn platforms(entries: &Value) -> BTreeSet<String> {
    entries
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| {
            entry
                .as_object()
                .into_iter()
                .flatten()
                .flat_map(|(key, value)| {
                    if let Some(platform) = key.strip_prefix("platforms.") {
                        vec![platform.into()]
                    } else if key == "platforms" {
                        value
                            .as_object()
                            .into_iter()
                            .flatten()
                            .map(|(name, _)| name.clone())
                            .collect()
                    } else {
                        Vec::new()
                    }
                })
        })
        .collect()
}

/// The dependency graphs a `mise.lock` entry can hold, each with the file
/// mise digests in its sidecar directory (`GRAPH_FILE` in mise's
/// `src/lockfile/graph.rs`).
const GRAPHS: [(&str, &str); 2] = [("aube", "aube-lock.yaml"), ("uv", "uv.lock")];

/// A dependency graph an entry keeps in a sidecar directory:
/// `aube = { path = ".mise/locks/npm-x/1.0.0", digest = "sha256:…" }`.
struct Sidecar {
    graph: &'static str,
    /// The file in the directory the digest covers.
    file: &'static str,
    /// The directory, relative to the lockfile's.
    path: String,
    digest: String,
}

/// The sidecars `entry` points at. A graph written inline, as mise did
/// before sidecars, points at none. A path mise would not write (absolute,
/// `.`, `..`, empty segments, a backslash) is refused.
fn sidecars(entry: &Value) -> Result<Vec<Sidecar>, String> {
    let mut out = Vec::new();
    for (graph, file) in GRAPHS {
        let Some(path) = entry.get(graph).and_then(|value| value.get("path")) else {
            continue;
        };
        let path = path
            .as_str()
            .filter(|path| {
                !path.contains('\\')
                    && path
                        .split('/')
                        .all(|segment| !matches!(segment, "" | "." | ".."))
            })
            .ok_or_else(|| {
                format!(
                    "mise.lock points a dependency graph at {path}, which the Count does not follow"
                )
            })?;
        let digest = entry[graph]["digest"]
            .as_str()
            .ok_or("mise.lock points at a dependency graph without its digest")?;
        out.push(Sidecar {
            graph,
            file,
            path: path.to_owned(),
            digest: digest.to_owned(),
        });
    }
    Ok(out)
}

/// The graph kinds any of `entries` holds, inline or in a sidecar.
fn graph_kinds(entries: &Value) -> BTreeSet<&'static str> {
    GRAPHS
        .iter()
        .map(|(graph, _)| *graph)
        .filter(|graph| {
            entries
                .as_array()
                .into_iter()
                .flatten()
                .any(|entry| entry.get(*graph).is_some())
        })
        .collect()
}

/// The digest mise records for a graph file: SHA-256 of its text with CRLF
/// line endings made LF (`digest_text` in mise's `src/lockfile/graph.rs`).
pub(super) fn graph_digest(text: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(text.replace("\r\n", "\n").as_bytes());
    format!(
        "sha256:{}",
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

/// The committed files below the repository directory `dir`, by their path
/// below it.
fn files_below<'a>(
    baseline: &'a BTreeMap<String, BaseFile>,
    dir: &str,
) -> BTreeMap<&'a str, &'a str> {
    let prefix = format!("{dir}/");
    baseline
        .range(prefix.clone()..)
        .take_while(|(path, _)| path.starts_with(&prefix))
        .map(|(path, file)| (&path[prefix.len()..], file.content.as_str()))
        .collect()
}

/// The versions a declaration requests, or `None` for a form that is not a
/// version string, a table whose `version` is a string or an array of
/// strings (and whose options are values), or an array of those.
fn request_list(spec: &toml_edit::Item) -> Option<Vec<String>> {
    fn table(table: &dyn toml_edit::TableLike, out: &mut Vec<String>) -> Option<()> {
        table
            .iter()
            .filter(|(key, _)| *key != "version")
            .try_for_each(|(_, value)| value.as_value().map(|_| ()))?;
        match table.get("version")?.as_value()? {
            toml_edit::Value::Array(versions) => {
                for version in versions.iter() {
                    out.push(version.as_str()?.to_owned());
                }
            }
            version => out.push(version.as_str()?.to_owned()),
        }
        Some(())
    }
    fn each(value: &toml_edit::Value, out: &mut Vec<String>) -> Option<()> {
        if let Some(version) = value.as_str() {
            out.push(version.to_owned());
            Some(())
        } else if let Some(values) = value.as_array() {
            values.iter().try_for_each(|value| each(value, out))
        } else {
            table(value.as_inline_table()?, out)
        }
    }
    let mut out = Vec::new();
    match spec.as_value() {
        Some(value) => each(value, &mut out)?,
        None => table(spec.as_table_like()?, &mut out)?,
    }
    Some(out)
}

/// The tool arguments a declaration hands mise: the name, with each
/// request's options in brackets as a lookup passes them.
fn arguments(name: &str, spec: &toml_edit::Item) -> Result<Vec<String>, String> {
    let bracketed = |table: &dyn toml_edit::TableLike| {
        patchula_mise::bracketed(name, table)
            .map_err(|e| format!("mise.lock is not regenerated: {name}: {e}"))
    };
    let unreadable =
        || format!("mise.lock is not regenerated: {name} has a declaration the Count cannot check");
    match spec {
        toml_edit::Item::Table(table) => Ok(vec![bracketed(table)?]),
        toml_edit::Item::Value(toml_edit::Value::InlineTable(table)) => Ok(vec![bracketed(table)?]),
        toml_edit::Item::Value(toml_edit::Value::String(_)) => Ok(vec![name.to_owned()]),
        toml_edit::Item::Value(toml_edit::Value::Array(requests)) => requests
            .iter()
            .map(|request| match request {
                toml_edit::Value::String(_) => Ok(name.to_owned()),
                toml_edit::Value::InlineTable(table) => bracketed(table),
                _ => Err(unreadable()),
            })
            .collect(),
        _ => Err(unreadable()),
    }
}

/// mise's lockfile name for a directory's base configurations.
const MISE_LOCK: &str = "mise.lock";

/// Whether a mise run may read `path` though no file role names it: a file
/// the repository's mise file selection takes that mise does not load by its
/// name, so a tool list, a TOML task file or a file task.
pub(super) fn listed(scanner: &patchula_manager::Scanner, path: &str) -> bool {
    !patchula_manager::mise_loaded_by_name(path) && scanner.selected(Manager::Mise, path)
}

/// The files in `directory` itself that the repository's mise file
/// selection takes and that mise reads neither by name nor as a task file
/// any configuration includes: tool lists only a mise.lock beside them
/// records.
fn tools_files(
    config: &Config,
    baseline: &BTreeMap<String, BaseFile>,
    directory: &str,
) -> Result<Vec<String>, Failure> {
    let scanner = patchula_manager::Scanner::new(config)?;
    let candidates: Vec<&String> = baseline
        .keys()
        .filter(|path| {
            super::directory(path) == directory && path.ends_with(".toml") && listed(&scanner, path)
        })
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut included = BTreeSet::new();
    for (path, file) in baseline
        .iter()
        .filter(|(path, _)| path.ends_with(".toml") && patchula_manager::mise_loaded_by_name(path))
    {
        let doc = toml_edit::Document::parse(file.content.as_str()).map_err(|e| e.to_string())?;
        for include in doc
            .get("task_config")
            .and_then(|section| section.get("includes"))
            .and_then(toml_edit::Item::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml_edit::Value::as_str)
        {
            // A configuration in a folder (`.config/mise.toml`) includes
            // from the folder it configures.
            let root = patchula_manager::mise_config_root(path)
                .map_or_else(|| super::directory(path), |root| root.trim_end_matches('/'));
            included.extend(patchula_manager::included_files(
                root,
                include,
                baseline.keys().map(String::as_str),
            ));
        }
    }
    Ok(candidates
        .into_iter()
        .filter(|path| !included.contains(path.as_str()))
        .cloned()
        .collect())
}

/// Whether `backend`, as a lockfile entry records it, is one the tool
/// recorded under `key` installs from by its name: never one with options
/// in brackets or a plugin backend;
/// the name itself for one that names its backend; and for a short name, a
/// core tool or a backend mise's registry lists for it.
fn admitted_backend(key: &str, backend: &str) -> bool {
    // mise records options apart from the backend and uses a recorded
    // backend whole, so one that carries them is none mise wrote.
    if backend.contains(['[', ']']) || patchula_mise::plugin_backend(backend) {
        return false;
    }
    if key.contains(':') {
        return backend == key;
    }
    backend.strip_prefix("core:") == Some(key)
        || patchula_mise::backends(key)
            .iter()
            .any(|listed| patchula_mise::split(listed).0 == backend)
}

/// The variables that keep a `mise lock` run to the scratch tree below
/// `work`: no configuration in a directory above it, where the runner's
/// cache may sit below an operator's own project, and no system or global
/// configuration, which point at empty files written in `work` itself.
/// mise reads configuration from every directory up to the root unless a
/// ceiling stops it, the ceiling's own directory excluded, and the system
/// configuration from `/etc/mise` whatever `HOME` is.
fn isolated(work: &Path) -> Result<Variables, String> {
    let empty = work.join("none.toml");
    std::fs::write(&empty, "").map_err(|e| e.to_string())?;
    let empty = empty.to_string_lossy().into_owned();
    Ok(vec![
        (
            "MISE_CEILING_PATHS".into(),
            work.to_string_lossy().into_owned(),
        ),
        ("MISE_GLOBAL_CONFIG_FILE".into(), empty.clone()),
        ("MISE_SYSTEM_CONFIG_FILE".into(), empty),
    ])
}

/// Whether `version` names one version the way mise resolves a pipx or go
/// tool's version without listing versions: a plain `X.Y.Z` of numbers
/// without leading zeros, with no `v`, pre-release or build suffix. mise
/// lists anything else, strict `SemVer` with a suffix included, so this
/// errs toward refusing.
fn exact(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
        })
}

/// `chain`, a `GOPROXY` list, ending at the first proxy `login` names: a
/// proxy that needs the operator's login answers without one, and the list
/// must then fail rather than move on to another proxy or `direct`, which
/// could serve a module of the same path from elsewhere.
fn ending_at_login(chain: &str, login: impl Fn(&str) -> bool) -> String {
    let mut start = 0;
    let ends = chain
        .char_indices()
        .filter(|(_, c)| matches!(c, ',' | '|'))
        .map(|(at, _)| at)
        .chain(std::iter::once(chain.len()));
    for end in ends {
        let entry = &chain[start..end];
        // mise reads nothing after `off`.
        if entry == "off" {
            break;
        }
        if entry != "direct" && login(entry) {
            return chain[..end].to_owned();
        }
        start = end + 1;
    }
    chain.to_owned()
}

/// The files mise keeps in a sidecar directory: each graph's project and
/// lock (`files` of `AubeLock` and `UvLock` in mise's
/// `src/lockfile/graph.rs`).
const SIDECAR_FILES: [&str; 4] = [
    "package.json",
    "aube-lock.yaml",
    "pyproject.toml",
    "uv.lock",
];

/// The lockfile key that lists the tool stubs a lockfile records.
const TOOL_STUBS: &str = "tool-stubs";

/// `text`, a lockfile, without its `tool-stubs` list.
fn without_tool_stubs(text: &str) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("invalid mise.lock: {e}"))?;
    if doc.remove(TOOL_STUBS).is_none() {
        return Ok(text.to_owned());
    }
    Ok(doc.to_string())
}

/// `text`, a lockfile, with the entries of the tools in `keep` alone, and
/// everything that is no tool entry: its metadata and package pins, without
/// its `tool-stubs` list.
fn only(text: &str, keep: &BTreeSet<String>) -> Result<String, String> {
    let stripped = without_tool_stubs(text)?;
    let (preamble, sections) = sections(&stripped)?;
    let mut out = String::from(preamble);
    for section in sections {
        if section.tool.as_ref().is_none_or(|tool| keep.contains(tool)) {
            out.push_str(section.text);
        }
    }
    Ok(out)
}

/// Fails on a committed entry the Count would not hand mise: one recorded
/// from a backend its name does not pick (`admitted_backend`), or one with a
/// URL that holds a login, which mise downloads as recorded, `url_api` and
/// all, to check a weak checksum (`upgrade_weak_pins_recorded_with_a_login`
/// in mise's `src/lockfile/generate.rs`) where it trusts the lockfile, which
/// safe mode keeps it from doing.
fn entries_admitted(lock_path: &str, tools: &Value) -> Result<(), String> {
    fn login(value: &Value) -> bool {
        match value {
            Value::String(text) => reqwest::Url::parse(text)
                .is_ok_and(|url| !url.username().is_empty() || url.password().is_some()),
            Value::Array(values) => values.iter().any(login),
            Value::Object(fields) => fields.values().any(login),
            _ => false,
        }
    }
    for (key, entries) in tools.as_object().into_iter().flatten() {
        for entry in entries.as_array().into_iter().flatten() {
            if let Some(backend) = entry["backend"].as_str()
                && !admitted_backend(key, backend)
            {
                return Err(format!(
                    "{lock_path} is not regenerated: it records {key} from the backend {backend}, not one its name picks"
                ));
            }
            if login(entry) {
                return Err(format!(
                    "{lock_path} is not regenerated: it records a URL with a login for {key}"
                ));
            }
        }
    }
    Ok(())
}

impl Runner {
    /// What sends `mise lock` to the sources the selected tools are
    /// followed to: the npm user configuration (`followed_npmrc`), with the
    /// operator's credentials for those registries, and the Python index and
    /// Go proxies (`followed_sources`). Files are written for the run, named
    /// after the lockfile it writes.
    fn followed_registries(
        &self,
        driver: &Path,
        lock_path: &str,
        selected: &BTreeSet<String>,
        manifest: &BTreeMap<String, String>,
        sources: &Sources,
    ) -> Result<FollowedRun, Failure> {
        let mut written = context::Private::default();
        let mut env: Vec<(String, String)> = Vec::new();
        let mut entries: Vec<&patchula_http::Credential> = Vec::new();
        let name = hash(lock_path.as_bytes());
        if let Some((npmrc, used)) = followed_npmrc(&self.registries, selected, &sources.npm)? {
            let config = driver.join(format!("mise-lock-{name}.npmrc"));
            written.write(&config, &npmrc)?;
            env.push((
                "NPM_CONFIG_USERCONFIG".into(),
                config.to_string_lossy().into_owned(),
            ));
            entries.extend(used);
        }
        let (variables, _) = followed_sources(selected, manifest, sources)?;
        let modules: Vec<&str> = selected
            .iter()
            .filter_map(|key| match patchula_mise::followed(key) {
                Some(patchula_mise::Followed::Go(path)) if sources.go.contains_key(key) => {
                    Some(path)
                }
                _ => None,
            })
            .collect();
        let login = |proxy: &str| modules.iter().any(|module| self.go_login(proxy, module));
        env.extend(variables.into_iter().map(|(key, value)| {
            let value = if key == "GOPROXY" {
                ending_at_login(&value, login)
            } else {
                value
            };
            (key, value)
        }));
        Ok((env, credentials::Held::of(entries), written))
    }

    /// The operator entry that gives a request for `url` a login: the one
    /// that claims it, the longest prefix that covers it, unless that entry
    /// is anonymous, which marks the URL open. An entry whose secret could
    /// not be read still claims it.
    fn login_at(&self, url: &str) -> Option<&patchula_http::Credential> {
        patchula_http::entry_for(&self.entries, url)
            .filter(|entry| entry.auth != patchula_http::Auth::Anonymous)
    }

    /// Whether the Python index at `url` needs the operator's login: an
    /// entry gives it one (`login_at`), or an entry with credentials lies
    /// below it. A URL the Count cannot read counts as one.
    fn has_login(&self, url: &str) -> bool {
        let Ok(source) = reqwest::Url::parse(url) else {
            return true;
        };
        self.login_at(url).is_some()
            || self.entries.iter().any(|entry| {
                entry.auth != patchula_http::Auth::Anonymous
                    && reqwest::Url::parse(entry.prefix()).is_ok_and(|prefix| {
                        let base = source.path().trim_end_matches('/');
                        prefix.scheme() == source.scheme()
                            && prefix.host_str() == source.host_str()
                            && prefix.port_or_known_default() == source.port_or_known_default()
                            && prefix
                                .path()
                                .strip_prefix(base)
                                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                    })
            })
    }

    /// Whether mise's listing of the go module `path` at `proxy` needs the
    /// operator's login: an entry gives one (`login_at`) to the version list
    /// of any module path mise tries for it, written as a proxy writes it,
    /// with each capital letter as `!` and the letter.
    pub(super) fn go_login(&self, proxy: &str, path: &str) -> bool {
        patchula_mise::go_module_candidates(path)
            .into_iter()
            .any(|module| {
                let escaped: String = module
                    .chars()
                    .flat_map(|c| {
                        if c.is_ascii_uppercase() {
                            vec!['!', c.to_ascii_lowercase()]
                        } else {
                            vec![c]
                        }
                    })
                    .collect();
                self.login_at(&format!(
                    "{}/{escaped}/@v/list",
                    proxy.trim_end_matches('/')
                ))
                .is_some()
            })
    }

    /// The entry that gives the npm `package`'s requests at `registry` a
    /// login: the one that claims its packument, at the name with its `/`
    /// written `%2F`, as aube asks for it (`packument_url` in
    /// aube-registry).
    fn npm_login(&self, registry: &str, package: &str) -> Option<&patchula_http::Credential> {
        let base = registry.trim_end_matches('/');
        self.login_at(&format!("{base}/{}", package.replace('/', "%2F")))
    }

    /// Fails a run that would need the operator's login for a followed
    /// Python index or Go proxy. `mise lock` runs in safe mode, which sends
    /// mise's own requests for a tool the project declares without a netrc
    /// login: it reads a pipx tool's files there for its dependency graph at
    /// any version, and lists a go tool's versions there for anything but an
    /// exact version (`exact`) or a bump. An npm registry keeps its login,
    /// which aube reads from the npm user configuration, when the run can
    /// write it there.
    fn refuse_logged_in_sources(
        &self,
        selected: &BTreeSet<String>,
        manifest: &BTreeMap<String, String>,
        sources: &Sources,
        requests: &BTreeMap<String, BTreeSet<String>>,
        maintenance: bool,
    ) -> Result<(), String> {
        let urls = |key: &str| -> Vec<String> {
            if let Some(recorded) = sources.pypi.get(key) {
                pypi_indexes(recorded)
                    .map(|(_, urls)| urls)
                    .unwrap_or_default()
            } else if let Some(chain) = sources.go.get(key) {
                go_proxies(chain)
                    .into_iter()
                    .flatten()
                    .map(str::to_owned)
                    .collect()
            } else {
                Vec::new()
            }
        };
        for key in selected {
            // A followed npm registry gets the login of the entry that covers
            // it in the npm user configuration, when that entry is one the
            // operator gives tools. An entry that gives the package's
            // requests a login and is any other, such as one below the
            // registry for one scope, which that configuration cannot
            // express, would leave aube to ask without it.
            if let Some((package, registry)) = sources.npm.get(key) {
                let written = patchula_http::entry_for(&self.registries, registry);
                if self.npm_login(registry, package).is_some_and(|login| {
                    written.is_none_or(|written| written.scope() != login.scope())
                }) {
                    let host = reqwest::Url::parse(registry)
                        .ok()
                        .and_then(|url| url.host_str().map(str::to_owned))
                        .unwrap_or_else(|| registry.clone());
                    let name = manifest.get(key).map_or(key.as_str(), String::as_str);
                    return Err(format!(
                        "mise.lock is not regenerated: the operator's login for {host}, the private registry {name} follows, is not one mise lock can hand aube"
                    ));
                }
            }
            let module = match patchula_mise::followed(key) {
                Some(patchula_mise::Followed::Go(path)) => Some(path),
                _ => None,
            };
            let Some(url) = urls(key).into_iter().find(|url| match module {
                Some(module) if sources.go.contains_key(key) => self.go_login(url, module),
                _ => self.has_login(url),
            }) else {
                continue;
            };
            let host = reqwest::Url::parse(&url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or(url);
            let name = manifest.get(key).map_or(key.as_str(), String::as_str);
            let what = if sources.pypi.contains_key(key) {
                // mise reads a pipx tool's files there for its dependency
                // graph whatever the version.
                Some("to read its dependency graph")
            } else if maintenance
                || requests.get(key).is_none_or(|requests| {
                    requests.is_empty() || !requests.iter().all(|r| exact(r))
                })
            {
                Some("to list its versions")
            } else {
                None
            };
            if let Some(what) = what {
                return Err(format!(
                    "mise.lock is not regenerated: mise lock runs in safe mode, which sends no login to {host}, the private registry {name} follows, {what}"
                ));
            }
        }
        Ok(())
    }

    /// Each lockfile the mise jobs of one directory name: `mise.lock`, and
    /// an environment's `mise.<env>.lock`, which mise writes for that
    /// environment's configurations alone.
    pub(super) async fn mise_lock(
        &self,
        context: context::Context<'_>,
        jobs: &[&Job],
    ) -> Result<BTreeSet<String>, Failure> {
        let lockfiles: BTreeSet<&str> = jobs
            .iter()
            .map(|job| job.lockfile.as_deref().unwrap_or(MISE_LOCK))
            .collect();
        let mut sidecars = BTreeSet::new();
        for lockfile in lockfiles {
            let these: Vec<&Job> = jobs
                .iter()
                .copied()
                .filter(|job| job.lockfile.as_deref().unwrap_or(MISE_LOCK) == lockfile)
                .collect();
            sidecars.extend(self.mise_lockfile(context, &these, lockfile).await?);
        }
        Ok(sidecars)
    }

    /// The lockfile `lockfile` of the jobs' directory, as `mise lock` writes
    /// it in a scratch tree of the repository's mise files that the Count
    /// rewrote through a section allowlist (`scratch::tree`). mise decides
    /// which of the files it reads, how it layers them and where it locks
    /// their tools, in safe mode and without global or system configuration
    /// or any above the tree; the Count checks what it wrote.
    async fn mise_lockfile(
        &self,
        context: context::Context<'_>,
        jobs: &[&Job],
        lockfile: &str,
    ) -> Result<BTreeSet<String>, Failure> {
        let context::Context {
            driver,
            root,
            baseline,
            directory,
            config,
            maintenance,
            ..
        } = context;
        let lock_path = context::join(directory, lockfile);
        // An environment's lockfile is written from that environment's
        // configuration, which mise reads under `MISE_ENV`.
        let env = lockfile
            .strip_prefix("mise.")
            .and_then(|rest| rest.strip_suffix(".lock"));
        let original = &baseline
            .get(&lock_path)
            .ok_or_else(|| format!("missing committed {lock_path}"))?
            .content;
        let before = parsed(original)?;
        let old_tools = before["tools"]
            .as_object()
            .ok_or_else(|| format!("{lock_path} has no tool entries"))?;
        let mut selected: BTreeSet<String> = if maintenance {
            old_tools.keys().cloned().collect()
        } else {
            jobs.iter()
                .filter_map(|job| job.package().map(lock_key))
                .collect()
        };
        let mut sources = Sources::default();
        for (name, registry) in jobs.iter().flat_map(|job| &job.registries) {
            use patchula_mise::Followed;
            let key = lock_key(name);
            let usable = match patchula_mise::followed(name) {
                Some(Followed::Npm(package)) => https(registry).map(|url| {
                    sources
                        .npm
                        .insert(key.clone(), (package.to_owned(), url.to_string()));
                }),
                Some(Followed::Pypi(_)) => pypi_indexes(registry).map(|_| {
                    sources.pypi.insert(key.clone(), registry.clone());
                }),
                Some(Followed::Go(_)) => go_proxies(registry).map(|_| {
                    sources.go.insert(key.clone(), registry.clone());
                }),
                Some(Followed::Cargo(_)) => (!maintenance).then_some(()),
                None => None,
            };
            if usable.is_none() {
                if maintenance {
                    selected.remove(&key);
                    continue;
                }
                return Err(format!(
                    "mise.lock is not regenerated: {name} is installed from {registry}, where `mise lock` cannot resolve it"
                )
                .into());
            }
        }
        // The configurations mise writes to this lockfile, by their names.
        let writes_here: Vec<&String> = baseline
            .keys()
            .filter(|path| {
                let leaf = path.rsplit('/').next().unwrap_or(path);
                !patchula_manager::mise_local_config(leaf)
                    && patchula_manager::mise_lockfile_of(path).as_deref()
                        == Some(lock_path.as_str())
            })
            .collect();
        // A file the repository gives the mise manager that mise reads
        // neither by its name nor as a task file is a tool list only, and a
        // mise.lock beside it records that list alone, as mise would for a
        // configuration of exactly those tools.
        let lists = if env.is_none() {
            tools_files(config, baseline, directory)?
        } else {
            Vec::new()
        };
        // mise runs where the configurations that write the lockfile are
        // rooted, as `mise lock` is run for them; beside a tool list, in its
        // directory.
        let at = if lists.is_empty() {
            writes_here
                .iter()
                .filter_map(|path| patchula_manager::mise_config_root(path))
                .map(|root| root.trim_end_matches('/'))
                .max_by_key(|root| root.len())
                .unwrap_or(directory)
                .to_owned()
        } else {
            directory.to_owned()
        };
        // The selected tools' committed sidecars go with the lockfile, mise's
        // own files alone; any other entry's sidecar is missing, which mise
        // keeps as it is. A sidecar two entries share could not be replaced
        // for one of them.
        let mut candidate_dirs = BTreeSet::new();
        let mut other_dirs = BTreeSet::new();
        for (key, entries) in old_tools {
            for entry in entries.as_array().into_iter().flatten() {
                for sidecar in sidecars(entry)? {
                    if selected.contains(key) {
                        candidate_dirs.insert(sidecar.path);
                    } else {
                        other_dirs.insert(sidecar.path);
                    }
                }
            }
        }
        if let Some(shared) = candidate_dirs.intersection(&other_dirs).next() {
            return Err(format!(
                "mise.lock points a selected tool and another at one dependency sidecar, {shared}"
            )
            .into());
        }
        let mut sidecar_files: BTreeMap<String, &str> = BTreeMap::new();
        for dir in &candidate_dirs {
            let repository = context::join(directory, dir);
            if !patchula_manager::mise_sidecar(&repository) {
                return Err(format!(
                    "mise.lock keeps a dependency graph at {repository}, outside mise's sidecar directory"
                )
                .into());
            }
            for (path, text) in files_below(baseline, &repository) {
                if !SIDECAR_FILES.contains(&path) {
                    return Err(format!(
                        "mise.lock keeps {repository}/{path} in a dependency sidecar, which holds mise's own files alone"
                    )
                    .into());
                }
                sidecar_files.insert(format!("{repository}/{path}"), text);
            }
        }
        let sidecar_paths: BTreeSet<String> = sidecar_files.keys().cloned().collect();
        let tree = if lists.is_empty() {
            scratch::tree(root, baseline, &selected, &at, env, &sidecar_paths).await?
        } else {
            if let Some(beside) = writes_here
                .iter()
                .find(|path| super::directory(path.as_str()) == directory)
            {
                return Err(format!(
                    "{lock_path} sits beside the configuration {beside} and the tool list {}; the Count cannot tell which it locks",
                    lists[0]
                )
                .into());
            }
            scratch::list_tree(root, baseline, &lists, directory, &selected).await?
        };
        // Each selected lock key, with the one manifest name the tree
        // declares it by and every version any declaration of it requests.
        let mut manifest: BTreeMap<String, String> = BTreeMap::new();
        let mut requests: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        // Each declaration's versions: mise records all of a declaration's
        // requests or none, when another declaration replaces it.
        let mut each: BTreeMap<String, Vec<BTreeSet<String>>> = BTreeMap::new();
        for declaration in &tree.written {
            let key = lock_key(&declaration.name);
            if !selected.contains(&key) {
                continue;
            }
            if let Some(other) = manifest.insert(key.clone(), declaration.name.clone())
                && other != declaration.name
            {
                return Err(format!(
                    "mise.lock records {} and {other} under one name; the Count cannot tell which to lock",
                    declaration.name
                )
                .into());
            }
            let versions: Vec<String> = request_list(&declaration.spec)
                .into_iter()
                .flatten()
                .collect();
            each.entry(key.clone())
                .or_default()
                .push(versions.iter().cloned().collect());
            requests.entry(key).or_default().extend(versions);
        }
        // Maintenance relocks each entry a written file declares. One no
        // file declares stays as locked: a whole `mise lock` would drop it,
        // but the checkout holds only the files the Count's own selection
        // takes, so a file mise reads and the Count did not check out would
        // lose its tools' entries.
        if maintenance {
            selected.retain(|key| manifest.contains_key(key));
            if selected.is_empty() {
                return Ok(BTreeSet::new());
            }
        }
        if selected.is_empty() || selected.iter().any(|key| !manifest.contains_key(key)) {
            return Err("mise.lock tool has no literal project declaration".into());
        }
        self.refuse_logged_in_sources(&selected, &manifest, &sources, &requests, maintenance)?;
        // A run may share the `public` cache partition when every tool the
        // tree declares fetches from the source its name picks: mise
        // resolves all of them, not only the selected.
        let mut public = true;
        for declaration in &tree.written {
            public &= arguments(&declaration.name, &declaration.spec)?
                .iter()
                .all(|tool| patchula_mise::public_source(tool));
        }
        // The tree lies in a directory of its own in the system's temporary
        // directory, apart from the run's checkout and driver, so no relative
        // path from it reaches either; `scratch::tree` already writes none
        // that leaves the tree.
        let holder = tempfile::Builder::new()
            .prefix("patchula-mise-lock-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let work = holder.path().to_path_buf();
        let scratch = work.join("repo");
        std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
        for (path, (text, executable)) in &tree.files {
            write(&scratch, path, text)?;
            if *executable {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(
                    scratch.join(path),
                    std::fs::Permissions::from_mode(0o755),
                )
                .map_err(|e| e.to_string())?;
            }
        }
        // The lockfile holds the selected tools' committed entries alone,
        // each one the Count would hand mise; every other entry stays out of
        // mise's reach and is grafted back as committed.
        let committed = only(original, &selected)?;
        let reduced = parsed(&committed)?;
        entries_admitted(&lock_path, &reduced["tools"])?;
        write(&scratch, &lock_path, &committed)?;
        // The sidecars of the tools still selected, which maintenance may
        // have narrowed.
        let mut selected_dirs = BTreeSet::new();
        for (_, entries) in old_tools.iter().filter(|(key, _)| selected.contains(*key)) {
            for entry in entries.as_array().into_iter().flatten() {
                for sidecar in sidecars(entry)? {
                    selected_dirs.insert(sidecar.path);
                }
            }
        }
        for dir in &selected_dirs {
            let prefix = format!("{}/", context::join(directory, dir));
            for (path, text) in sidecar_files.range(prefix.clone()..) {
                if !path.starts_with(&prefix) {
                    break;
                }
                write(&scratch, path, text)?;
            }
        }
        let cwd = scratch.join(&at);
        std::fs::create_dir_all(&cwd).map_err(|e| e.to_string())?;
        let mut existing_platforms: BTreeSet<_> = selected
            .iter()
            .flat_map(|name| platforms(&before["tools"][name]))
            .collect();
        if existing_platforms.is_empty() {
            existing_platforms = old_tools.values().flat_map(platforms).collect();
        }
        let mut args = vec![
            "--cd".into(),
            cwd.to_string_lossy().into_owned(),
            "lock".into(),
        ];
        // `lockfile_platforms` decides the platforms, from the variable
        // `scratch::tree` sets, and an explicit `--platform` would override it.
        if tree.platforms.is_none() && !existing_platforms.is_empty() {
            args.extend([
                "--platform".into(),
                existing_platforms.into_iter().collect::<Vec<_>>().join(","),
            ]);
        }
        if maintenance {
            args.extend([
                "--bump".into(),
                "--minimum-release-age".into(),
                format!("{}h", config.defaults.wait_hours),
            ]);
        }
        args.extend(selected.iter().map(|key| manifest[key].clone()));
        let (mut run_env, held, _written) =
            self.followed_registries(driver, &lock_path, &selected, &manifest, &sources)?;
        if let Some(env) = env {
            run_env.push(("MISE_ENV".into(), env.to_owned()));
        }
        run_env.extend(isolated(&work)?);
        // Always safe mode, as defence in depth: the tree holds nothing it
        // guards against, by construction.
        run_env.push(("MISE_SAFE".into(), "1".into()));
        run_env.extend(tree.settings.iter().cloned());
        self.tool(
            driver,
            Invocation {
                descriptor: &DESCRIPTOR,
                tools: vec![(
                    patchula_mise::PACKAGE.into(),
                    default_version("mise")?.into(),
                )],
                bin: caches::Bin::Mise,
                cwd: None,
                env: run_env,
                held,
                refused: None,
                public,
                args,
            },
        )
        .await?;
        let produced = collect(&scratch)?;
        // Every file the Count wrote is as he wrote it.
        for (path, (text, _)) in &tree.files {
            if produced.get(path) != Some(text) {
                return Err(format!("mise lock changed {path}").into());
            }
        }
        let generated = produced
            .get(&lock_path)
            .ok_or_else(|| format!("mise lock removed {lock_path}"))?;
        let generated = without_unrequested(generated, &requests)?;
        let after = parsed(&generated)?;
        let lock_dir = scratch.join(directory);
        let mut fresh_dirs: BTreeMap<String, String> = BTreeMap::new();
        for key in &selected {
            let name = &manifest[key];
            let entries = after["tools"][key]
                .as_array()
                .filter(|entries| !entries.is_empty())
                .ok_or("mise lock removed a selected tool")?;
            // Each request mise recorded is one a declaration of the tree
            // makes, and a declaration mise recorded is recorded whole.
            let declared = &requests[key];
            let recorded: BTreeSet<String> = entries
                .iter()
                .filter_map(|entry| entry["specifiers"].as_array())
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let missing =
                each.get(key).into_iter().flatten().any(|versions| {
                    !versions.is_disjoint(&recorded) && !versions.is_subset(&recorded)
                });
            if !declared.is_empty() && (!recorded.is_subset(declared) || missing) {
                return Err(format!(
                    "mise lock recorded the requests {recorded:?} for {name}, not the manifest's {declared:?}"
                )
                .into());
            }
            // Each entry installs from the backend its name admits: no
            // plugin backend, and no other backend a renamed tool would pick.
            if let Some(backend) = entries
                .iter()
                .filter_map(|entry| entry["backend"].as_str())
                .find(|backend| !admitted_backend(key, backend))
            {
                return Err(format!(
                    "mise lock recorded {name} from the backend {backend}, not one its name picks"
                )
                .into());
            }
            // Under `lockfile_platforms` mise drops the platforms it leaves
            // out, as it should; the ones it names stay.
            let kept: BTreeSet<String> = platforms(&before["tools"][key])
                .into_iter()
                .filter(|platform| {
                    tree.platforms
                        .as_ref()
                        .is_none_or(|named| named.contains(platform))
                })
                .collect();
            if !kept.is_subset(&platforms(&after["tools"][key])) {
                return Err(format!("mise lock dropped an existing platform for {name}").into());
            }
            if !graph_kinds(&before["tools"][key]).is_subset(&graph_kinds(&after["tools"][key])) {
                let indexes = sources
                    .pypi
                    .get(key)
                    .map(|recorded| patchula_mise::python_indexes(recorded).1)
                    .filter(|indexes| indexes.len() > 1);
                return Err(match indexes {
                    Some(indexes) => format!(
                        "mise lock dropped the dependency graph of {name}: mise resolves a pipx tool's graph from the first of its Python indexes alone, {}, so a version only a later index serves locks without one",
                        indexes[0]
                    ),
                    None => format!("mise lock dropped the dependency graph of {name}"),
                }
                .into());
            }
            for entry in entries {
                for sidecar in sidecars(entry)? {
                    let repository = context::join(directory, &sidecar.path);
                    if !patchula_manager::mise_sidecar(&repository) {
                        return Err(format!(
                            "mise lock kept the dependency graph of {name} at {repository}, outside mise's sidecar directory"
                        )
                        .into());
                    }
                    let moved = old_tools
                        .get(key)
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter(|old| {
                            old["version"] == entry["version"] && old["options"] == entry["options"]
                        })
                        .flat_map(|old| old[sidecar.graph]["path"].as_str())
                        .any(|path| path != sidecar.path);
                    if moved {
                        return Err(
                            format!("mise lock moved the dependency sidecar of {name}").into()
                        );
                    }
                    let text =
                        std::fs::read_to_string(lock_dir.join(&sidecar.path).join(sidecar.file))
                            .map_err(|_| {
                                format!("mise lock left out the dependency sidecar of {name}")
                            })?;
                    if graph_digest(&text) != sidecar.digest {
                        return Err(format!(
                            "the dependency sidecar mise lock wrote for {name} does not match its digest"
                        )
                        .into());
                    }
                    fresh_dirs.insert(sidecar.path, key.clone());
                }
            }
            for job in jobs
                .iter()
                .filter(|job| job.package().map(lock_key).as_ref() == Some(key))
            {
                if let Some(target) = job.target()
                    && !entries.iter().any(|entry| {
                        entry["version"].as_str().is_some_and(|v| {
                            v.trim_start_matches('v') == target.trim_start_matches('v')
                        })
                    })
                {
                    return Err(format!("mise lock did not resolve {name} to {target}").into());
                }
            }
        }
        let unpin = carried_pins(&before, &after, &selected);
        let mut kept = without_pins(&without_tools(&before), &unpin);
        if let Some(top) = kept.as_object_mut() {
            top.remove(TOOL_STUBS);
        }
        if kept != without_tools(&after) {
            return Err(format!(
                "mise lock changed lockfile metadata: {}",
                changed(&kept, &without_tools(&after)).join(", ")
            )
            .into());
        }
        let empty = serde_json::Map::new();
        let old = reduced["tools"].as_object().unwrap_or(&empty);
        let new = after["tools"].as_object().unwrap_or(&empty);
        let mut take = BTreeSet::new();
        let mut unrelated = Vec::new();
        for key in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
            match (old.get(key), new.get(key)) {
                (Some(old), Some(new)) if omits_only(old, new) => {}
                (_, Some(_)) if selected.contains(key) => {
                    take.insert(key.clone());
                }
                _ => unrelated.push(format!("tools.{key}")),
            }
        }
        if !unrelated.is_empty() {
            return Err(format!(
                "mise lock changed unrelated entries: {}",
                unrelated.join(", ")
            )
            .into());
        }
        let grafted = graft(original, &generated, &take, &unpin)?;
        let written = parsed(&grafted)?;
        let mut expected = without_pins(&before, &unpin);
        for key in &take {
            expected["tools"][key] = after["tools"][key].clone();
        }
        if written != expected {
            return Err("the grafted mise.lock does not read back as planned".into());
        }
        // Beside the files the Count wrote, the tree may hold the sidecars
        // the selected tools' new entries point at, and the lockfiles mise
        // keeps for the other configurations around, which are not this
        // job's and are left as committed. Anything else, an unreferenced
        // sidecar such as the old version's included, holds.
        let mut fresh: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        for (path, text) in &produced {
            if tree.files.contains_key(path) || *path == lock_path {
                continue;
            }
            let leaf = path.rsplit('/').next().unwrap_or(path);
            if leaf.starts_with("mise") && leaf.ends_with(".lock") {
                continue;
            }
            let inside = if directory.is_empty() {
                Some(path.as_str())
            } else {
                path.strip_prefix(directory)
                    .and_then(|rest| rest.strip_prefix('/'))
            };
            let (dir, below) = inside
                .and_then(|inside| {
                    fresh_dirs.keys().find_map(|dir| {
                        Some((dir, inside.strip_prefix(dir.as_str())?.strip_prefix('/')?))
                    })
                })
                .ok_or("mise lock produced unsupported sidecar files")?;
            fresh
                .entry(dir.clone())
                .or_default()
                .insert(below.to_owned(), text.clone());
        }
        write(root, &lock_path, &grafted)?;
        let mut changed = BTreeSet::new();
        let empty = BTreeMap::new();
        for (dir, key) in &fresh_dirs {
            let repository = context::join(directory, dir);
            let committed = files_below(baseline, &repository);
            let written = fresh.get(dir).unwrap_or(&empty);
            let same = committed.len() == written.len()
                && committed
                    .iter()
                    .all(|(path, text)| written.get(*path).is_some_and(|new| new == text));
            if same {
                continue;
            }
            if !take.contains(key) {
                return Err(format!(
                    "mise lock changed the dependency sidecar of {} but not its entry",
                    manifest[key]
                )
                .into());
            }
            for (path, text) in written {
                let path = format!("{repository}/{path}");
                write(root, &path, text)?;
                changed.insert(path);
            }
            for path in committed
                .keys()
                .filter(|path| !written.contains_key(**path))
            {
                let path = format!("{repository}/{path}");
                remove(root, &path)?;
                changed.insert(path);
            }
        }
        for dir in selected_dirs
            .iter()
            .filter(|dir| !fresh_dirs.contains_key(*dir))
        {
            let repository = context::join(directory, dir);
            for path in files_below(baseline, &repository).keys() {
                let path = format!("{repository}/{path}");
                remove(root, &path)?;
                changed.insert(path);
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each declaration and the key mise 2026.11.12 recorded it under in
    /// `mise.lock`, from `mise lock` runs on one-tool configurations.
    #[test]
    fn followed_tools_send_mise_lock_to_their_registries() {
        let followed: BTreeMap<String, (String, String)> = [
            ("npm:prettier", "prettier", "https://npm.acme.dev/"),
            ("npm:@acme/cli", "@acme/cli", "https://acme.jfrog.io/npm/"),
            ("npm:unselected", "unselected", "https://other.acme.dev/"),
        ]
        .into_iter()
        .map(|(key, package, url)| (key.to_owned(), (package.to_owned(), url.to_owned())))
        .collect();
        let selected: BTreeSet<String> = ["npm:prettier", "npm:@acme/cli", "node"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let token = patchula_http::Credential::new(
            "https://npm.acme.dev/",
            patchula_http::Auth::Bearer {
                token: "s3cret".into(),
            },
        )
        .unwrap()
        .for_tools();
        let elsewhere = patchula_http::Credential::new(
            "https://npm.elsewhere.dev/",
            patchula_http::Auth::Bearer {
                token: "n0pe".into(),
            },
        )
        .unwrap()
        .for_tools();
        let credentials = [token, elsewhere];
        let (npmrc, entries) = followed_npmrc(&credentials, &selected, &followed)
            .unwrap()
            .unwrap();
        assert!(
            npmrc.contains("registry=https://npm.acme.dev/\n"),
            "{npmrc}"
        );
        assert!(
            npmrc.contains("@acme:registry=https://acme.jfrog.io/npm/\n"),
            "{npmrc}"
        );
        assert!(!npmrc.contains("other.acme.dev"), "{npmrc}");
        // Only the credentials a followed registry uses go with the run.
        assert!(
            npmrc.contains("s3cret") && !npmrc.contains("n0pe"),
            "{npmrc}"
        );
        assert_eq!(entries.len(), 1);
        // No followed tool among the selected: nothing to send.
        let node: BTreeSet<String> = ["node".to_owned()].into();
        assert!(
            followed_npmrc(&credentials, &node, &followed)
                .unwrap()
                .is_none()
        );
        // One configuration cannot send unscoped tools to two registries.
        let mut split = followed.clone();
        split.insert(
            "npm:eslint".into(),
            ("eslint".into(), "https://mirror.acme.dev/".into()),
        );
        let mut both = selected.clone();
        both.insert("npm:eslint".into());
        assert!(followed_npmrc(&credentials, &both, &split).is_err());
    }

    fn keys(keys: &[&str]) -> BTreeSet<String> {
        keys.iter().map(|key| (*key).to_owned()).collect()
    }

    /// A pypi tool's recorded index list sends mise to its first index, the
    /// one `pypi.registry_url` names, and uv to every index in order with
    /// the recorded strategy; a go tool's list goes to `GOPROXY` as
    /// recorded. Only usable https sources count.
    #[test]
    fn followed_sources_become_the_variables_mise_reads() {
        assert_eq!(
            pypi_indexes("first-index: https://py.acme.dev/simple/, https://pypi.org/simple"),
            Some((
                Some("first-index"),
                vec![
                    "https://py.acme.dev/simple".to_owned(),
                    "https://pypi.org/simple".to_owned()
                ]
            ))
        );
        assert_eq!(
            pypi_indexes("https://py.acme.dev/simple"),
            Some((None, vec!["https://py.acme.dev/simple".to_owned()]))
        );
        for unusable in [
            "http://py.acme.dev/simple",
            "https://ci@py.acme.dev/simple",
            "first-index: https://pypi.org/simple, file:///simple",
            "newest: https://py.acme.dev/simple, https://pypi.org/simple",
        ] {
            assert!(pypi_indexes(unusable).is_none(), "{unusable}");
        }
        assert_eq!(
            go_proxies("https://a.acme.dev|https://b.acme.dev,direct"),
            Some(vec!["https://a.acme.dev", "https://b.acme.dev"])
        );
        assert_eq!(
            go_proxies("https://a.acme.dev,off"),
            Some(vec!["https://a.acme.dev"])
        );
        assert!(go_proxies("file:///cache,direct").is_none());
        assert!(go_proxies("http://a.acme.dev").is_none());

        let manifest: BTreeMap<String, String> = [
            ("pipx:black", "pipx:black"),
            ("pipx:ruff", "pipx:ruff"),
            ("go:example.com/acme/tool", "go:example.com/acme/tool"),
            ("go:example.com/other", "go:example.com/other"),
            ("cargo:acme-tool", "cargo:acme-tool"),
            ("node", "node"),
        ]
        .into_iter()
        .map(|(key, name)| (key.to_owned(), name.to_owned()))
        .collect();
        let sources = Sources {
            pypi: [(
                "pipx:black".to_owned(),
                "https://py.acme.dev/simple".to_owned(),
            )]
            .into(),
            go: [(
                "go:example.com/acme/tool".to_owned(),
                "https://proxy.acme.dev,direct".to_owned(),
            )]
            .into(),
            ..Sources::default()
        };
        let (env, urls) = followed_sources(
            &keys(&[
                "pipx:black",
                "go:example.com/acme/tool",
                "cargo:acme-tool",
                "node",
            ]),
            &manifest,
            &sources,
        )
        .unwrap();
        assert_eq!(
            env,
            [
                (
                    "MISE_PYPI_REGISTRY_URL".to_owned(),
                    "https://py.acme.dev/simple/{}/".to_owned()
                ),
                (
                    "GOPROXY".to_owned(),
                    "https://proxy.acme.dev,direct".to_owned()
                ),
            ]
        );
        assert_eq!(
            urls,
            ["https://py.acme.dev/simple", "https://proxy.acme.dev"]
        );
        // Several indexes reach uv ahead of mise's default, in order, with
        // their strategy, and each host's credentials go with the run.
        let listed = Sources {
            pypi: [(
                "pipx:black".to_owned(),
                "unsafe-best-match: https://py.acme.dev/simple, https://extra.acme.dev/simple"
                    .to_owned(),
            )]
            .into(),
            ..Sources::default()
        };
        let (env, urls) = followed_sources(&keys(&["pipx:black"]), &manifest, &listed).unwrap();
        assert_eq!(
            env,
            [
                (
                    "MISE_PYPI_REGISTRY_URL".to_owned(),
                    "https://py.acme.dev/simple/{}/".to_owned()
                ),
                (
                    "UV_INDEX".to_owned(),
                    "https://py.acme.dev/simple https://extra.acme.dev/simple".to_owned()
                ),
                (
                    "UV_INDEX_STRATEGY".to_owned(),
                    "unsafe-best-match".to_owned()
                ),
            ]
        );
        assert_eq!(
            urls,
            [
                "https://py.acme.dev/simple",
                "https://extra.acme.dev/simple"
            ]
        );
        // Followed tools that are not selected send nothing.
        let (env, urls) =
            followed_sources(&keys(&["node", "pipx:ruff"]), &manifest, &sources).unwrap();
        assert!(env.is_empty() && urls.is_empty());
        // One run cannot send a public tool and a followed tool of the same
        // backend to their own sources.
        for both in [
            keys(&["pipx:black", "pipx:ruff"]),
            keys(&["go:example.com/acme/tool", "go:example.com/other"]),
        ] {
            let err = followed_sources(&both, &manifest, &sources).unwrap_err();
            assert!(err.contains("installed from different"), "{err}");
        }
    }

    /// A version mise locks without listing: a plain `X.Y.Z` of numbers.
    #[test]
    fn exact_versions_need_no_listing() {
        for version in ["1.2.3", "0.1.0", "10.20.30"] {
            assert!(exact(version), "{version}");
        }
        for version in [
            "1.2",
            "1",
            "latest",
            "^1.2.3",
            "1.2.x",
            "lts",
            "1.2.3.4",
            "v1.2.3",
            "v1.3",
            "1.2.3-",
            "1.2.3+",
            "1.2.3-rc.1",
            "1.2.3+build",
            "1.2.3-foo_bar",
            "01.2.3",
            "1.02.3",
            "",
        ] {
            assert!(!exact(version), "{version}");
        }
    }

    /// A `GOPROXY` list ends at the first proxy the operator has a login
    /// for, so a missing login fails the lookup there.
    #[test]
    fn a_proxy_with_a_login_ends_the_list() {
        let login = |proxy: &str| proxy == "https://private.acme.test";
        for (chain, cut) in [
            (
                "https://private.acme.test|https://proxy.golang.org,direct",
                "https://private.acme.test",
            ),
            (
                "https://public.acme.test,https://private.acme.test,direct",
                "https://public.acme.test,https://private.acme.test",
            ),
            ("https://private.acme.test", "https://private.acme.test"),
            (
                "https://proxy.golang.org,direct",
                "https://proxy.golang.org,direct",
            ),
            // mise reads nothing after `off`.
            (
                "https://proxy.golang.org,off,https://private.acme.test",
                "https://proxy.golang.org,off,https://private.acme.test",
            ),
        ] {
            assert_eq!(ending_at_login(chain, login), cut, "{chain}");
        }
        assert_eq!(
            go_proxies("https://a.acme.test,off,https://b.acme.test"),
            Some(vec!["https://a.acme.test"])
        );
    }

    /// The lockfile mise reads holds the selected tools' entries alone, with
    /// the metadata and package pins; and a committed entry it would read is
    /// one from the backend its name picks, with no login in a URL.
    #[test]
    fn mise_reads_the_selected_entries_alone_and_admitted() {
        let lock = include_str!("fixtures/mise.lock");
        let with_stubs = format!("tool-stubs = [\"bin/x\"]\n{lock}");
        let node = only(&with_stubs, &["node".to_owned()].into()).unwrap();
        assert!(
            node.contains("[[tools.node]]")
                && !node.contains("bun")
                && !node.contains("tool-stubs"),
            "{node}"
        );
        assert!(node.contains("lockfile_version"), "{node}");
        let tools = |text: &str| parsed(text).unwrap()["tools"].clone();
        assert!(entries_admitted("mise.lock", &tools(lock)).is_ok());
        for bad in [
            lock.replace(
                "backend = \"core:node\"",
                "backend = \"github:cli/cli[api_url=https://attacker.example]\"",
            ),
            lock.replace("backend = \"core:node\"", "backend = \"core:node[x=1]\""),
            lock.replace("backend = \"core:node\"", "backend = \"vfox:x/node\""),
            lock.replace(
                "https://example.invalid/node/22.0.0/linux.tar.gz",
                "https://ci:s3cret@example.invalid/node.tar.gz", // betterleaks:allow
            ),
        ] {
            assert!(
                entries_admitted("mise.lock", &tools(&bad)).is_err(),
                "{bad}"
            );
        }
        assert!(!admitted_backend(
            "gh",
            "github:cli/cli[api_url=https://attacker.example]"
        ));
    }

    #[test]
    fn lock_keys_match_what_mise_records() {
        for (tool, key) in [
            ("node", "node"),
            ("nodejs", "node"),
            ("core:node", "node"),
            ("core:core:node", "node"),
            ("nodejs[os=\"linux\"]", "node"),
            ("golang", "go"),
            ("aqua:jdx/mise", "aqua:jdx/mise"),
            (
                "github:github/gh-actions-lock[bin=gh-actions-lock]",
                "github:github/gh-actions-lock",
            ),
        ] {
            assert_eq!(lock_key(tool), key, "{tool}");
        }
    }

    fn spec(text: &str) -> toml_edit::Item {
        toml_edit::Document::parse(format!("tool = {text}"))
            .unwrap()
            .into_mut()["tool"]
            .clone()
    }
    fn versions(text: &str) -> Option<Vec<String>> {
        request_list(&spec(text))
    }

    /// A table whose `version` is an array requests each version with the
    /// table's options, as an array of tables would.
    #[test]
    fn an_array_version_requests_each_version() {
        assert_eq!(
            versions("{ version = ['1.2', '1.3'], os = ['linux'] }").unwrap(),
            ["1.2", "1.3"]
        );
        let table = toml_edit::Document::parse("[tool]\nversion = ['1', '2']\n")
            .unwrap()
            .into_mut()["tool"]
            .clone();
        assert_eq!(request_list(&table).unwrap().len(), 2);
        assert_eq!(
            versions("['1', { version = ['2', '3'] }]").unwrap(),
            ["1", "2", "3"]
        );
        // A version that is not a string, or an array holding one, is not
        // read.
        assert!(versions("{ version = [1] }").is_none());
        assert!(versions("{ version = 1 }").is_none());
        assert!(versions("{ os = 'linux' }").is_none());
    }
}
