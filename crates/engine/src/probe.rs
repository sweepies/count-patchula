//! The sweep's lost-webhook probe: batched GraphQL that reads, for each
//! repository of a sweep batch, what its last run left on GitHub — the
//! default branch's head, the Count's branches with their open pull
//! requests, his open issues, each with `updatedAt` — or, for a repository
//! without a config, whether `patchula.pkl` appeared. Owner, name, branch
//! prefix and login go in as variables, never into the query text. See
//! `internals/scheduler.md`.
use super::*;
use patchula_update::observe::{self, Compared, Read, RefScope};
use serde_json::{Map, Value, json};

/// Repositories per query: a sweep batch is `server.batchSize` (32 by
/// default), so a batch is one query.
const PER_QUERY: usize = 50;

/// One repository the probe reads, and what it is compared with.
pub(super) struct Row<'a> {
    pub(super) repo: &'a str,
    pub(super) ask: Ask<'a>,
}
pub(super) enum Ask<'a> {
    /// Its last run found no config: whether one appeared.
    Config,
    /// Its last run's observation.
    Observed(&'a sweep::Observed),
    /// Its last run left no observation: the default branch and head its
    /// answer belongs to.
    Head { branch: &'a str, commit: &'a str },
}

/// What the probe found for one row.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Probed {
    /// As the last run left it.
    Same,
    /// Only what the last run wrote differs: this is the observation now.
    Adopt(observe::Observation),
    /// Something else differs, named for the verdict: the repository runs.
    Different(&'static str),
    /// Pull requests the Count merges once green went green on these
    /// heads: the repository runs.
    Passed(Vec<(i64, String)>),
    /// The answer for it could not be read.
    Failed,
    /// Not asked: the GraphQL budget is under half until it resets.
    Unprobed,
}

/// One query's answer: each alias's repository, and its rate-limit report.
struct Answer {
    repositories: Map<String, Value>,
    /// `(remaining, limit, reset)`, the reset in Unix milliseconds.
    limit: Option<(i64, i64, i64)>,
}

/// How one configured row is asked: the branches the selection asks for,
/// and whether that is a whole page, after which a further page is
/// expected rather than a difference.
fn shape(observed: &sweep::Observed) -> (usize, bool) {
    let prefix = &observed.observation.prefix;
    // Under an exact prefix, one more than the branches the run left: a
    // new one shows as a node or a next page, and nothing pays for a
    // hundred. A prefix that is not a directory is matched by a search
    // that may return others, so it reads a page.
    let first = if RefScope::of(prefix).query.is_some() {
        observe::PAGE
    } else {
        (observed.expected_refs() + 1).min(observe::PAGE)
    };
    (first, first == observe::PAGE)
}

