//! What the server's catch-up probe compares: the default branch and its
//! head, every branch under the Count's prefix with its tip and open pull
//! requests, and his open issues (the dashboard), each with GitHub's
//! `updatedAt`. A run builds it from its inventory; the probe builds the
//! same value from its own query, so equal values mean nothing a run reads
//! changed.
use serde::{Deserialize, Serialize};

/// The observation of one repository. Lists are sorted, so equal states
/// compare equal however GitHub ordered them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// The branch prefix the refs were taken under.
    pub prefix: String,
    /// The default branch's name.
    pub branch: Option<String>,
    /// Its head commit.
    pub head: Option<String>,
    /// Each branch under `prefix`, by full short name, with its tip.
    pub refs: Vec<ObservedRef>,
    /// Every open issue of his: `(number, updatedAt)`.
    pub issues: Vec<(i64, Option<String>)>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ObservedRef {
    pub name: String,
    pub oid: Option<String>,
    /// Open pull requests on it: `(number, headRefOid, updatedAt)`, the
    /// first page of two.
    pub pulls: Vec<(i64, String, Option<String>)>,
    /// More open pull requests than that page holds: both a run and the
    /// probe record the same first page, so an unchanged branch with
    /// many pull requests compares equal.
    #[serde(default)]
    pub more: bool,
}
impl Observation {
    /// The observation a run's inventory gives, under branch prefix
    /// `prefix`. `None` when the inventory did not read everything the
    /// probe compares: a page left unread or an element it could not
    /// decode.
    pub fn of(inventory: &crate::Inventory, prefix: &str) -> Option<Self> {
        if !inventory.refs.complete || !inventory.issues.complete {
            return None;
        }
        let mut refs = Vec::new();
        for item in &inventory.refs.items {
            let item = item.as_ref()?;
            if !item.name.starts_with(prefix) {
                continue;
            }
            let oid = match &item.target {
                Some(crate::receipts::RefTarget::Commit(commit)) => Some(commit.oid.clone()),
                _ => None,
            };
            let mut pulls = Vec::new();
            for pr in &item.associated_pull_requests.items {
                let pr = pr.as_ref()?;
                pulls.push((pr.number, pr.head_ref_oid.clone(), pr.updated_at.clone()));
            }
            // Every element decoded, so an incomplete page has more.
            refs.push(ObservedRef {
                name: item.name.clone(),
                oid,
                pulls,
                more: !item.associated_pull_requests.complete,
            });
        }
        // A cold inventory lists every open issue; the probe asks for his
        // alone, so only his count.
        let bare = |login: &str| login.strip_suffix("[bot]").unwrap_or(login).to_owned();
        let actor = bare(&inventory.actor);
        let mut issues = Vec::new();
        for issue in &inventory.issues.items {
            let issue = issue.as_ref()?;
            if issue
                .author
                .as_ref()
                .is_some_and(|author| bare(&author.login) == actor)
            {
                issues.push((issue.number, issue.updated_at.clone()));
            }
        }
        Some(
            Self {
                prefix: prefix.to_owned(),
                branch: inventory.default_branch.name.clone(),
                head: inventory.default_branch.oid.clone(),
                refs,
                issues,
            }
            .sorted(),
        )
    }
    /// The same value with every list sorted.
    pub fn sorted(mut self) -> Self {
        for r in &mut self.refs {
            r.pulls.sort();
        }
        self.refs.sort();
        self.issues.sort();
        self
    }
}
