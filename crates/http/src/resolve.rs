//! Name resolution shared between concurrent connection attempts.
//!
//! reqwest's default resolver runs one `getaddrinfo` on Tokio's blocking pool
//! for every connection attempt. A burst of requests to a host with no open
//! connection opens one connection per request, so a burst of 64 runs 64
//! lookups of the same name at once, and the blocking pool starts a thread for
//! each one. Here, concurrent lookups of one name share a single `getaddrinfo`.
//! Nothing is kept once it answers: the next connection attempt after that
//! resolves the name again, exactly as reqwest's resolver would.

use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use std::{
    collections::HashMap,
    io,
    net::{SocketAddr, ToSocketAddrs},
    sync::{Arc, Mutex},
};

type Lookup = Shared<BoxFuture<'static, Result<Arc<[SocketAddr]>, Arc<io::Error>>>>;

/// Lookups in flight by host name.
#[derive(Default)]
pub(crate) struct Resolver {
    pending: Arc<Mutex<HashMap<String, Lookup>>>,
}

impl reqwest::dns::Resolve for Resolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let lookup = {
            let mut pending = self.pending.lock().expect("pending lookups");
            match pending.get(name.as_str()) {
                Some(lookup) => lookup.clone(),
                None => {
                    let host = name.as_str().to_owned();
                    let lookup = self.start(host.clone());
                    pending.insert(host, lookup.clone());
                    lookup
                }
            }
        };
        Box::pin(async move {
            let addresses = lookup
                .await
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
            let each = (0..addresses.len()).map(move |index| addresses[index]);
            Ok(Box::new(each) as reqwest::dns::Addrs)
        })
    }
}

impl Resolver {
    /// Starts the lookup now, so it runs and leaves `pending` even when every
    /// connection attempt waiting on it is cancelled first. The caller holds
    /// `pending`'s lock until it has inserted the lookup, so the removal
    /// below always finds the entry this call made.
    fn start(&self, host: String) -> Lookup {
        let pending = self.pending.clone();
        let task = tokio::task::spawn_blocking(move || {
            let addresses = (host.as_str(), 0)
                .to_socket_addrs()
                .map(Iterator::collect::<Arc<[SocketAddr]>>);
            pending.lock().expect("pending lookups").remove(&host);
            addresses
        });
        async move {
            match task.await {
                Ok(addresses) => addresses.map_err(Arc::new),
                Err(error) => Err(Arc::new(io::Error::other(error))),
            }
        }
        .boxed()
        .shared()
    }
}

#[cfg(test)]
mod tests {
    use super::Resolver;
    use reqwest::dns::{Name, Resolve};
    use std::str::FromStr;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_lookups_answer_every_caller_and_none_is_kept() {
        let resolver = Resolver::default();
        let lookups: Vec<_> = (0..16)
            .map(|_| resolver.resolve(Name::from_str("localhost").unwrap()))
            .collect();
        for lookup in futures_util::future::join_all(lookups).await {
            let addresses: Vec<_> = lookup.unwrap().collect();
            assert!(addresses.iter().all(|address| address.ip().is_loopback()));
            assert!(!addresses.is_empty());
        }
        assert!(resolver.pending.lock().unwrap().is_empty());
    }
}
