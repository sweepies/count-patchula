//! Targeted mise.lock updates: mise places and layers the selected tools'
//! declarations in an allowlisted copy of the repository's layout
//! (`scratch`), and the Count checks what it wrote.
use super::*;
use patchula_lockfiles::Request;
use serde_json::{Value, json};

pub(super) mod scratch;
pub(super) use scratch::idiomatic_file;

pub(super) static DESCRIPTOR: Tool = Tool {
    steers: &[],
    tools: &[],
    install: Install::None,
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

/// Environment variables for a run, by name.
type Variables = Vec<(String, String)>;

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

/// `text`, the committed entries mise relocks, with `key`'s entry for
/// `request` moved from `current` to `target`, for a job whose declaration
/// leaves the release to mise (`3.0`, `latest`). mise keeps a release its
/// lockfile records for a request, and fills in the rest of an entry that
/// names only that. `mise lock tool@version` would instead record the version
/// as the request, which the declaration then no longer finds. No other
/// request's release changes: an entry others still need stays for them
/// (`requests` are all the tool's declarations make now), and the moved
/// request gets one of its own.
fn retarget(
    text: &str,
    key: &str,
    request: &Request,
    current: &str,
    target: &str,
    requests: &BTreeSet<String>,
) -> Result<String, String> {
    use patchula_mise::request::allows;
    let lock = parsed(text)?;
    let entries = lock["tools"][key]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    // `None` for a lockfile format that records no requests.
    let answered = |entry: &Value| -> Option<BTreeSet<String>> {
        Some(
            entry["specifiers"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        )
    };
    let version = |entry: &Value| entry["version"].as_str().unwrap_or_default().to_owned();
    let unnamed = |test: &dyn Fn(&str) -> bool| {
        entries
            .iter()
            .position(|entry| answered(entry).is_none() && test(&version(entry)))
    };
    let old = entries
        .iter()
        .position(|entry| answered(entry).is_some_and(|all| all.contains(&request.from)))
        .or_else(|| unnamed(&|version| version == current))
        .or_else(|| unnamed(&|version| allows(&request.from, version)));
    let at_target = entries.iter().position(|entry| version(entry) == target);
    if old.is_some() && old == at_target {
        return Ok(text.to_owned());
    }
    // The requests the old entry still answers, which keep it.
    let staying = old.map_or_else(BTreeSet::new, |old| {
        let recorded = version(&entries[old]);
        let answers = answered(&entries[old]);
        requests
            .iter()
            .filter(|other| **other != request.to)
            .filter(|other| match &answers {
                Some(answers) => answers.contains(*other),
                None => **other == recorded || allows(other, &recorded),
            })
            .cloned()
            .collect()
    });

    let (preamble, sections) = sections(text)?;
    // The text in order, each of the tool's entries with its tables as one
    // block.
    let mut blocks: Vec<(Option<usize>, String)> = vec![(None, preamble.to_owned())];
    let mut seen = 0;
    for section in &sections {
        let ours = section.tool.as_deref() == Some(key);
        if ours && section.text.starts_with("[[") {
            blocks.push((Some(seen), section.text.to_owned()));
            seen += 1;
        } else if ours && let Some((Some(_), block)) = blocks.last_mut() {
            block.push_str(section.text);
        } else {
            blocks.push((None, section.text.to_owned()));
        }
    }
    let edited = |text: &str, edit: &dyn Fn(&mut toml_edit::Table)| -> Result<String, String> {
        let mut doc = text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|e| format!("invalid mise.lock: {e}"))?;
        let table = doc["tools"][key]
            .as_array_of_tables_mut()
            .and_then(|entries| entries.get_mut(0))
            .ok_or("mise.lock: an entry is not a table")?;
        edit(table);
        Ok(format!("{}\n\n", doc.to_string().trim_end()))
    };
    let answering = |table: &mut toml_edit::Table, requests: &BTreeSet<String>| {
        if table.contains_key("specifiers") {
            table["specifiers"] = toml_edit::value(requests.iter().collect::<toml_edit::Array>());
        }
    };
    let to = BTreeSet::from([request.to.clone()]);
    let moved = |text: &str| {
        edited(text, &|table| {
            // What is left describes the old release.
            table.retain(|field, _| {
                matches!(field, "version" | "backend" | "options" | "specifiers")
            });
            table["version"] = toml_edit::value(target);
            answering(table, &to);
        })
    };
    let mut out = String::new();
    for (index, block) in &blocks {
        if index.is_some() && *index == at_target {
            let mut all = answered(&entries[at_target.unwrap_or_default()]).unwrap_or_default();
            all.insert(request.to.clone());
            out.push_str(&edited(block, &|table| answering(table, &all))?);
        } else if index.is_some() && *index == old {
            if !staying.is_empty() {
                out.push_str(&edited(block, &|table| answering(table, &staying))?);
            }
            if at_target.is_none() {
                out.push_str(&moved(block)?);
            }
        } else if let Some(mut others) = index
            .and_then(|index| answered(&entries[index]))
            .filter(|all| all.contains(&request.to))
        {
            // One entry answers a request: the one at the target.
            others.remove(&request.to);
            if !others.is_empty() {
                out.push_str(&edited(block, &|table| answering(table, &others))?);
            }
        } else {
            out.push_str(block);
        }
    }
    if old.is_none() && at_target.is_none() {
        let mut entry = toml_edit::Table::new();
        entry["version"] = toml_edit::value(target);
        entry["specifiers"] = toml_edit::value(to.iter().collect::<toml_edit::Array>());
        let mut entries = toml_edit::ArrayOfTables::new();
        entries.push(entry);
        let mut tools = toml_edit::Table::new();
        tools.set_implicit(true);
        tools.insert(key, toml_edit::Item::ArrayOfTables(entries));
        let mut added = toml_edit::DocumentMut::new();
        added.insert("tools", toml_edit::Item::Table(tools));
        out = format!("{}\n\n{added}", out.trim_end());
    }
    Ok(format!("{}\n", out.trim_end()))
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
        .map(|(path, file)| (&path[prefix.len()..], file.content.as_ref()))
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

/// The index of `baseline`'s paths, its symlinks marked, as the mise
/// layout resolver reads it.
pub(super) fn layout_paths(baseline: &BTreeMap<String, BaseFile>) -> patchula_mise::resolve::Paths {
    patchula_mise::resolve::Paths::new(
        baseline
            .iter()
            .map(|(path, file)| (path.as_str(), file.mode == "120000")),
    )
}

/// The baseline tree the mise layout resolver reads.
struct BaselineTree<'a> {
    baseline: &'a BTreeMap<String, BaseFile>,
    paths: patchula_mise::resolve::Paths,
}

impl<'a> BaselineTree<'a> {
    fn new(baseline: &'a BTreeMap<String, BaseFile>) -> Self {
        Self {
            baseline,
            paths: layout_paths(baseline),
        }
    }
}

impl patchula_mise::resolve::Tree for BaselineTree<'_> {
    fn paths(&self) -> &patchula_mise::resolve::Paths {
        &self.paths
    }
    fn text(&self, path: &str) -> Option<&str> {
        self.baseline.get(path).map(|file| file.content.as_ref())
    }
}

