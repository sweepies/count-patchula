//! What the sweep's lost-webhook probe compares: the default branch and
//! its head, every branch under the Count's prefix with its tip and open
//! pull requests, and his open issues (the dashboard), each with GitHub's
//! `updatedAt`. A run builds it from its inventory; the probe builds the
//! same value from its own query, so equal values mean nothing a run reads
//! changed. A run that wrote also keeps what it wrote ([`Wrote`]), so the
//! probe tells the run's own writes from someone else's.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The most branches or issues one selection asks for: GitHub's page.
pub const PAGE: usize = 100;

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
    /// Toggling Issues can leave the list empty on both sides of a sweep.
    pub issues_disabled: bool,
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
                issues_disabled: inventory.issues_disabled,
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

/// A login without the `[bot]` suffix GraphQL and REST disagree on.
fn bare(login: &str) -> &str {
    login.strip_suffix("[bot]").unwrap_or(login)
}

/// What a run wrote after its inventory's observation: its receipts, as
/// the probe accepts them. A difference the probe finds on one of his
/// branches or pull requests, or on his issues, is the run's own when it
/// matches these: a branch at the tip the run pushed, or gone because the
/// run deleted it; a pull request the run closed; anything else last
/// updated no later than `at`. A pull request that appeared must be one
/// the run opened, and an issue that went one the run closed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wrote {
    /// When the run's writes ended, in Unix milliseconds.
    pub at: i64,
    /// Each branch the run wrote, by full short name: the tip it pushed,
    /// or `None` for one it deleted.
    pub refs: BTreeMap<String, Option<String>>,
    /// Pull requests the run opened: each must still be open.
    pub opened: BTreeSet<i64>,
    /// Pull requests the run closed or merged.
    pub removed: BTreeSet<i64>,
    /// Issues the run created, edited or closed: the dashboard.
    pub issues: BTreeSet<i64>,
}

/// What the probe found different from a stored observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Difference {
    /// The default branch or its head moved.
    Head,
    /// A branch under the Count's prefix appeared, moved or went.
    Refs,
    /// An open pull request on one of his branches changed.
    Pulls,
    /// An open issue of his changed: the dashboard.
    Dashboard,
}
/// A probe's answer against a stored observation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Compared {
    /// Nothing differs.
    Same,
    /// Only what the run wrote differs: the answer is the repository's
    /// observation from now on, with nothing written after it.
    Adopt(Observation),
    /// Something the run did not write differs: the repository runs.
    Different(Difference),
}

/// Compares the probe's answer `probed` with the stored `observed`, and
/// what the run wrote after it, if it wrote. With `refs_read` false the
/// branches were not all read (more than a page of them), so only the
/// head and the issues count.
pub fn compare(
    observed: &Observation,
    wrote: Option<&Wrote>,
    probed: &Observation,
    refs_read: bool,
) -> Compared {
    if probed.branch != observed.branch || probed.head != observed.head {
        return Compared::Different(Difference::Head);
    }
    if probed.issues_disabled != observed.issues_disabled {
        return Compared::Different(Difference::Dashboard);
    }
    let Some(wrote) = wrote else {
        if refs_read {
            if probed
                .refs
                .iter()
                .map(|r| (&r.name, &r.oid))
                .ne(observed.refs.iter().map(|r| (&r.name, &r.oid)))
            {
                return Compared::Different(Difference::Refs);
            }
            if probed.refs != observed.refs {
                return Compared::Different(Difference::Pulls);
            }
        }
        if probed.issues != observed.issues {
            return Compared::Different(Difference::Dashboard);
        }
        return Compared::Same;
    };
    if refs_read && let Some(difference) = foreign_refs(observed, wrote, probed) {
        return Compared::Different(difference);
    }
    let before = |updated: &Option<String>| updated_by(updated.as_deref(), wrote.at);
    let issues: BTreeMap<i64, &Option<String>> = observed
        .issues
        .iter()
        .map(|(number, updated)| (*number, updated))
        .collect();
    let found: BTreeSet<i64> = probed.issues.iter().map(|(number, _)| *number).collect();
    if probed
        .issues
        .iter()
        .any(|(number, updated)| issues.get(number) != Some(&updated) && !before(updated))
        || issues
            .keys()
            .any(|number| !found.contains(number) && !wrote.issues.contains(number))
    {
        return Compared::Different(Difference::Dashboard);
    }
    let mut adopted = probed.clone();
    if !refs_read {
        adopted.refs.clone_from(&observed.refs);
    }
    Compared::Adopt(adopted)
}

