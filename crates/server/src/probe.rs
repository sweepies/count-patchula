//! The catch-up probe: reads, per installation and in batched GraphQL
//! queries, what each settled repository's last run left on GitHub — the
//! default branch's head, the Count's branches with their open pull
//! requests and their `updatedAt`, his open issues — and queues the
//! repository when that differs, so a lost webhook is acted on within the
//! freshness interval. A repository without a config is asked only
//! whether one appeared. Owner, name and branch prefix go in as variables,
//! never into the query text. See `internals/scheduler.md`.
use crate::reload::Reload;
use crate::runtime::{Error, installation_client};
use chrono::{DateTime, Utc};
use patchula_cache::{
    Cache,
    settled::{Difference, Probed, Row},
};
use patchula_config::settings::Settings;
use patchula_github::app::App;
use patchula_http::Transport;
use patchula_update::observe::{Observation, ObservedRef};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::{Mutex, watch};

/// How often the prober looks for due repositories.
pub(crate) const TICK: Duration = Duration::from_secs(10);
/// Configured repositories per query.
const CONFIGURED: usize = 25;
/// Repositories without a config per query.
const UNCONFIGURED: usize = 50;
/// Due rows one tick reads per installation.
const DUE: usize = 200;

/// What one tick did, over every installation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProbeTick {
    /// Queries sent.
    pub queries: usize,
    /// GraphQL points they cost, as `rateLimit.cost` reported.
    pub points: i64,
    /// Repositories found as their observation says.
    pub same: usize,
    /// Repositories queued for a difference.
    pub different: usize,
    /// Repositories whose read failed.
    pub failed: usize,
    /// Installations skipped while short of GraphQL budget.
    pub yielded: usize,
}

/// The prober: per installation, when it may send again after finding
/// its GraphQL budget under half.
pub(crate) struct Prober {
    app: Arc<App>,
    transport: Arc<dyn Transport>,
    cache: Cache,
    /// The App's login, which `createdBy` filters his issues by.
    bot: String,
    resume: Mutex<BTreeMap<u64, i64>>,
}

impl Prober {
    pub(crate) fn new(
        app: Arc<App>,
        transport: Arc<dyn Transport>,
        cache: Cache,
        bot: String,
    ) -> Self {
        Self {
            app,
            transport,
            cache,
            bot,
            resume: Mutex::default(),
        }
    }

