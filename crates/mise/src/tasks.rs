//! mise task headers and task tool tables, parsed without touching the
//! filesystem.

/// The `#MISE` header lines of a file task, each as its line number, the
/// byte offset of its text in `text` and that text: a comment marker (`#`, `//`, `--` or
/// `::`), optional whitespace, then `MISE` or `[MISE]` and a space, as
/// mise's `src/task/task_script_parser.rs` reads a header. A byte order
/// mark before the first line is skipped, as mise skips it.
fn header_lines(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut offset = if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    for (number, line) in text[offset..].split_inclusive('\n').enumerate() {
        let body = line.trim_end_matches(['\n', '\r']);
        let rest = ["#", "//", "--", "::"]
            .iter()
            .find_map(|marker| body.strip_prefix(marker))
            .map(|rest| rest.trim_start_matches([' ', '\t']))
            .and_then(|rest| {
                rest.strip_prefix("[MISE]")
                    .or_else(|| rest.strip_prefix("MISE"))
            })
            .and_then(|rest| rest.strip_prefix(' '));
        if let Some(rest) = rest {
            let toml = rest.trim_start_matches(' ');
            out.push((number, offset + (body.len() - toml.len()), toml));
        }
        offset += line.len();
    }
    out
}

/// One entry of a file task's `#MISE` header: its TOML text, which may span
/// several header lines, and where each line's text starts in it and in
/// the file.
#[derive(Clone)]
pub struct HeaderEntry {
    pub toml: String,
    lines: Vec<(usize, usize)>,
}

impl HeaderEntry {
    /// Where byte `at` of `toml` lies in the file.
    pub fn offset(&self, at: usize) -> usize {
        let (start, file) = self
            .lines
            .iter()
            .rev()
            .find(|(start, _)| *start <= at)
            .copied()
            .unwrap_or_default();
        file + (at - start)
    }
}

/// The entries of a file task's `#MISE` header, as mise's
/// `scan_mise_header_entries` reads them: a line that starts `key =` starts
/// an entry, and the lines after it join it while it leaves a bracket open
/// (`#MISE depends=[` .. `#MISE ]`). An entry is kept whether or not it
/// parses, and one a line that is no header line cuts short is kept as it
/// stands, for the parse to refuse, as mise keeps it. A header line that
/// starts no entry names nothing.
pub fn task_header_entries(text: &str) -> Vec<HeaderEntry> {
    // A line starts an entry when the text before its first `=` outside a
    // string is a TOML key path, quoted segments included
    // (`tools."github:org/tool".version = ...`).
    let starts_entry = |line: &str| {
        let mut quote = None;
        let at = line.char_indices().find_map(|(at, c)| {
            match (quote, c) {
                (Some(q), c) if c == q => quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => quote = Some(c),
                (None, '=') => return Some(at),
                _ => {}
            }
            None
        });
        at.is_some_and(|at| toml_edit::Key::parse(line[..at].trim()).is_ok())
    };
    // Whether `toml` leaves a bracket or a multi-line string open, as
    // mise's `TomlOpenState` tracks it: strings and comments aside.
    let open = |toml: &str| {
        let (mut depth, mut multiline): (i32, Option<&str>) = (0, None);
        for line in toml.lines() {
            let mut rest = line;
            let mut quote = None;
            while !rest.is_empty() {
                if let Some(delimiter) = multiline {
                    match rest.find(delimiter) {
                        Some(end) => {
                            rest = &rest[end + 3..];
                            multiline = None;
                        }
                        None => rest = "",
                    }
                    continue;
                }
                if quote.is_none()
                    && let Some(delimiter) = ["\"\"\"", "\'\'\'"]
                        .into_iter()
                        .find(|d| rest.starts_with(d))
                {
                    multiline = Some(delimiter);
                    rest = &rest[3..];
                    continue;
                }
                let c = rest.chars().next().unwrap_or_default();
                match (quote, c) {
                    (Some(q), c) if c == q => quote = None,
                    (Some(_), _) => {}
                    (None, '#') => break,
                    (None, '"' | '\'') => quote = Some(c),
                    (None, '[' | '{') => depth += 1,
                    (None, ']' | '}') => depth -= 1,
                    _ => {}
                }
                rest = &rest[c.len_utf8()..];
            }
        }
        depth > 0 || multiline.is_some()
    };
    let mut out = Vec::new();
    // The entry being folded, and the line it reached.
    let mut pending: Option<(HeaderEntry, usize)> = None;
    for (number, offset, line) in header_lines(text) {
        if let Some((mut entry, last)) = pending.take() {
            if number == last + 1 {
                entry.toml.push('\n');
                entry.lines.push((entry.toml.len(), offset));
                entry.toml.push_str(line);
                if open(&entry.toml) {
                    pending = Some((entry, number));
                } else {
                    out.push(entry);
                }
                continue;
            }
            // Any other line between header lines ends an open entry.
            out.push(entry);
        }
        if !starts_entry(line) {
            continue;
        }
        let entry = HeaderEntry {
            toml: line.to_owned(),
            lines: vec![(0, offset)],
        };
        if open(&entry.toml) {
            pending = Some((entry, number));
        } else {
            out.push(entry);
        }
    }
    out.extend(pending.map(|(entry, _)| entry));
    out
}

