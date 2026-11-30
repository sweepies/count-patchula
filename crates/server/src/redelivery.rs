//! Asks GitHub to redeliver webhook deliveries that never got a 2xx and
//! whose newest attempt got no answer, a 5xx, or a 408 or 429.
//!
//! GitHub does not redeliver a failed delivery on its own, so a delivery
//! the server answered 503, or one sent while it was down, would otherwise
//! wait for the repository's next sweep. Whether a delivery failed comes
//! from GitHub's record of its attempts, never from the server's own.
use patchula_cache::{Cache, State};
use patchula_github::app::{App, HookDelivery};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;

/// How often a pass runs after the one at start.
pub(crate) const INTERVAL: Duration = Duration::from_secs(600);
/// How far before the cursor each pass reads again, in seconds: an attempt
/// is listed once it has finished, so one made just before the last pass's
/// newest entry can appear after that pass read the listing.
const OVERLAP: i64 = 300;
/// The most listing pages a pass reads, 100 attempts each.
const PAGES: usize = 1000;

/// The newest attempt time, in Unix seconds, that the last pass read up to.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
struct Cursor {
    delivered_at: i64,
}
#[derive(Serialize)]
struct CursorScope {
    app: u64,
}
impl State for Cursor {
    const NAMESPACE: &'static str = "webhook-delivery-cursor";
    const VERSION: u32 = 1;
    type Scope = CursorScope;
}

/// What one pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Pass {
    /// Attempts the listing returned.
    pub read: usize,
    /// Deliveries GitHub was asked to send again.
    pub redelivered: usize,
    /// Redelivery requests GitHub refused; the next pass asks again.
    pub refused: usize,
    /// Whether the page cap ended the listing: older attempts were left
    /// to the sweep.
    pub truncated: bool,
    /// Whether GitHub refused a request as over its rate limit, which ended
    /// the pass: the next pass resumes where it stopped.
    pub limited: bool,
}

pub(crate) struct Redelivery {
    app: Arc<App>,
    cache: Cache,
    /// Each delivery this process asked GitHub to redeliver, with the
    /// newest attempt id it knew then: until a newer attempt appears, the
    /// redelivery has not been made yet, and asking again would send it
    /// twice.
    asked: HashMap<String, u64>,
    /// The most listing pages a pass reads.
    pages: usize,
}
impl Redelivery {
    pub(crate) fn new(app: Arc<App>, cache: Cache) -> Self {
        Self {
            app,
            cache,
            asked: HashMap::new(),
            pages: PAGES,
        }
    }

    /// Reads the deliveries since the cursor and asks GitHub to redeliver
    /// each whose attempts all failed, the newest retryably
    /// ([`HookDelivery::retryable`]). A rate-limit refusal ends the pass.
    pub(crate) async fn pass(&mut self) -> Result<Pass, crate::runtime::Error> {
        use crate::runtime::Error;
        let scope = CursorScope { app: self.app.id() };
        let cursor = self
            .cache
            .state::<Cursor>(&scope)
            .await
            .map_err(Error::cause("cannot read the webhook delivery cursor"))?;
        let listing = self
            .app
            .hook_deliveries(
                cursor.as_ref().map(|c| c.delivered_at - OVERLAP),
                self.pages,
            )
            .await
            .map_err(Error::cause("cannot list webhook deliveries"))?;
        if listing.truncated {
            tracing::warn!(target: "patchula_server", pages = self.pages,
                "webhook delivery listing truncated at the page cap; older deliveries are left to the sweep");
        }
        let attempts = listing.attempts;
        let mut deliveries: BTreeMap<&str, Vec<&HookDelivery>> = BTreeMap::new();
        for attempt in &attempts {
            deliveries.entry(&attempt.guid).or_default().push(attempt);
        }
        // A delivery read no more is past the window: forget it.
        self.asked
            .retain(|guid, _| deliveries.contains_key(guid.as_str()));
        let mut pass = Pass {
            read: attempts.len(),
            truncated: listing.truncated,
            ..Pass::default()
        };
        // The oldest attempt a refused request names, or after a rate-limit
        // refusal the oldest one left unasked: the cursor stays at or
        // before it, so the next pass reads it again.
        let mut hold: Option<i64> = None;
        let mut held = |at: i64| hold = Some(hold.map_or(at, |hold: i64| hold.min(at)));
        let mut deliveries = deliveries.into_iter();
        while let Some((guid, tries)) = deliveries.next() {
            if tries.iter().any(|attempt| attempt.succeeded()) {
                self.asked.remove(guid);
                continue;
            }
            let newest = newest(&tries);
            if !newest.retryable() {
                self.asked.remove(guid);
                continue;
            }
            if self
                .asked
                .get(guid)
                .is_some_and(|known| newest.id <= *known)
            {
                continue;
            }
            match self.app.redeliver(newest.id).await {
                Ok(()) => {
                    self.asked.insert(guid.to_owned(), newest.id);
                    pass.redelivered += 1;
                }
                Err(patchula_github::Error::RateLimit) => {
                    tracing::warn!(target: "patchula_server", delivery_id = guid,
                        "GitHub rate-limited redelivery requests; the next pass resumes");
                    held(newest.delivered_at);
                    for (_, tries) in deliveries.by_ref() {
                        held(self::newest(&tries).delivered_at);
                    }
                    pass.refused += 1;
                    pass.limited = true;
                }
                Err(error) => {
                    tracing::warn!(target: "patchula_server", %error, delivery_id = guid, "redelivery request failed; the next pass asks again");
                    held(newest.delivered_at);
                    pass.refused += 1;
                }
            }
        }
        let newest = attempts.iter().map(|attempt| attempt.delivered_at).max();
        let next = match (newest, hold) {
            (Some(newest), Some(hold)) => Some(newest.min(hold)),
            (newest, None) => newest,
            (None, Some(hold)) => Some(hold),
        };
        if let Some(delivered_at) = next
            && cursor.as_ref().map(|c| c.delivered_at) != Some(delivered_at)
        {
            self.cache
                .set_state(&scope, &Cursor { delivered_at })
                .await
                .map_err(Error::cause("cannot store the webhook delivery cursor"))?;
        }
        Ok(pass)
    }
}

/// A delivery's newest attempt, the one a redelivery request names.
fn newest<'a>(tries: &[&'a HookDelivery]) -> &'a HookDelivery {
    tries
        .iter()
        .max_by_key(|attempt| attempt.id)
        .expect("a delivery has an attempt")
}

/// Runs a pass at start and then every [`INTERVAL`] until `stop`. A failed
/// pass is logged and the next one tries again; nothing here stops the
/// server or waits on webhook handling.
pub(crate) async fn run(mut redelivery: Redelivery, mut stop: watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            break;
        }
        match redelivery.pass().await {
            Ok(pass) if pass.redelivered > 0 || pass.refused > 0 => {
                tracing::info!(target: "patchula_server", read = pass.read, redelivered = pass.redelivered, refused = pass.refused, limited = pass.limited, "asked GitHub to redeliver failed webhook deliveries");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(target: "patchula_server", %error, "webhook redelivery pass failed; the next pass tries again");
            }
        }
        tokio::select! { _ = tokio::time::sleep(INTERVAL) => {}, _ = stop.changed() => {} }
    }
}

#[cfg(test)]
mod tests;