    pub(crate) async fn run(
        self: Arc<Self>,
        settings: Reload,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), Error> {
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            self.tick(&settings.current(), now()).await?;
            tokio::select! { _ = tokio::time::sleep(TICK) => {}, _ = stop.changed() => {} }
        }
    }

    /// Probes the repositories due at `now` in every allowed installation.
    pub(crate) async fn tick(
        &self,
        settings: &Settings,
        now: DateTime<Utc>,
    ) -> Result<ProbeTick, Error> {
        let now_ms = now.timestamp_millis();
        let fresh_ms = settings.server.freshness_secs as i64 * 1000;
        let mut tick = ProbeTick::default();
        let installations = self
            .cache
            .settled_installations()
            .await
            .map_err(Error::cause("cannot read settled installations"))?;
        for id in installations
            .into_iter()
            .filter(|id| settings.installation_allowed(*id))
        {
            if self
                .resume
                .lock()
                .await
                .get(&id)
                .is_some_and(|at| *at > now_ms)
            {
                tick.yielded += 1;
                continue;
            }
            // Paced over the interval: at most twice the installation's
            // share of a tick, and never less than a full query, so a start
            // with every row due spreads its first round instead of bursting.
            let settled = self
                .cache
                .settled_count(id)
                .await
                .map_err(Error::cause("cannot count settled repositories"))?;
            let fresh = fresh_ms.max(1);
            let share = (2 * settled as i64 * TICK.as_millis() as i64 + fresh - 1) / fresh;
            let limit = (share as usize).clamp(CONFIGURED, DUE);
            let due = self
                .cache
                .probe_due(id, now_ms, limit)
                .await
                .map_err(Error::cause("cannot read due probes"))?;
            if due.is_empty() {
                continue;
            }
            let mut results = Vec::new();
            let (mut configured, mut unconfigured) = (Vec::new(), Vec::new());
            for row in due {
                // One the allowlist no longer admits is looked at again an
                // interval later, so it never holds the oldest slots.
                if !settings.allows(id, &row.repo) {
                    results.push((row, Probed::Skipped));
                    continue;
                }
                match (row.configured, row.observation.as_deref()) {
                    (Some(false), _) => unconfigured.push(row),
                    (_, Some(observation)) => match serde_json::from_str(observation) {
                        Ok(observation) => configured.push((row, observation)),
                        Err(_) => results.push((row, Probed::Different(Difference::Unobserved))),
                    },
                    // The last run wrote, or could not see everything: a run
                    // reads what it left.
                    (_, None) => results.push((row, Probed::Different(Difference::Unobserved))),
                }
            }
            let client =
                installation_client(&self.app, id, &self.cache, settings, &self.transport)?;
            let actor = self.bot.as_str();
            // Once a query finds the budget under half, the rest of this
            // installation's batches wait for the reset; they stay due.
            let mut yielded = false;
            for batch in configured.chunks(CONFIGURED) {
                if yielded {
                    break;
                }
                let rows: Vec<_> = batch.iter().map(|(row, _)| row.clone()).collect();
                match query(&client, &rows, Some((batch, actor))).await {
                    Ok(answer) => {
                        tick.queries += 1;
                        tick.points += answer.cost;
                        for (index, (row, observation)) in batch.iter().enumerate() {
                            let probed = compare_configured(row, observation, &answer, index);
                            results.push((row.clone(), probed));
                        }
                        yielded = self.budget(id, &answer).await;
                    }
                    Err(error) => {
                        tracing::warn!(target: "patchula_server", installation = id, %error, "probe query failed");
                        results.extend(rows.into_iter().map(|row| (row, Probed::Failed)));
                    }
                }
            }
            for batch in unconfigured.chunks(UNCONFIGURED) {
                if yielded {
                    break;
                }
                match query(&client, batch, None).await {
                    Ok(answer) => {
                        tick.queries += 1;
                        tick.points += answer.cost;
                        for (index, row) in batch.iter().enumerate() {
                            results.push((row.clone(), compare_unconfigured(row, &answer, index)));
                        }
                        yielded = self.budget(id, &answer).await;
                    }
                    Err(error) => {
                        tracing::warn!(target: "patchula_server", installation = id, %error, "probe query failed");
                        results.extend(batch.iter().map(|row| (row.clone(), Probed::Failed)));
                    }
                }
            }
            let applied = self
                .cache
                .probed(
                    results,
                    now_ms,
                    now_ms + fresh_ms,
                    settings.server.coalescing_ms as i64,
                )
                .await
                .map_err(Error::cause("cannot apply probe results"))?;
            tick.same += applied.same;
            tick.different += applied.different;
            tick.failed += applied.failed;
        }
        if tick.queries > 0 {
            tracing::info!(target: "patchula_server", queries = tick.queries, points = tick.points,
                same = tick.same, different = tick.different, failed = tick.failed, "probe round");
        }
        Ok(tick)
    }

    /// Stops probing the installation until its budget resets when a
    /// query found it under half: runs come first.
    /// Whether it yields.
    async fn budget(&self, id: u64, answer: &Answer) -> bool {
        if let Some((remaining, limit, reset)) = answer.limit
            && remaining * 2 < limit
        {
            tracing::info!(target: "patchula_server", installation = id, remaining, limit,
                "probe yields to runs until the GraphQL budget resets");
            self.resume.lock().await.insert(id, reset);
            return true;
        }
        false
    }
}

/// One query's answer: each alias's repository, and its rate-limit report.
struct Answer {
    repositories: Map<String, Value>,
    cost: i64,
    limit: Option<(i64, i64, i64)>,
}

/// The alias of the `index`th repository in a query.
fn alias(index: usize) -> String {
    format!("r{index}")
}

