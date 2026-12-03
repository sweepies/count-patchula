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

/// One repository's selection in an observing query, with its variables
/// suffixed `index`: the default branch and head, the branches under
/// `prefix` (`first` of them) with their first two open pull requests,
/// and the issues `$a` (an `IssueFilters` the query declares once)
/// admits. The catch-up probe batches it; a run that wrote sends it
/// alone.
pub struct Selection {
    pub declarations: String,
    pub fields: String,
    pub variables: Vec<(String, serde_json::Value)>,
}
pub fn selection(index: usize, prefix: &str, first: usize) -> Selection {
    let scope = RefScope::of(prefix);
    Selection {
        declarations: format!("$p{index}: String!, $q{index}: String, $f{index}: Int!"),
        fields: format!(
            "nameWithOwner defaultBranchRef {{ name target {{ oid }} }} \
             refs(refPrefix: $p{index}, query: $q{index}, first: $f{index}) {{ \
             pageInfo {{ hasNextPage }} nodes {{ name target {{ oid }} \
             associatedPullRequests(states: [OPEN], first: 2) {{ pageInfo {{ hasNextPage }} \
             nodes {{ number headRefOid updatedAt }} }} }} }} \
             issues(states: [OPEN], filterBy: $a, first: 100) {{ \
             pageInfo {{ hasNextPage }} nodes {{ number updatedAt }} }}"
        ),
        variables: vec![
            (
                format!("p{index}"),
                serde_json::json!(format!("refs/heads/{}", scope.base)),
            ),
            (format!("q{index}"), serde_json::json!(scope.query)),
            (format!("f{index}"), serde_json::json!(first.clamp(1, 100))),
        ],
    }
}

/// What an observing selection's answer for one repository holds.
#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    Observed(Observation),
    /// More branches under the prefix than the page asked for.
    MoreRefs,
    /// More open issues of his than one page.
    MoreIssues,
    /// A connection missing, null or with an element that did not decode:
    /// never read as empty.
    Unreadable,
}

/// The observation in `repo`, one repository's answer to [`selection`]
/// under `prefix`.
pub fn read(repo: &serde_json::Value, prefix: &str) -> Read {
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
    match refs["pageInfo"]["hasNextPage"].as_bool() {
        Some(false) => {}
        Some(true) => return Read::MoreRefs,
        None => return Read::Unreadable,
    }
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
            refs: seen,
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
    )
}

/// What a run that wrote leaves for the probe: `repository` read again
/// with the probe's own selection once its writes are done, so the probe
/// compares GitHub with what the run left rather than running it again to
/// find out. `actor` is the run's login, which his issues are filtered by.
/// `None` when the answer could not be read whole.
pub async fn after_write(
    client: &patchula_github::Client,
    repository: &str,
    prefix: &str,
    actor: &str,
) -> Option<Observation> {
    let (owner, name) = repository.split_once('/')?;
    let selection = selection(0, prefix, 100);
    let mut variables = serde_json::Map::new();
    variables.insert("o0".into(), serde_json::json!(owner));
    variables.insert("n0".into(), serde_json::json!(name));
    variables.insert("a".into(), serde_json::json!({ "createdBy": actor }));
    variables.extend(selection.variables);
    let query = format!(
        "query Observe($o0: String!, $n0: String!, {}, $a: IssueFilters) {{ \
         r0: repository(owner: $o0, name: $n0) {{ {} }} }}",
        selection.declarations, selection.fields
    );
    let mut data: serde_json::Map<String, serde_json::Value> =
        patchula_http::site::scope("observe", client.graphql(&query, variables.into()))
            .await
            .ok()?;
    let repo = data.remove("r0")?;
    match read(&repo, prefix) {
        Read::Observed(observation) => Some(observation),
        _ => None,
    }
}