/// Why mise refuses `tools`, a task's tool table, or `None` when it takes
/// it. mise 2026.12.0 reads each task tool as a version string, or a table
/// with exactly one of `version`, `path`, `prefix` and `ref`, as a string
/// (`TaskToolValue` and `ParsedToolMap` in
/// `crates/mise-config/src/task.rs`); a list of versions, which `[tools]`
/// takes, is neither. Where the refusal lands depends on the file: a file
/// task's header loses its whole `tools` (`header_decl` in
/// `src/task/mod.rs`), and a TOML task file or a configuration is refused
/// whole.
pub fn task_tools_refusal(tools: &toml_edit::Item) -> Option<String> {
    let Some(tools) = tools.as_table_like() else {
        return Some("its `tools` is not a table".into());
    };
    tools.iter().find_map(|(name, item)| {
        let refuse = |why: &str| Some(format!("its tool `{name}` {why}"));
        if item.as_str().is_some() {
            return None;
        }
        let Some(table) = item.as_table_like() else {
            return refuse("is neither a version nor a table");
        };
        let selectors: Vec<_> = ["version", "path", "prefix", "ref"]
            .into_iter()
            .filter_map(|key| table.get(key).map(|value| (key, value)))
            .collect();
        match selectors[..] {
            [(_, value)] if value.as_str().is_some() => None,
            [(key, _)] => refuse(&format!("has a `{key}` that is not a string")),
            [] => refuse("names none of `version`, `path`, `prefix` and `ref`"),
            _ => refuse("names more than one of `version`, `path`, `prefix` and `ref`"),
        }
    })
}

/// A file task's header entries merged into the one table mise reads:
/// tables key by key, recursively, and any other value over the one
/// before (`merge_header_value` in `src/task/mod.rs`). A later `extends`
/// replaces an earlier one, and a later entry for a tool replaces or
/// extends an earlier one's table.
pub fn merged_header<'a>(
    entries: impl IntoIterator<Item = &'a toml_edit::Table>,
) -> toml_edit::Table {
    fn merge(into: &mut toml_edit::Table, from: &dyn toml_edit::TableLike) {
        for (key, item) in from.iter() {
            if let (Some(new), Some(old)) = (
                item.as_table_like(),
                into.get(key).and_then(toml_edit::Item::as_table_like),
            ) {
                let mut table = toml_edit::Table::new();
                merge(&mut table, old);
                merge(&mut table, new);
                into.insert(key, toml_edit::Item::Table(table));
            } else {
                into.insert(key, item.clone());
            }
        }
    }
    let mut header = toml_edit::Table::new();
    for entry in entries {
        merge(&mut header, entry);
    }
    header
}