/// mise's lockfile name for a directory's base configurations.
const MISE_LOCK: &str = patchula_mise::paths::LockName::BASE;

/// Whether a mise run may read `path` though no file role names it: a file
/// the repository's mise file selection takes that mise does not load by its
/// name, so a tool list, a TOML task file or a file task.
pub(super) fn listed(scanner: &patchula_manager::Scanner, path: &str) -> bool {
    !patchula_mise::paths::loaded_by_name(path) && scanner.selected(Manager::Mise, path)
}

/// The files in `directory` itself that the repository's mise file
/// selection takes and that mise reads neither by name, nor as a task file
/// any configuration includes, nor as part of a configuration that names
/// them in `include`: tool lists only a mise.lock beside them records.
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
    let tree = BaselineTree::new(baseline);
    let layout = patchula_mise::resolve::resolve(&tree);
    let mut included: BTreeSet<String> = BTreeSet::new();
    let loaded = baseline
        .keys()
        .filter(|path| path.ends_with(".toml") && patchula_mise::paths::loaded_by_name(path));
    for path in loaded {
        if let Some(error) = layout.parse_error(path) {
            return Err(error.to_owned().into());
        }
        let Some(config) = layout.config(path) else {
            continue;
        };
        // A file a configuration names in `include` is part of it.
        included.extend(
            config
                .includes
                .iter()
                .flatten()
                .filter(|fragment| baseline.contains_key(*fragment))
                .cloned(),
        );
        if let Some(named) = &config.task_includes {
            included
                .extend(patchula_mise::resolve::task_files_of(&tree, &config.root, Some(named)).0);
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
        let env = patchula_mise::paths::LockName::parse(lockfile).and_then(|name| name.env());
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
                .filter_map(|job| job.package().map(patchula_mise::lock_key))
                .collect()
        };
        // A tool whose lookup failed closed may install from a source the
        // project's configuration sets, which the scratch tree leaves out:
        // `mise lock` would resolve it elsewhere. Maintenance leaves it as
        // locked; a job that names it fails.
        for name in jobs.iter().flat_map(|job| &job.redirected) {
            let key = patchula_mise::lock_key(name);
            if maintenance {
                selected.remove(&key);
            } else if selected.contains(&key) {
                return Err(format!(
                    "mise.lock is not regenerated: the project's configuration may move where mise installs {name} from, and `mise lock` runs without it"
                )
                .into());
            }
        }
        // The configurations mise writes to this lockfile, by their names.
        let layout = patchula_mise::resolve::resolve(&BaselineTree::new(baseline));
        let writes_here: Vec<&str> = layout
            .writers(&lock_path)
            .into_iter()
            .filter(|path| {
                let leaf = path.rsplit('/').next().unwrap_or(path);
                !patchula_mise::paths::local_config(leaf)
            })
            .collect();
        if let Some(why) = writes_here
            .iter()
            .find_map(|path| layout.monorepo_lock_refusal(path))
        {
            return Err(format!("{lock_path} is not regenerated: {why}").into());
        }
        if let Some(why) = writes_here.iter().find_map(|path| {
            layout
                .task_includer(path)
                .and_then(|includer| includer.include_refusals.first())
        }) {
            return Err(format!("{lock_path} is not regenerated: {why}").into());
        }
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
            layout
                .lockfile_run_directory(&lock_path)
                .unwrap_or_else(|| directory.to_owned())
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
            if !patchula_mise::paths::sidecar(&repository) {
                return Err(format!(
                    "mise.lock keeps a dependency graph at {repository}, outside mise's sidecar directory"
                )
                .into());
            }
            for (path, text) in files_below(baseline, &repository) {
                if !patchula_mise::paths::SIDECAR_FILES.contains(&path) {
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
                .find(|path| super::directory(path) == directory)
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
            let key = patchula_mise::lock_key(&declaration.name);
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
        // A declaration that names no exact version leaves the release to
        // mise, so the lockfile it reads names the one the job moves to.
        let mut asked = committed;
        for job in jobs.iter().filter(|_| !maintenance) {
            let (Some(package), Some(current), Some(target), Some(request)) = (
                job.package(),
                job.current(),
                job.target(),
                job.request.as_ref(),
            ) else {
                continue;
            };
            let key = patchula_mise::lock_key(package);
            if let Some(requests) = requests.get(&key).filter(|all| all.contains(&request.to)) {
                asked = retarget(&asked, &key, request, current, target, requests)?;
            }
        }
        write(&scratch, &lock_path, &asked)?;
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
                format!("{}h", context.refresh(jobs).map_or(0, |wait| wait.0)),
            ]);
        }
        args.extend(selected.iter().map(|key| manifest[key].clone()));
        let mut run_env: Variables = Vec::new();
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
                tools: Vec::new(),
                bin: caches::Bin::Mise,
                cwd: None,
                env: run_env,
                held: credentials::Held::default(),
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
                return Err(format!("mise lock dropped the dependency graph of {name}").into());
            }
            for entry in entries {
                for sidecar in sidecars(entry)? {
                    let repository = context::join(directory, &sidecar.path);
                    if !patchula_mise::paths::sidecar(&repository) {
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
                .filter(|job| job.package().map(patchula_mise::lock_key).as_ref() == Some(key))
            {
                if let Some(target) = job.target()
                    && !entries.iter().any(|entry| {
                        entry["version"].as_str().is_some_and(|v| {
                            v.trim_start_matches('v') == target.trim_start_matches('v')
                        }) && job.request.as_ref().is_none_or(|request| {
                            entry["specifiers"]
                                .as_array()
                                .is_none_or(|all| all.iter().any(|one| *one == *request.to))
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
            if patchula_mise::paths::LockName::family(leaf) {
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

    /// Each declaration and the key mise 2026.11.12 recorded it under in
    /// `mise.lock`, from `mise lock` runs on one-tool configurations.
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
            assert_eq!(patchula_mise::lock_key(tool), key, "{tool}");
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

    const NODE_LOCK: &str = r#"lockfile_version = 5

[[tools.bun]]
version = "1.4.3"
backend = "core:bun"
specifiers = ["1.4.3"]

[[tools.node]]
version = "20.10.0"
backend = "core:node"
specifiers = ["20"]

[tools.node."platforms.linux-x64"]
checksum = "sha256:20"

[[tools.node]]
version = "22.1.0"
backend = "core:node"
specifiers = ["22"]

[tools.node."platforms.linux-x64"]
checksum = "sha256:22"
"#;

    fn requests(requests: &[&str]) -> BTreeSet<String> {
        requests.iter().map(|r| (*r).to_owned()).collect()
    }

    fn request(from: &str, to: &str) -> Request {
        Request {
            from: from.into(),
            to: to.into(),
        }
    }

    /// The versions a lockfile records for a tool, with their requests.
    fn recorded(text: &str, key: &str) -> Vec<(String, Value)> {
        parsed(text).unwrap()["tools"][key]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["version"].as_str().unwrap().to_owned(),
                    entry["specifiers"].clone(),
                )
            })
            .collect()
    }

    fn row(version: &str, requests: &[&str]) -> (String, Value) {
        (version.to_owned(), json!(requests))
    }

    /// The moved entry keeps its request and nothing of the old release;
    /// every other entry stays as committed.
    #[test]
    fn a_loose_requests_entry_moves_to_the_release_chosen() {
        let node = requests(&["20", "22"]);
        let moved = retarget(
            NODE_LOCK,
            "node",
            &request("22", "22"),
            "22.1.0",
            "22.5.0",
            &node,
        )
        .unwrap();
        let before = parsed(NODE_LOCK).unwrap();
        let after = parsed(&moved).unwrap();
        assert_eq!(after["tools"]["bun"], before["tools"]["bun"]);
        assert_eq!(after["tools"]["node"][0], before["tools"]["node"][0]);
        assert_eq!(
            after["tools"]["node"][1],
            json!({"version": "22.5.0", "backend": "core:node", "specifiers": ["22"]})
        );
        assert_eq!(after["tools"]["node"].as_array().unwrap().len(), 2);
        // Another lockfile can record another release for the request.
        let moved = retarget(
            NODE_LOCK,
            "node",
            &request("22", "22"),
            "22.0.0",
            "22.5.0",
            &node,
        )
        .unwrap();
        assert_eq!(recorded(&moved, "node")[1], row("22.5.0", &["22"]));
        // A release outside the old request is recorded for the new one.
        let moved = retarget(
            NODE_LOCK,
            "node",
            &request("22", "24"),
            "22.1.0",
            "24.2.0",
            &requests(&["20", "24"]),
        )
        .unwrap();
        assert_eq!(
            recorded(&moved, "node"),
            [row("20.10.0", &["20"]), row("24.2.0", &["24"])]
        );
    }

    /// Only the update's own request moves: one that shares its entry keeps
    /// the release, and an entry already at the target takes the request.
    #[test]
    fn other_requests_of_the_tool_keep_their_releases() {
        let shared = NODE_LOCK.replace("[\"22\"]", "[\"22\", \"22.1.0\"]");
        let moved = retarget(
            &shared,
            "node",
            &request("22", "22"),
            "22.1.0",
            "22.5.0",
            &requests(&["20", "22", "22.1.0"]),
        )
        .unwrap();
        assert_eq!(
            recorded(&moved, "node"),
            [
                row("20.10.0", &["20"]),
                row("22.1.0", &["22.1.0"]),
                row("22.5.0", &["22"]),
            ]
        );
        assert!(moved.contains("sha256:22"), "{moved}");

        let pinned = NODE_LOCK.replace("[\"22\"]", "[\"22.1.0\"]");
        let moved = retarget(
            &pinned,
            "node",
            &request("20", "latest"),
            "20.10.0",
            "22.1.0",
            &requests(&["latest", "22.1.0"]),
        )
        .unwrap();
        assert_eq!(
            recorded(&moved, "node"),
            [row("22.1.0", &["22.1.0", "latest"])]
        );
    }

    /// A rewritten request another declaration already makes has one entry.
    #[test]
    fn a_request_is_answered_once() {
        let moved = retarget(
            NODE_LOCK,
            "node",
            &request("20", "22"),
            "20.10.0",
            "22.5.0",
            &requests(&["22"]),
        )
        .unwrap();
        assert_eq!(recorded(&moved, "node"), [row("22.5.0", &["22"])]);
    }

    /// A request no entry answers gets one of its own, and takes none from
    /// `latest` or a broader line.
    #[test]
    fn an_unlocked_request_gains_an_entry() {
        for broader in ["22", "latest"] {
            let lock = NODE_LOCK.replace("[\"22\"]", &format!("[\"{broader}\"]"));
            let moved = retarget(
                &lock,
                "node",
                &request("22.0", "22.5"),
                "22.0",
                "22.5.0",
                &requests(&["20", broader, "22.5"]),
            )
            .unwrap();
            assert_eq!(
                recorded(&moved, "node"),
                [
                    row("20.10.0", &["20"]),
                    row("22.1.0", &[broader]),
                    row("22.5.0", &["22.5"]),
                ]
            );
        }
        let empty = retarget(
            "",
            "jq",
            &request("1.7", "1.8"),
            "1.7",
            "1.8.2",
            &requests(&["1.8"]),
        )
        .unwrap();
        assert_eq!(recorded(&empty, "jq"), [row("1.8.2", &["1.8"])]);
    }

    /// A format that records no requests is matched by version.
    #[test]
    fn a_lock_without_requests_moves_by_version() {
        let lock: String = NODE_LOCK
            .lines()
            .filter(|line| !line.starts_with("specifiers"))
            .map(|line| format!("{line}\n"))
            .collect();
        let moved = retarget(
            &lock,
            "node",
            &request("22", "22"),
            "22.1.0",
            "22.5.0",
            &requests(&["20", "22"]),
        )
        .unwrap();
        assert_eq!(
            recorded(&moved, "node"),
            [
                ("20.10.0".to_owned(), Value::Null),
                ("22.5.0".to_owned(), Value::Null),
            ]
        );
    }
}