/// Sends one probe query over `rows`: configured ones (with the
/// observations whose prefixes and ref counts shape their selections)
/// when `observed` is given, else repositories without a config.
async fn query(
    client: &patchula_github::Client,
    rows: &[Row],
    observed: Option<(&[(Row, Observation)], &str)>,
) -> Result<Answer, patchula_github::Error> {
    let mut declarations = Vec::new();
    let mut fields = Vec::new();
    let mut variables = Map::new();
    for (index, row) in rows.iter().enumerate() {
        let (owner, name) = row.repo.split_once('/').unwrap_or((&row.repo, ""));
        variables.insert(format!("o{index}"), json!(owner));
        variables.insert(format!("n{index}"), json!(name));
        declarations.push(format!("$o{index}: String!, $n{index}: String!"));
        let selection = match observed {
            Some((observed, _)) => {
                let observation = &observed[index].1;
                let scope = RefScope::of(&observation.prefix);
                variables.insert(
                    format!("p{index}"),
                    json!(format!("refs/heads/{}", scope.base)),
                );
                variables.insert(format!("q{index}"), json!(scope.query));
                // Under an exact prefix, one more than the branches it saw:
                // a new one shows as a node or a next page, and nothing pays
                // for a hundred. A prefix that is not a directory is matched
                // by a search that may return others, so it reads a page.
                let first = if scope.query.is_some() {
                    100
                } else {
                    (observation.refs.len() + 1).min(100)
                };
                variables.insert(format!("f{index}"), json!(first));
                declarations.push(format!(
                    "$p{index}: String!, $q{index}: String, $f{index}: Int!"
                ));
                format!(
                    "nameWithOwner defaultBranchRef {{ name target {{ oid }} }} \
                     refs(refPrefix: $p{index}, query: $q{index}, first: $f{index}) {{ \
                     pageInfo {{ hasNextPage }} nodes {{ name target {{ oid }} \
                     associatedPullRequests(states: [OPEN], first: 2) {{ pageInfo {{ hasNextPage }} \
                     nodes {{ number headRefOid updatedAt }} }} }} }} \
                     issues(states: [OPEN], filterBy: $a, first: 100) {{ \
                     pageInfo {{ hasNextPage }} nodes {{ number updatedAt }} }}"
                )
            }
            None => {
                "nameWithOwner config: object(expression: \"HEAD:patchula.pkl\") { oid }".to_owned()
            }
        };
        fields.push(format!(
            "{}: repository(owner: $o{index}, name: $n{index}) {{ {selection} }}",
            alias(index)
        ));
    }
    if let Some((_, actor)) = observed {
        declarations.push("$a: IssueFilters".to_owned());
        variables.insert("a".into(), json!({"createdBy": actor}));
    }
    let query = format!(
        "query Probe({}) {{ rateLimit {{ cost remaining limit resetAt }} {} }}",
        declarations.join(", "),
        fields.join(" ")
    );
    let mut data: Map<String, Value> = client.graphql(&query, Value::Object(variables)).await?;
    let rate = data.remove("rateLimit").unwrap_or(Value::Null);
    let limit = (|| {
        let reset = DateTime::parse_from_rfc3339(rate["resetAt"].as_str()?).ok()?;
        Some((
            rate["remaining"].as_i64()?,
            rate["limit"].as_i64()?,
            reset.timestamp_millis(),
        ))
    })();
    let mut repositories = Map::new();
    for (index, _) in rows.iter().enumerate() {
        if let Some(value) = data.remove(&alias(index)) {
            repositories.insert(alias(index), value);
        }
    }
    Ok(Answer {
        repositories,
        cost: rate["cost"].as_i64().unwrap_or(0),
        limit,
    })
}

/// The alias's repository in `answer`, if it is the one the row names.
fn answered<'a>(row: &Row, answer: &'a Answer, index: usize) -> Option<&'a Value> {
    answer.repositories.get(&alias(index)).filter(|repo| {
        repo["nameWithOwner"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(&row.repo))
    })
}