/// The first difference on his branches and their pull requests that the
/// run's receipts do not account for.
fn foreign_refs(observed: &Observation, wrote: &Wrote, probed: &Observation) -> Option<Difference> {
    let by_name = |observation: &Observation| -> BTreeMap<String, ObservedRef> {
        observation
            .refs
            .iter()
            .map(|r| (r.name.clone(), r.clone()))
            .collect()
    };
    let (before, after) = (by_name(observed), by_name(probed));
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    for name in &names {
        let (was, is) = (before.get(*name), after.get(*name));
        let tip = |r: Option<&ObservedRef>| r.map(|r| r.oid.clone());
        if tip(was) == tip(is) {
            // The same tip with a second page that came or went: only a
            // branch the run wrote may change that.
            if was.map(|r| r.more) != is.map(|r| r.more) && !wrote.refs.contains_key(*name) {
                return Some(Difference::Pulls);
            }
            continue;
        }
        let ours = match wrote.refs.get(*name) {
            Some(Some(pushed)) => is.and_then(|r| r.oid.as_ref()) == Some(pushed),
            Some(None) => is.is_none(),
            None => false,
        };
        if !ours {
            return Some(Difference::Refs);
        }
    }
    let pulls =
        |refs: &BTreeMap<String, ObservedRef>| -> BTreeMap<i64, (String, String, Option<String>)> {
            refs.values()
                .flat_map(|r| {
                    r.pulls.iter().map(|(number, oid, updated)| {
                        (*number, (r.name.clone(), oid.clone(), updated.clone()))
                    })
                })
                .collect()
        };
    let (was, is) = (pulls(&before), pulls(&after));
    for (number, pull) in &is {
        // A pull request someone else opened on one of his branches is
        // never the run's, however early.
        if !was.contains_key(number) && !wrote.opened.contains(number) {
            return Some(Difference::Pulls);
        }
        if was.get(number) != Some(pull) && !updated_by(pull.2.as_deref(), wrote.at) {
            return Some(Difference::Pulls);
        }
    }
    for (number, (name, ..)) in &was {
        // GitHub closes a pull request whose head branch the run deleted.
        if !is.contains_key(number)
            && !wrote.removed.contains(number)
            && wrote.refs.get(name) != Some(&None)
        {
            return Some(Difference::Pulls);
        }
    }
    if wrote.opened.iter().any(|number| !is.contains_key(number)) {
        return Some(Difference::Pulls);
    }
    None
}

/// Whether `updated`, a GitHub `updatedAt`, is no later than `at` (Unix
/// milliseconds). One that is absent counts as no later; one that does not
/// parse as later.
fn updated_by(updated: Option<&str>, at: i64) -> bool {
    let Some(updated) = updated else {
        return true;
    };
    chrono::DateTime::parse_from_rfc3339(updated)
        .is_ok_and(|updated| updated.timestamp_millis() <= at)
}

/// How a repository's branches under a prefix are asked for: `refPrefix`
/// takes whole directories, so a prefix ending in `/` is asked for
/// exactly; any other is its directory plus a search for the rest, which
/// the prefix filters after.
pub struct RefScope {
    /// `refs/heads/` relative, empty or ending in `/`.
    pub base: String,
    pub query: Option<String>,
}
impl RefScope {
    pub fn of(prefix: &str) -> Self {
        let cut = prefix.rfind('/').map_or(0, |at| at + 1);
        let (base, rest) = prefix.split_at(cut);
        Self {
            base: base.to_owned(),
            query: (!rest.is_empty()).then(|| rest.to_owned()),
        }
    }
}

/// One repository's selection in a probe query, with its variables
/// suffixed `index`: the default branch and head, the branches under
/// `prefix` (`first` of them) with their first two open pull requests,
/// and the open issues created by `actor`. With `checks`, each pull
/// request also carries its head commit's check rollup ([`checks`]).
pub struct Selection {
    pub declarations: String,
    pub fields: String,
    pub variables: Vec<(String, serde_json::Value)>,
}
pub fn selection(index: usize, prefix: &str, first: usize, actor: &str, checks: bool) -> Selection {
    let scope = RefScope::of(prefix);
    let rollup = if checks {
        " commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }"
    } else {
        ""
    };
    Selection {
        declarations: format!(
            "$p{index}: String!, $q{index}: String, $f{index}: Int!, $a{index}: IssueFilters"
        ),
        fields: format!(
            "nameWithOwner hasIssuesEnabled defaultBranchRef {{ name target {{ oid }} }} \
             refs(refPrefix: $p{index}, query: $q{index}, first: $f{index}) {{ \
             pageInfo {{ hasNextPage }} nodes {{ name target {{ oid }} \
             associatedPullRequests(states: [OPEN], first: 2) {{ pageInfo {{ hasNextPage }} \
             nodes {{ number headRefOid updatedAt{rollup} }} }} }} }} \
             issues(states: [OPEN], filterBy: $a{index}, first: {PAGE}) {{ \
             pageInfo {{ hasNextPage }} nodes {{ number updatedAt }} }}"
        ),
        variables: vec![
            (
                format!("p{index}"),
                serde_json::json!(format!("refs/heads/{}", scope.base)),
            ),
            (format!("q{index}"), serde_json::json!(scope.query)),
            (format!("f{index}"), serde_json::json!(first.clamp(1, PAGE))),
            (
                format!("a{index}"),
                serde_json::json!({ "createdBy": actor }),
            ),
        ],
    }
}