/// Whether one of `later`, the header entries after one that names the
/// task tool `name`, replaces that entry's version of it in the merged
/// header (`merged_header`): a `tools` that is no table, a value for the
/// tool where either side is no table, or a `version` of its own.
pub fn header_tool_replaced(
    later: &[&toml_edit::Table],
    earlier: &toml_edit::Item,
    name: &str,
) -> bool {
    later.iter().any(|entry| {
        let Some(tools) = entry.get("tools") else {
            return false;
        };
        let Some(tools) = tools.as_table_like() else {
            return true;
        };
        let Some(tool) = tools.get(name) else {
            return false;
        };
        match (earlier.as_table_like(), tool.as_table_like()) {
            (Some(_), Some(tool)) => tool.contains_key("version"),
            _ => true,
        }
    })
}

/// Why mise drops a file task's `tools`, from its header's entries: mise
/// merges every entry into one table before it reads them
/// (`merged_header`), so two entries can make a tool mise refuses.
pub fn task_header_refusal<'a>(
    entries: impl IntoIterator<Item = &'a toml_edit::Table>,
) -> Option<String> {
    task_tools_refusal(merged_header(entries).get("tools")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// mise merges a file task's header entries before it reads `tools`,
    /// so a tool table split over two entries is one table: two selectors
    /// there are refused, one is not.
    #[test]
    fn header_entries_merge_before_their_tools_are_read() {
        let entries = |lines: &[&str]| -> Option<String> {
            let docs: Vec<toml_edit::DocumentMut> =
                lines.iter().map(|line| line.parse().unwrap()).collect();
            task_header_refusal(docs.iter().map(|doc| doc.as_table()))
        };
        assert!(entries(&["tools.gh.version = \"2.0.0\"", "tools.gh.path = \"/x\""]).is_some());
        assert!(entries(&["tools.gh.version = \"2.0.0\"", "tools.uv = \"0.13.1\""]).is_none());
        assert!(entries(&["tools = { gh = \"2.0.0\" }", "tools.uv = [\"0.13.1\"]"]).is_some());
        assert!(entries(&["description = \"x\""]).is_none());
    }

    /// A later header entry that sets a tool's version, or replaces its
    /// table with a version, replaces an earlier entry's; one that only
    /// adds an option to its table does not, and the last `extends` wins.
    #[test]
    fn later_header_entries_replace_what_mise_merges_over() {
        let docs = |lines: &[&str]| -> Vec<toml_edit::DocumentMut> {
            lines.iter().map(|line| line.parse().unwrap()).collect()
        };
        let replaced = |lines: &[&str]| {
            let docs = docs(lines);
            let tables: Vec<&toml_edit::Table> = docs.iter().map(|doc| doc.as_table()).collect();
            let earlier = &tables[0]["tools"]["jq"];
            header_tool_replaced(&tables[1..], earlier, "jq")
        };
        assert!(replaced(&["tools.jq = \"1.7.0\"", "tools.jq = \"1.7.1\""]));
        assert!(replaced(&[
            "tools = { jq = \"1.7.0\" }",
            "tools.jq.version = \"1.7.1\""
        ]));
        assert!(replaced(&[
            "tools.jq.version = \"1.7.0\"",
            "tools.jq = \"1.7.1\""
        ]));
        assert!(replaced(&[
            "tools.jq.version = \"1.7.0\"",
            "tools.jq.version = \"1.7.1\""
        ]));
        assert!(!replaced(&[
            "tools.jq.version = \"1.7.0\"",
            "tools.jq.os = [\"linux\"]"
        ]));
        assert!(!replaced(&[
            "tools.jq = \"1.7.0\"",
            "tools.uv = \"0.13.1\""
        ]));
        assert!(!replaced(&["tools.jq = \"1.7.0\"", "extends = \"base\""]));
        let docs = docs(&[
            "extends = \"first\"",
            "tools.jq.version = \"1.7.0\"",
            "tools.jq.os = [\"linux\"]",
            "extends = \"last\"",
        ]);
        let merged = merged_header(docs.iter().map(|doc| doc.as_table()));
        assert_eq!(merged["extends"].as_str(), Some("last"));
        assert_eq!(merged["tools"]["jq"]["version"].as_str(), Some("1.7.0"));
        assert!(merged["tools"]["jq"].get("os").is_some());
    }
}
