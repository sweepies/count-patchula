//! A block the Count keeps at the top of his section of a PR body, between
//! an opening and a closing marker line, each on a line of its own: the
//! rebasing banner and the tainted callout. Putting one up or taking it
//! down leaves everything else in the body byte for byte as it was.
use crate::markers;
use std::borrow::Cow;

/// How one kind of block's marker lines are told apart.
pub(crate) struct Block {
    /// Whether a line, without its line ending, opens the block.
    pub(crate) opens: fn(&str) -> bool,
    /// The line closing the block.
    pub(crate) close: &'static str,
    /// Whether a line, without its line ending, may stand between the
    /// opening and closing lines.
    pub(crate) inner: fn(&str) -> bool,
}

impl Block {
    /// Whether `line` is one of the block's markers on a line of its own,
    /// CRLF or not.
    fn marker(&self, line: &str) -> bool {
        let line = bare(line);
        (self.opens)(line) || line == self.close
    }

    /// Whether his section of `body` carries the block, or a stray marker
    /// line of one.
    pub(crate) fn shown(&self, body: &str) -> bool {
        markers::section(body)
            .is_some_and(|section| section.split_inclusive('\n').any(|l| self.marker(l)))
    }

    /// The marker lines in his section of `body`, without their endings.
    pub(crate) fn markers<'a>(&self, body: &'a str) -> Vec<&'a str> {
        markers::section(body).map_or_else(Vec::new, |section| {
            section
                .split_inclusive('\n')
                .filter(|l| self.marker(l))
                .map(bare)
                .collect()
        })
    }

    /// `body` with `block` at the top of his section, right after the start
    /// marker's line, and everything else byte for byte as it was. The
    /// block takes the start line's ending, so a body GitHub keeps with
    /// CRLF stays CRLF. `None` when the body has no section of his or would
    /// pass GitHub's limit with it. The caller decides whether a block is
    /// already shown.
    pub(crate) fn insert(&self, body: &str, block: &str) -> Option<String> {
        let (before, section, after) = markers::regions(body)?;
        if body.len() + 2 * block.len() > LIMIT {
            return None;
        }
        let (head, block) = match section.strip_prefix(markers::START) {
            Some(rest) if rest.starts_with("\r\n") => (
                markers::START.len() + 2,
                Cow::Owned(block.replace('\n', "\r\n")),
            ),
            Some(rest) if rest.starts_with('\n') => {
                (markers::START.len() + 1, Cow::Borrowed(block))
            }
            // An edit took the line break after the start marker away: the
            // block opens on its own line all the same, and the start marker
            // keeps the line break once the block comes off.
            Some(_) => (markers::START.len(), Cow::Owned(format!("\n{block}"))),
            None => (0, Cow::Borrowed(block)),
        };
        let (head, rest) = section.split_at(head);
        Some(format!("{before}{head}{block}{rest}{after}"))
    }

    /// `body` without any such block in his section; unchanged when it has
    /// none. Every block — its opening line, its inner lines, its closing
    /// line and the blank line after — comes off whole. A marker line that
    /// bounds no such block, edited or quoted into his section, comes off on
    /// its own: whatever stands between two stray markers is never removed
    /// unless every line of it is one the block allows inside.
    pub(crate) fn remove<'a>(&self, body: &'a str) -> Cow<'a, str> {
        let Some((before, section, after)) = markers::regions(body) else {
            return Cow::Borrowed(body);
        };
        if !self.shown(body) {
            return Cow::Borrowed(body);
        }
        let lines: Vec<&str> = section.split_inclusive('\n').collect();
        let mut kept = String::with_capacity(section.len());
        let mut at = 0;
        while at < lines.len() {
            // The inner lines after an opening marker, if a closing one ends them.
            let block = (self.opens)(bare(lines[at]))
                .then(|| {
                    lines[at + 1..]
                        .iter()
                        .take_while(|l| !self.marker(l) && (self.inner)(bare(l)))
                        .count()
                })
                .filter(|&quoted| {
                    quoted > 0
                        && lines
                            .get(at + 1 + quoted)
                            .is_some_and(|l| bare(l) == self.close)
                });
            if let Some(quoted) = block {
                at += quoted + 2;
                // The blank line that separates the block from his text.
                if lines
                    .get(at)
                    .is_some_and(|l| bare(l).is_empty() && l.ends_with('\n'))
                {
                    at += 1;
                }
                continue;
            }
            if !self.marker(lines[at]) {
                kept.push_str(lines[at]);
            }
            at += 1;
        }
        Cow::Owned(format!("{before}{kept}{after}"))
    }
}

/// Whether `line` is a quoted line, as an alert's lines are.
pub(crate) fn quoted(line: &str) -> bool {
    line.starts_with("> ")
}

/// `line` without its line ending.
fn bare(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line))
}

/// GitHub's pull request body limit, with room to spare: a block that would
/// take a body past it is left out rather than cut.
const LIMIT: usize = 65_000;
