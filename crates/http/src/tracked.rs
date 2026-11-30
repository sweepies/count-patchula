//! What work sent. What a request carrying an operator entry's credentials
//! or an account's token finds may be private, so the work that made it
//! records that, wherever in the work the request was made and whether its
//! answer came from the cache, whose entries are kept apart by the
//! credentials that fetched them. The work also records every URL it asked
//! for, so a caller can tell whether what it found is public: read with no
//! credential, from URLs no operator entry covers.
use std::{cell::RefCell, collections::BTreeSet, future::Future};

tokio::task_local! {
    static SENT: RefCell<Sent>;
}

/// What a piece of work sent, as [`tracked`] reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sent {
    /// A request carried an operator entry's credentials or a registry
    /// account's token.
    pub credentials: bool,
    /// Every URL the work asked for, as asked: before an operator mirror
    /// stood in, whether the answer came from the network or the cache.
    pub urls: BTreeSet<String>,
}
impl Sent {
    fn merge(&mut self, other: &Sent) {
        self.credentials |= other.credentials;
        self.urls.extend(other.urls.iter().cloned());
    }
}

/// Run `work`, telling what its requests sent. A `tracked` inside another
/// passes what it saw on to the outer one.
pub async fn tracked<F: Future>(work: F) -> (F::Output, Sent) {
    let (output, sent) = SENT
        .scope(RefCell::new(Sent::default()), async {
            let output = work.await;
            (output, SENT.with(|sent| sent.take()))
        })
        .await;
    record(&sent);
    (output, sent)
}

/// Record everything `sent` holds as the current work's.
pub(crate) fn record(sent: &Sent) {
    let _ = SENT.try_with(|current| current.borrow_mut().merge(sent));
}

/// Record that the current work sent credentials.
pub(crate) fn sent() {
    let _ = SENT.try_with(|current| current.borrow_mut().credentials = true);
}

/// Record that the current work asked for `url`.
pub(crate) fn requested(url: &str) {
    let _ = SENT.try_with(|current| current.borrow_mut().urls.insert(url.to_owned()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn work_records_what_it_and_inner_work_sent() {
        let (_, plain) = tracked(async {}).await;
        assert_eq!(plain, Sent::default());
        let (_, outer) = tracked(async {
            requested("https://a.example/");
            let (_, inner) = tracked(async {
                sent();
                requested("https://b.example/");
            })
            .await;
            assert!(inner.credentials);
            assert_eq!(inner.urls.len(), 1);
        })
        .await;
        assert!(outer.credentials);
        assert_eq!(
            outer.urls,
            BTreeSet::from(["https://a.example/".into(), "https://b.example/".into()])
        );
        // Outside any work, recording does nothing.
        sent();
        requested("https://c.example/");
    }
}
