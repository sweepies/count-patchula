//! The top-level keys of a mise configuration, classified once.

/// What a top-level configuration key holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
    /// Tool declarations.
    Tools,
    /// Files mise merges into the configuration.
    Include,
    /// Inline task definitions.
    Tasks,
    /// Task loading configuration.
    TaskConfig,
    /// Monorepo layout and task addressing.
    Monorepo,
    /// Templates tasks extend.
    TaskTemplates,
    /// Environment variables.
    Env,
    /// mise settings.
    Settings,
    /// A known key whose contents this projection does not use.
    Inert,
    /// A key this table does not know.
    Unknown,
}

struct Row {
    class: Key,
    /// Whether mise accepts the key in a file another configuration
    /// includes (`ALLOWED` in mise's `parse_remote_fragment`).
    include_allowed: bool,
    /// Whether the key cannot change where a tool installs from, apart from
    /// the `[env]` and `[settings]` contents the manager reads apart and
    /// `task_templates` when no template declares tools.
    plain: bool,
}

const fn row(class: Key, include_allowed: bool, plain: bool) -> Row {
    Row {
        class,
        include_allowed,
        plain,
    }
}

const KEYS: &[(&str, Row)] = &[
    ("_", row(Key::Inert, true, true)),
    ("alias", row(Key::Inert, true, false)),
    ("bootstrap", row(Key::Inert, true, false)),
    ("deps", row(Key::Inert, false, true)),
    ("doctor", row(Key::Inert, false, true)),
    ("dotfiles", row(Key::Inert, false, true)),
    ("env", row(Key::Env, true, true)),
    ("env_path", row(Key::Env, true, false)),
    (
        "experimental_monorepo_root",
        row(Key::Monorepo, false, true),
    ),
    ("hooks", row(Key::Inert, true, true)),
    ("include", row(Key::Include, false, true)),
    ("min_version", row(Key::Inert, true, true)),
    ("monorepo", row(Key::Monorepo, false, true)),
    ("monorepo_root", row(Key::Monorepo, false, true)),
    ("packages", row(Key::Inert, false, true)),
    ("plugins", row(Key::Inert, true, false)),
    ("redactions", row(Key::Inert, false, true)),
    ("settings", row(Key::Settings, false, true)),
    ("shell_alias", row(Key::Inert, true, true)),
    ("skills", row(Key::Inert, false, true)),
    ("task_config", row(Key::TaskConfig, false, true)),
    ("task_templates", row(Key::TaskTemplates, false, true)),
    ("tasks", row(Key::Tasks, false, true)),
    ("tool_alias", row(Key::Inert, true, false)),
    ("tool_config", row(Key::Inert, false, true)),
    ("tools", row(Key::Tools, true, true)),
    ("upgrade_prs", row(Key::Inert, false, true)),
    ("vars", row(Key::Inert, true, true)),
    ("watch_files", row(Key::Inert, false, true)),
    ("wrappers", row(Key::Inert, true, true)),
];

fn row_of(key: &str) -> Option<&'static Row> {
    KEYS.iter()
        .find_map(|(name, row)| (*name == key).then_some(row))
}

/// The class of `key`, or `Key::Unknown`.
pub fn class(key: &str) -> Key {
    row_of(key).map_or(Key::Unknown, |row| row.class)
}

/// Whether the key cannot change where a tool installs from, subject to the
/// contents checks the manager makes for `[env]`, `[settings]` and
/// `[task_templates]`.
pub fn plain(key: &str) -> bool {
    row_of(key).is_some_and(|row| row.plain)
}

/// The first key of an included file that mise refuses there.
pub fn fragment_refusal(doc: &toml_edit::Table) -> Option<&str> {
    doc.iter()
        .map(|(key, _)| key)
        .find(|key| row_of(key).is_none_or(|row| !row.include_allowed))
}
