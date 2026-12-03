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
#[cfg(test)]
use patchula_update::observe::ObservedRef;
use patchula_update::observe::{self, Observation, Read, RefScope};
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
                    // The last run could not read everything, or what it
                    // wrote: a run reads what it left.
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
                // Under an exact prefix, one more than the branches it saw:
                // a new one shows as a node or a next page, and nothing pays
                // for a hundred. A prefix that is not a directory is matched
                // by a search that may return others, so it reads a page.
                let first = if RefScope::of(&observation.prefix).query.is_some() {
                    100
                } else {
                    observation.refs.len() + 1
                };
                let selection = observe::selection(index, &observation.prefix, first);
                variables.extend(selection.variables);
                declarations.push(selection.declarations);
                selection.fields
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
    let branch = repo["defaultBranchRef"]["name"].as_str();
    let head = repo["defaultBranchRef"]["target"]["oid"].as_str();
    if branch != observation.branch.as_deref() || head != observation.head.as_deref() {
        return Probed::Different(Difference::Head);
    }
    let probed = match observe::read(repo, &observation.prefix) {
        Read::Observed(probed) => probed,
        Read::MoreRefs => return Probed::Different(Difference::Refs),
        Read::MoreIssues => return Probed::Different(Difference::Dashboard),
        Read::Unreadable => return Probed::Failed,
    };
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