/// A configured repository's probe against its observation.
fn compare_configured(
    row: &Row,
    observation: &Observation,
    answer: &Answer,
    index: usize,
) -> Probed {
    let Some(repo) = answered(row, answer, index) else {
        return Probed::Failed;
    };
    let branch = repo["defaultBranchRef"]["name"].as_str().map(str::to_owned);
    let head = repo["defaultBranchRef"]["target"]["oid"]
        .as_str()
        .map(str::to_owned);
    if branch != observation.branch || head != observation.head {
        return Probed::Different(Difference::Head);
    }
    let refs = &repo["refs"];
    if refs["pageInfo"]["hasNextPage"].as_bool() != Some(false) {
        return Probed::Different(Difference::Refs);
    }
    let scope = RefScope::of(&observation.prefix);
    // A connection whose `nodes` is missing or null was not read: never
    // read it as empty.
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
        return Probed::Failed;
    }
    let mut seen = Vec::new();
    for node in refs["nodes"].as_array().into_iter().flatten() {
        let Some(name) = node["name"].as_str() else {
            return Probed::Failed;
        };
        // Names come relative to `refPrefix`; a search may return names
        // the prefix does not start, which the prefix decides.
        let name = format!("{}{name}", scope.base);
        if !name.starts_with(&observation.prefix) {
            continue;
        }
        let pulls = &node["associatedPullRequests"];
        let Some(more) = pulls["pageInfo"]["hasNextPage"].as_bool() else {
            return Probed::Failed;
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
    if issues["pageInfo"]["hasNextPage"].as_bool() != Some(false) {
        return Probed::Different(Difference::Dashboard);
    }
    let probed = Observation {
        prefix: observation.prefix.clone(),
        branch,
        head,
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
    .sorted();
    if probed
        .refs
        .iter()
        .map(|r| (&r.name, &r.oid))
        .ne(observation.refs.iter().map(|r| (&r.name, &r.oid)))
    {
        return Probed::Different(Difference::Refs);
    }
    if probed.refs != observation.refs {
        return Probed::Different(Difference::Pulls);
    }
    if probed.issues != observation.issues {
        return Probed::Different(Difference::Dashboard);
    }
    Probed::Same
}

/// How the probe asks for the branches under a prefix: `refPrefix` takes
/// whole directories, so a prefix ending in `/` is asked for exactly; any
/// other is its directory plus a search for the rest, filtered after.
struct RefScope {
    /// `refs/heads/` relative, empty or ending in `/`.
    base: String,
    query: Option<String>,
}
impl RefScope {
    fn of(prefix: &str) -> Self {
        let cut = prefix.rfind('/').map_or(0, |at| at + 1);
        let (base, rest) = prefix.split_at(cut);
        Self {
            base: base.to_owned(),
            query: (!rest.is_empty()).then(|| rest.to_owned()),
        }
    }
}

/// A repository without a config: different once one appears.
fn compare_unconfigured(row: &Row, answer: &Answer, index: usize) -> Probed {
    let Some(repo) = answered(row, answer, index) else {
        return Probed::Failed;
    };
    if repo["config"].is_null() {
        Probed::Same
    } else {
        Probed::Different(Difference::Config)
    }
}

/// The server's wall clock.
fn now() -> DateTime<Utc> {
    patchula_cache::clock::now().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A branch with more open pull requests than the page of two holds is
    /// recorded the same way by a run and by the probe: unchanged, it
    /// matches; a change on its first page still differs.
    #[test]
    fn a_branch_with_many_pull_requests_compares_like_for_like() {
        let row = Row {
            installation: 1,
            repo: "owner/repo".into(),
            ..Row::default()
        };
        let observation = Observation {
            prefix: "patchula/".into(),
            branch: Some("main".into()),
            head: Some("h".into()),
            refs: vec![ObservedRef {
                name: "patchula/a".into(),
                oid: Some("t".into()),
                pulls: vec![
                    (1, "t".into(), Some("u1".into())),
                    (2, "t".into(), Some("u2".into())),
                ],
                more: true,
            }],
            issues: vec![],
        };
        let answer = |updated: &str| Answer {
            repositories: Map::from_iter([(
                alias(0),
                json!({"nameWithOwner":"owner/repo",
                    "defaultBranchRef":{"name":"main","target":{"oid":"h"}},
                    "refs":{"pageInfo":{"hasNextPage":false},"nodes":[{"name":"a","target":{"oid":"t"},
                        "associatedPullRequests":{"pageInfo":{"hasNextPage":true},"nodes":[
                            {"number":1,"headRefOid":"t","updatedAt":"u1"},
                            {"number":2,"headRefOid":"t","updatedAt":updated}]}}]},
                    "issues":{"pageInfo":{"hasNextPage":false},"nodes":[]}}),
            )]),
            cost: 1,
            limit: None,
        };
        assert_eq!(
            compare_configured(&row, &observation, &answer("u2"), 0),
            Probed::Same
        );
        assert_eq!(
            compare_configured(&row, &observation, &answer("u3"), 0),
            Probed::Different(Difference::Pulls)
        );
    }
}