impl Engine {
    /// Probes `rows` in batched queries, in order. Once an answer reports
    /// the GraphQL budget under half, the rest of this sweep's rows, and
    /// every sweep's until the budget resets, go unprobed.
    pub(super) async fn probe(&self, rows: &[Row<'_>], now_ms: i64) -> Vec<Probed> {
        let mut probed = Vec::with_capacity(rows.len());
        for batch in rows.chunks(PER_QUERY) {
            let resume = self.probe_resume.load(Ordering::Relaxed);
            if now_ms < resume {
                probed.extend(batch.iter().map(|_| Probed::Unprobed));
                continue;
            }
            match patchula_http::site::scope("probe", self.probe_query(batch)).await {
                Ok(answer) => {
                    for (index, row) in batch.iter().enumerate() {
                        probed.push(compare(row, &answer, index));
                    }
                    if let Some((remaining, limit, reset)) = answer.limit
                        && remaining * 2 < limit
                    {
                        tracing::info!(target: "patchula_engine", remaining, limit,
                            "probe yields to runs until the GraphQL budget resets");
                        self.probe_resume.store(reset, Ordering::Relaxed);
                    }
                }
                Err(error) => {
                    tracing::warn!(target: "patchula_engine", %error, "probe query failed");
                    probed.extend(batch.iter().map(|_| Probed::Failed));
                }
            }
        }
        probed
    }

    async fn probe_query(
        &self,
        rows: &[Row<'_>],
    ) -> std::result::Result<Answer, patchula_github::Error> {
        let mut declarations = Vec::new();
        let mut fields = Vec::new();
        let mut variables = Map::new();
        for (index, row) in rows.iter().enumerate() {
            let (owner, name) = row.repo.split_once('/').unwrap_or((row.repo, ""));
            variables.insert(format!("o{index}"), json!(owner));
            variables.insert(format!("n{index}"), json!(name));
            declarations.push(format!("$o{index}: String!, $n{index}: String!"));
            let selection = match &row.ask {
                Ask::Observed(observed) => {
                    let (first, _) = shape(observed);
                    let selection = observe::selection(
                        index,
                        &observed.observation.prefix,
                        first,
                        &observed.actor,
                        !observed.awaiting.is_empty(),
                    );
                    variables.extend(selection.variables);
                    declarations.push(selection.declarations);
                    selection.fields
                }
                Ask::Config => format!(
                    "nameWithOwner config: object(expression: \"HEAD:{}\") {{ oid }}",
                    patchula_config::CONFIG_PATH
                ),
                Ask::Head { .. } => "nameWithOwner defaultBranchRef { name target { oid } }".into(),
            };
            fields.push(format!(
                "r{index}: repository(owner: $o{index}, name: $n{index}) {{ {selection} }}"
            ));
        }
        let query = format!(
            "query Probe({}) {{ rateLimit {{ remaining limit resetAt }} {} }}",
            declarations.join(", "),
            fields.join(" ")
        );
        let mut data: Map<String, Value> = self
            .github
            .graphql(&query, Value::Object(variables))
            .await?;
        let rate = data.remove("rateLimit").unwrap_or(Value::Null);
        let limit = (|| {
            let reset = chrono::DateTime::parse_from_rfc3339(rate["resetAt"].as_str()?).ok()?;
            Some((
                rate["remaining"].as_i64()?,
                rate["limit"].as_i64()?,
                reset.timestamp_millis(),
            ))
        })();
        Ok(Answer {
            repositories: data,
            limit,
        })
    }
}

/// Row `index`'s answer against what its last run left.
fn compare(row: &Row<'_>, answer: &Answer, index: usize) -> Probed {
    // The alias's repository, if it is the one the row names.
    let Some(repo) = answer
        .repositories
        .get(&format!("r{index}"))
        .filter(|repo| {
            repo["nameWithOwner"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(row.repo))
        })
    else {
        return Probed::Failed;
    };
    let observed = match row.ask {
        Ask::Observed(observed) => observed,
        Ask::Config if repo["config"].is_null() => return Probed::Same,
        Ask::Config => return Probed::Different("probe-config"),
        Ask::Head { branch, commit } => {
            let head = &repo["defaultBranchRef"];
            return if head["name"].as_str() == Some(branch)
                && head["target"]["oid"].as_str() == Some(commit)
            {
                Probed::Same
            } else {
                Probed::Different("probe-head")
            };
        }
    };
    let (_, capped) = shape(observed);
    let (probed, refs_read) = match observe::read(repo, &observed.observation.prefix, capped) {
        Read::Observed(probed, refs_read) => (probed, refs_read),
        Read::MoreRefs => return Probed::Different("probe-refs"),
        Read::MoreIssues => return Probed::Different("probe-dashboard"),
        Read::Unreadable => return Probed::Failed,
    };
    let compared = observe::compare(
        &observed.observation,
        observed.wrote.as_ref(),
        &probed,
        refs_read,
    );
    // A check run finishing changes nothing else the probe reads: a pull
    // request the Count merges once green is compared on its head's
    // rollup, once per head it passed on.
    let passed: Vec<(i64, String)> = observe::checks(repo)
        .into_iter()
        .filter(|(number, (head, state))| {
            observed.awaiting.contains(number)
                && state.as_deref() == Some("SUCCESS")
                && observed.passed.get(number) != Some(head)
        })
        .map(|(number, (head, _))| (number, head))
        .collect();
    match compared {
        Compared::Different(_) => {}
        _ if !passed.is_empty() => return Probed::Passed(passed),
        _ => {}
    }
    match compared {
        Compared::Same => Probed::Same,
        Compared::Adopt(observation) => Probed::Adopt(observation),
        Compared::Different(difference) => Probed::Different(match difference {
            observe::Difference::Head => "probe-head",
            observe::Difference::Refs => "probe-refs",
            observe::Difference::Pulls => "probe-pulls",
            observe::Difference::Dashboard => "probe-dashboard",
        }),
    }
}