/// The check rollup of each open pull request's head commit in `repo`, an
/// answer to [`selection`] with `checks`: `(headRefOid, state)`, the state
/// `None` when the commit has no checks or statuses.
pub fn checks(repo: &serde_json::Value) -> BTreeMap<i64, (String, Option<String>)> {
    let mut found = BTreeMap::new();
    for node in repo["refs"]["nodes"].as_array().into_iter().flatten() {
        for pr in node["associatedPullRequests"]["nodes"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let (Some(number), Some(head)) = (pr["number"].as_i64(), pr["headRefOid"].as_str())
            else {
                continue;
            };
            let state = pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["state"]
                .as_str()
                .map(str::to_owned);
            found.insert(number, (head.to_owned(), state));
        }
    }
    found
}

/// What a probe selection's answer for one repository holds.
#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    /// The observation, and whether every branch under the prefix was read.
    Observed(Observation, bool),
    /// More branches under the prefix than the page asked for.
    MoreRefs,
    /// More open issues of his than one page.
    MoreIssues,
    /// A connection missing, null or with an element that did not decode:
    /// never read as empty.
    Unreadable,
}

/// The observation in `repo`, one repository's answer to [`selection`]
/// under `prefix`. With `capped`, the selection asked for a whole page of
/// branches and a further page is expected: the answer is read without
/// them rather than as a difference.
pub fn read(repo: &serde_json::Value, prefix: &str, capped: bool) -> Read {
    use serde_json::Value;
    let refs = &repo["refs"];
    let issues = &repo["issues"];
    let readable = |nodes: &Value| {
        nodes
            .as_array()
            .is_some_and(|n| n.iter().all(Value::is_object))
    };
    if !readable(&refs["nodes"])
        || !readable(&issues["nodes"])
        || refs["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|node| !readable(&node["associatedPullRequests"]["nodes"]))
    {
        return Read::Unreadable;
    }
    let refs_read = match refs["pageInfo"]["hasNextPage"].as_bool() {
        Some(false) => true,
        Some(true) if capped => false,
        Some(true) => return Read::MoreRefs,
        None => return Read::Unreadable,
    };
    let scope = RefScope::of(prefix);
    let mut seen = Vec::new();
    for node in refs["nodes"].as_array().into_iter().flatten() {
        let Some(name) = node["name"].as_str() else {
            return Read::Unreadable;
        };
        // Names come relative to `refPrefix`; a search may return names
        // the prefix does not start, which the prefix decides.
        let name = format!("{}{name}", scope.base);
        if !name.starts_with(prefix) {
            continue;
        }
        let pulls = &node["associatedPullRequests"];
        let Some(more) = pulls["pageInfo"]["hasNextPage"].as_bool() else {
            return Read::Unreadable;
        };
        seen.push(ObservedRef {
            more,
            name,
            oid: node["target"]["oid"].as_str().map(str::to_owned),
            pulls: pulls["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|pr| {
                    (
                        pr["number"].as_i64().unwrap_or_default(),
                        pr["headRefOid"].as_str().unwrap_or_default().to_owned(),
                        pr["updatedAt"].as_str().map(str::to_owned),
                    )
                })
                .collect(),
        });
    }
    match issues["pageInfo"]["hasNextPage"].as_bool() {
        Some(false) => {}
        Some(true) => return Read::MoreIssues,
        None => return Read::Unreadable,
    }
    Read::Observed(
        Observation {
            prefix: prefix.to_owned(),
            branch: repo["defaultBranchRef"]["name"].as_str().map(str::to_owned),
            head: repo["defaultBranchRef"]["target"]["oid"]
                .as_str()
                .map(str::to_owned),
            refs: if refs_read { seen } else { Vec::new() },
            issues_disabled: repo["hasIssuesEnabled"].as_bool() == Some(false),
            issues: issues["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|issue| {
                    (
                        issue["number"].as_i64().unwrap_or_default(),
                        issue["updatedAt"].as_str().map(str::to_owned),
                    )
                })
                .collect(),
        }
        .sorted(),
        refs_read,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation() -> Observation {
        Observation {
            prefix: "patchula/".into(),
            branch: Some("main".into()),
            head: Some("h".into()),
            refs: vec![ObservedRef {
                name: "patchula/a".into(),
                oid: Some("t".into()),
                pulls: vec![(1, "t".into(), Some("2027-01-01T00:00:00Z".into()))],
                more: false,
            }],
            issues_disabled: false,
            issues: vec![(7, Some("2027-01-01T00:00:00Z".into()))],
        }
    }

    const AT: i64 = 1_798_761_600_000; // 2027-01-01T00:00:00Z

    #[test]
    fn an_unwritten_repository_differs_in_whatever_moved() {
        let before = observation();
        assert_eq!(compare(&before, None, &before, true), Compared::Same);
        let mut pushed = before.clone();
        pushed.head = Some("h2".into());
        assert_eq!(
            compare(&before, None, &pushed, true),
            Compared::Different(Difference::Head)
        );
        let mut edited = before.clone();
        edited.refs[0].pulls[0].2 = Some("2027-01-02T00:00:00Z".into());
        assert_eq!(
            compare(&before, None, &edited, true),
            Compared::Different(Difference::Pulls)
        );
        let mut closed = before.clone();
        closed.refs[0].pulls.clear();
        assert_eq!(
            compare(&before, None, &closed, true),
            Compared::Different(Difference::Pulls)
        );
        let mut ticked = before.clone();
        ticked.issues[0].1 = Some("2027-01-02T00:00:00Z".into());
        assert_eq!(
            compare(&before, None, &ticked, true),
            Compared::Different(Difference::Dashboard)
        );
        // Branches not read: only the head and issues count.
        assert_eq!(compare(&before, None, &closed, false), Compared::Same);
    }

    #[test]
    fn a_run_that_wrote_is_accepted_only_for_what_it_wrote() {
        let before = observation();
        let wrote = Wrote {
            at: AT + 60_000,
            refs: BTreeMap::from([
                ("patchula/a".into(), Some("t2".into())),
                ("patchula/b".into(), Some("u".into())),
            ]),
            opened: BTreeSet::from([2]),
            ..Wrote::default()
        };
        let mut after = before.clone();
        after.refs[0].oid = Some("t2".into());
        after.refs[0].pulls[0] = (1, "t2".into(), Some("2027-01-01T00:01:00Z".into()));
        after.refs.push(ObservedRef {
            name: "patchula/b".into(),
            oid: Some("u".into()),
            pulls: vec![(2, "u".into(), Some("2027-01-01T00:00:30Z".into()))],
            more: false,
        });
        after.issues[0].1 = Some("2027-01-01T00:00:59Z".into());
        assert_eq!(
            compare(&before, Some(&wrote), &after, true),
            Compared::Adopt(after.clone())
        );

        // Someone touched the dashboard after the run's writes ended.
        let mut ticked = after.clone();
        ticked.issues[0].1 = Some("2027-01-01T00:05:00Z".into());
        assert_eq!(
            compare(&before, Some(&wrote), &ticked, true),
            Compared::Different(Difference::Dashboard)
        );
        // Someone pushed to a branch the run did not write.
        let mut pushed = after.clone();
        pushed.refs[0].oid = Some("x".into());
        assert_eq!(
            compare(&before, Some(&wrote), &pushed, true),
            Compared::Different(Difference::Refs)
        );
        // The pull request the run opened was closed.
        let mut closed = after.clone();
        closed.refs[1].pulls.clear();
        assert_eq!(
            compare(&before, Some(&wrote), &closed, true),
            Compared::Different(Difference::Pulls)
        );
        // A pull request the run did not close went.
        let mut gone = after.clone();
        gone.refs[0].pulls.clear();
        assert_eq!(
            compare(&before, Some(&wrote), &gone, true),
            Compared::Different(Difference::Pulls)
        );
        // The head moved.
        let mut moved = after;
        moved.head = Some("h2".into());
        assert_eq!(
            compare(&before, Some(&wrote), &moved, true),
            Compared::Different(Difference::Head)
        );
    }

    #[test]
    fn a_pull_request_someone_opened_on_his_branch_is_never_the_runs() {
        let before = observation();
        let wrote = Wrote {
            at: AT + 60_000,
            ..Wrote::default()
        };
        let mut after = before.clone();
        after.refs[0]
            .pulls
            .push((9, "t".into(), Some("2027-01-01T00:00:10Z".into())));
        assert_eq!(
            compare(&before, Some(&wrote), &after, true),
            Compared::Different(Difference::Pulls)
        );
    }

    #[test]
    fn a_dashboard_the_run_closed_is_its_own() {
        let before = observation();
        let mut after = before.clone();
        after.issues.clear();
        let mut wrote = Wrote {
            at: AT,
            ..Wrote::default()
        };
        assert_eq!(
            compare(&before, Some(&wrote), &after, true),
            Compared::Different(Difference::Dashboard)
        );
        wrote.issues.insert(7);
        assert_eq!(
            compare(&before, Some(&wrote), &after, true),
            Compared::Adopt(after)
        );
    }

    #[test]
    fn a_check_rollup_is_read_per_pull_request() {
        let repo = serde_json::json!({"refs":{"nodes":[{"name":"a","associatedPullRequests":{"nodes":[
            {"number":1,"headRefOid":"t","commits":{"nodes":[{"commit":{"statusCheckRollup":{"state":"SUCCESS"}}}]}},
            {"number":2,"headRefOid":"u","commits":{"nodes":[{"commit":{"statusCheckRollup":null}}]}}]}}]}});
        assert_eq!(
            checks(&repo),
            BTreeMap::from([
                (1, ("t".to_owned(), Some("SUCCESS".to_owned()))),
                (2, ("u".to_owned(), None)),
            ])
        );
    }

    #[test]
    fn a_branch_the_run_deleted_takes_its_pull_request_with_it() {
        let before = observation();
        let wrote = Wrote {
            at: AT,
            refs: BTreeMap::from([("patchula/a".into(), None)]),
            ..Wrote::default()
        };
        let mut after = before.clone();
        after.refs.clear();
        assert_eq!(
            compare(&before, Some(&wrote), &after, true),
            Compared::Adopt(after)
        );
    }

    /// A branch with more open pull requests than the page of two holds is
    /// recorded the same way by a run and by the probe: unchanged, it
    /// matches; a change on its first page still differs.
    #[test]
    fn a_branch_with_many_pull_requests_compares_like_for_like() {
        let answer = |updated: &str| {
            serde_json::json!({"nameWithOwner":"owner/repo",
                "defaultBranchRef":{"name":"main","target":{"oid":"h"}},
                "refs":{"pageInfo":{"hasNextPage":false},"nodes":[{"name":"a","target":{"oid":"t"},
                    "associatedPullRequests":{"pageInfo":{"hasNextPage":true},"nodes":[
                        {"number":1,"headRefOid":"t","updatedAt":"u1"},
                        {"number":2,"headRefOid":"t","updatedAt":updated}]}}]},
                "issues":{"pageInfo":{"hasNextPage":false},"nodes":[]}})
        };
        let Read::Observed(stored, true) = read(&answer("u2"), "patchula/", false) else {
            panic!("the answer reads");
        };
        assert!(stored.refs[0].more);
        let Read::Observed(same, true) = read(&answer("u2"), "patchula/", false) else {
            panic!("the answer reads");
        };
        assert_eq!(compare(&stored, None, &same, true), Compared::Same);
        let Read::Observed(changed, true) = read(&answer("u3"), "patchula/", false) else {
            panic!("the answer reads");
        };
        assert_eq!(
            compare(&stored, None, &changed, true),
            Compared::Different(Difference::Pulls)
        );
    }

    #[test]
    fn a_null_connection_is_unreadable_and_a_full_page_is_read_without_its_branches() {
        let null = serde_json::json!({"refs":{"pageInfo":{"hasNextPage":false},"nodes":null},
            "issues":{"pageInfo":{"hasNextPage":false},"nodes":[]}});
        assert_eq!(read(&null, "patchula/", false), Read::Unreadable);
        let more = serde_json::json!({"defaultBranchRef":{"name":"main","target":{"oid":"h"}},
            "refs":{"pageInfo":{"hasNextPage":true},"nodes":[]},
            "issues":{"pageInfo":{"hasNextPage":false},"nodes":[]}});
        assert_eq!(read(&more, "patchula/", false), Read::MoreRefs);
        assert!(matches!(
            read(&more, "patchula/", true),
            Read::Observed(_, false)
        ));
    }
}
