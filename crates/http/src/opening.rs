//! One connection to an origin when a burst of requests reaches it.
//!
//! reqwest negotiates the protocol through ALPN, and hyper-util's pool only
//! shares a connection attempt when it knows in advance that the origin
//! speaks HTTP/2. So a burst of requests to an origin with no open connection
//! dials once per request: 64 TCP and TLS handshakes to one registry in the
//! same millisecond, all but one thrown away once the first negotiates h2.
//!
//! [`Gate`] is a connector layer that briefly holds the other attempts to an
//! origin while its first attempt connects. The requests behind the held
//! attempts are still waiting on hyper-util's pool. When the first attempt
//! negotiates h2, the pool hands that connection to every one of them, and
//! hyper-util moves each held attempt to a task of its own to finish in the
//! background. A held attempt checks on every poll whether it still runs
//! inside its exchange (see [`scope`]); once it does not, nobody needs it,
//! and it ends without dialing.
//!
//! Holding only ever delays a dial; it never replaces one:
//!
//! - A held attempt dials once the first attempt fails or negotiates
//!   HTTP/1.1, once [`Timing::grace`] has passed since it negotiated h2 and
//!   the pool still has not served the request (the connection died, say),
//!   and in any case after [`Timing::hold`]. Both are far below the connect
//!   timeout, which reqwest applies around this layer, so a released attempt
//!   still has most of it to dial.
//! - What the layer remembers per origin is advice for new attempts, and
//!   every entry expires on its own: the first attempt after `hold`, an h2
//!   connection after `grace`, an HTTP/1.1 answer after
//!   [`Timing::reprobe`]. No held attempt waits on an entry, and none needs
//!   an exchange to clear it, so a stale or overwritten entry costs at most
//!   an extra dial or one short hold.

use futures_util::future::BoxFuture;
use hyper_util::client::legacy::connect::Connection;
use reqwest::Url;
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// How long attempts are held and origins remembered.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
    /// The longest an attempt is held.
    pub(crate) hold: Duration,
    /// How long after the first attempt negotiates h2 an attempt is held for
    /// the pool to serve its request.
    pub(crate) grace: Duration,
    /// How long an origin that negotiated HTTP/1.1 is not held, before the
    /// next attempt probes it again.
    pub(crate) reprobe: Duration,
}

impl Timing {
    pub(crate) const DEFAULT: Self = Self {
        hold: Duration::from_secs(2),
        grace: Duration::from_millis(500),
        reprobe: Duration::from_secs(300),
    };
}

tokio::task_local! {
    /// The origin of the exchange whose connection attempts run in this task.
    static ORIGIN: String;
}

/// Run `exchange` with `url`'s origin visible to the connector, which
/// hyper-util calls from the task of the request it connects for. Only HTTPS
/// negotiates the protocol, so other schemes are never held.
pub(crate) async fn scope<T>(url: &Url, exchange: impl Future<Output = T>) -> T {
    let origin = (url.scheme() == "https")
        .then(|| {
            Some(format!(
                "{}:{}",
                url.host_str()?,
                url.port_or_known_default()?
            ))
        })
        .flatten();
    match origin {
        Some(origin) => ORIGIN.scope(origin, exchange).await,
        None => exchange.await,
    }
}

/// How a first attempt ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    H2,
    /// HTTP/1.1, or no connection at all: the held attempts dial.
    Other,
}

enum Phase {
    /// The first attempt is connecting; its outcome arrives here.
    Connecting(watch::Receiver<Option<Outcome>>),
    /// The first attempt negotiated h2, and the pool may not have it yet.
    H2,
    /// The origin negotiated HTTP/1.1; attempts go straight through.
    Http1,
}

struct Entry {
    phase: Phase,
    /// The entry means nothing after this.
    until: Instant,
}

/// What the gate remembers per origin.
pub(crate) struct Openings {
    origins: Mutex<HashMap<String, Entry>>,
    timing: Timing,
}

impl Openings {
    pub(crate) fn new(timing: Timing) -> Self {
        Self {
            origins: Mutex::default(),
            timing,
        }
    }

    /// Whether an attempt to `origin` goes first, is held, or goes straight
    /// through.
    fn enter(self: &Arc<Self>, origin: String) -> Attempt {
        let now = Instant::now();
        let mut origins = self.origins.lock().expect("openings");
        match origins.get(&origin).filter(|entry| now < entry.until) {
            Some(Entry {
                phase: Phase::Http1,
                ..
            }) => Attempt::Through,
            Some(Entry {
                phase: Phase::Connecting(outcome),
                until,
            }) => Attempt::Held {
                outcome: Some(outcome.clone()),
                deadline: *until,
            },
            Some(Entry {
                phase: Phase::H2,
                until,
            }) => Attempt::Held {
                outcome: None,
                deadline: *until,
            },
            None => {
                let (sender, outcome) = watch::channel(None);
                origins.insert(
                    origin.clone(),
                    Entry {
                        phase: Phase::Connecting(outcome.clone()),
                        until: now + self.timing.hold,
                    },
                );
                Attempt::First(First {
                    openings: self.clone(),
                    origin,
                    sender,
                    outcome,
                    finished: false,
                })
            }
        }
    }
}

enum Attempt {
    Through,
    First(First),
    /// Held until `deadline` at the latest, or `grace` after `outcome` says
    /// h2.
    Held {
        outcome: Option<watch::Receiver<Option<Outcome>>>,
        deadline: Instant,
    },
}

/// The first attempt to an origin. Dropped unfinished, it counts as failed.
struct First {
    openings: Arc<Openings>,
    origin: String,
    sender: watch::Sender<Option<Outcome>>,
    /// Its own entry's receiver, to tell that entry from a later one.
    outcome: watch::Receiver<Option<Outcome>>,
    finished: bool,
}

impl First {
    /// It connected over h2 or not, or failed (`None`).
    fn finish(&mut self, h2: Option<bool>) {
        self.finished = true;
        let now = Instant::now();
        let timing = self.openings.timing;
        let mut origins = self.openings.origins.lock().expect("openings");
        let (phase, until) = match h2 {
            Some(true) => (Phase::H2, now + timing.grace),
            Some(false) => (Phase::Http1, now + timing.reprobe),
            None => {
                // Forget the origin, unless a later first attempt took over.
                if origins.get(&self.origin).is_some_and(|entry| {
                    matches!(&entry.phase, Phase::Connecting(outcome) if outcome.same_channel(&self.outcome))
                }) {
                    origins.remove(&self.origin);
                }
                self.sender.send_replace(Some(Outcome::Other));
                return;
            }
        };
        origins.insert(self.origin.clone(), Entry { phase, until });
        self.sender.send_replace(Some(if h2 == Some(true) {
            Outcome::H2
        } else {
            Outcome::Other
        }));
    }
}

impl Drop for First {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(None);
        }
    }
}

/// Wait until a held attempt should dial: `deadline` at the latest, at once
/// when the first attempt ends other than in h2, `grace` after it ends in h2.
async fn released(
    outcome: Option<watch::Receiver<Option<Outcome>>>,
    deadline: Instant,
    grace: Duration,
) {
    let Some(mut outcome) = outcome else {
        return tokio::time::sleep_until(deadline).await;
    };
    let h2 = tokio::select! {
        () = tokio::time::sleep_until(deadline) => return,
        ended = outcome.wait_for(Option::is_some) => {
            matches!(ended.as_deref(), Ok(Some(Outcome::H2)))
        }
    };
    if h2 {
        tokio::time::sleep_until(deadline.min(Instant::now() + grace)).await;
    }
}

/// The connector layer; see the module documentation.
#[derive(Clone)]
pub(crate) struct Gate(pub(crate) Arc<Openings>);

impl<S> tower_layer::Layer<S> for Gate {
    type Service = Gated<S>;
    fn layer(&self, inner: S) -> Gated<S> {
        Gated {
            inner,
            openings: self.0.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Gated<S> {
    inner: S,
    openings: Arc<Openings>,
}

/// A held attempt whose request no longer waits on it.
#[derive(Debug, thiserror::Error)]
#[error("connection attempt no longer needed")]
struct Abandoned;

impl<S, R> tower_service::Service<R> for Gated<S>
where
    S: tower_service::Service<R, Error = BoxError> + Clone + Send + 'static,
    S::Response: Connection + Send,
    S::Future: Send,
    R: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<S::Response, BoxError>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: R) -> Self::Future {
        // `inner` is ready; the clone left behind is polled ready next time.
        let ready = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, ready);
        let attempt = ORIGIN
            .try_with(Clone::clone)
            .map_or(Attempt::Through, |origin| self.openings.enter(origin));
        let grace = self.openings.timing.grace;
        Box::pin(async move {
            match attempt {
                Attempt::Through => inner.call(request).await,
                Attempt::First(mut first) => {
                    let connection = inner.call(request).await?;
                    first.finish(Some(connection.connected().is_negotiated_h2()));
                    Ok(connection)
                }
                Attempt::Held { outcome, deadline } => {
                    let mut release = std::pin::pin!(released(outcome, deadline, grace));
                    let needed = futures_util::future::poll_fn(|context| {
                        // hyper-util finishes an attempt it no longer needs in
                        // a task of its own, outside the exchange.
                        if ORIGIN.try_with(|_| ()).is_err() {
                            return Poll::Ready(false);
                        }
                        release.as_mut().poll(context).map(|()| true)
                    })
                    .await;
                    if !needed {
                        return Err(Abandoned.into());
                    }
                    futures_util::future::poll_fn(|context| inner.poll_ready(context)).await?;
                    inner.call(request).await
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{BoxError, Gate, ORIGIN, Openings, Timing};
    use futures_util::FutureExt;
    use hyper_util::client::legacy::connect::{Connected, Connection};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;
    use tokio::{sync::watch, task::JoinHandle, time::Instant};
    use tower_layer::Layer;
    use tower_service::Service;

    const TIMING: Timing = Timing {
        hold: Duration::from_secs(2),
        grace: Duration::from_millis(500),
        reprobe: Duration::from_secs(300),
    };

    #[derive(Clone, Copy)]
    enum Outcome {
        H2,
        Http1,
        Fail,
    }

    struct Conn(bool);
    impl Connection for Conn {
        fn connected(&self) -> Connected {
            if self.0 {
                Connected::new().negotiated_h2()
            } else {
                Connected::new()
            }
        }
    }

    /// An inner connector that counts dials and finishes each once the test
    /// says how.
    #[derive(Clone)]
    struct Dialer {
        dials: Arc<AtomicUsize>,
        outcome: watch::Receiver<Option<Outcome>>,
    }
    impl Service<()> for Dialer {
        type Response = Conn;
        type Error = BoxError;
        type Future = futures_util::future::BoxFuture<'static, Result<Conn, BoxError>>;
        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), BoxError>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn call(&mut self, (): ()) -> Self::Future {
            self.dials.fetch_add(1, Ordering::SeqCst);
            let mut outcome = self.outcome.clone();
            Box::pin(async move {
                let outcome = *outcome.wait_for(Option::is_some).await.unwrap();
                match outcome.unwrap() {
                    Outcome::H2 => Ok(Conn(true)),
                    Outcome::Http1 => Ok(Conn(false)),
                    Outcome::Fail => Err("refused".into()),
                }
            })
        }
    }

    struct Harness {
        dials: Arc<AtomicUsize>,
        outcome: watch::Sender<Option<Outcome>>,
        gated: super::Gated<Dialer>,
    }

    impl Harness {
        fn new() -> Self {
            let dials = Arc::new(AtomicUsize::new(0));
            let (outcome, receiver) = watch::channel(None);
            let gated = Gate(Arc::new(Openings::new(TIMING))).layer(Dialer {
                dials: dials.clone(),
                outcome: receiver,
            });
            Self {
                dials,
                outcome,
                gated,
            }
        }
        /// An attempt for an exchange to `origin` that keeps waiting on it,
        /// as hyper-util's does until the pool serves the request.
        fn attempt(&self, origin: &str) -> JoinHandle<bool> {
            let mut gated = self.gated.clone();
            let call = async move { gated.call(()).await.is_ok() };
            tokio::spawn(ORIGIN.scope(origin.to_owned(), call))
        }
        /// An attempt that the pool makes unnecessary after its first poll:
        /// hyper-util then finishes it in a task of its own.
        fn abandoned(&self, origin: &str) -> JoinHandle<bool> {
            let mut gated = self.gated.clone();
            let mut attempt = ORIGIN.sync_scope(origin.to_owned(), || gated.call(()));
            match ORIGIN.sync_scope(origin.to_owned(), || (&mut attempt).now_or_never()) {
                Some(result) => tokio::spawn(async move { result.is_ok() }),
                None => tokio::spawn(async move { attempt.await.is_ok() }),
            }
        }
        fn dials(&self) -> usize {
            self.dials.load(Ordering::SeqCst)
        }
        fn finish(&self, outcome: Outcome) {
            self.outcome.send_replace(Some(outcome));
        }
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn attempts_the_pool_no_longer_needs_end_without_dialing() {
        let harness = Harness::new();
        let first = harness.attempt("a:443");
        settle().await;
        let abandoned: Vec<_> = (0..4).map(|_| harness.abandoned("a:443")).collect();
        for attempt in abandoned {
            assert!(!attempt.await.unwrap());
        }
        assert_eq!(harness.dials(), 1);
        harness.finish(Outcome::H2);
        assert!(first.await.unwrap());
        // Other origins and attempts outside an exchange are not held.
        let mut gated = harness.gated.clone();
        assert!(gated.call(()).await.is_ok());
        assert!(harness.attempt("b:443").await.unwrap());
        assert_eq!(harness.dials(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn an_attempt_the_pool_does_not_serve_after_h2_dials_after_the_grace() {
        let harness = Harness::new();
        let first = harness.attempt("a:443");
        settle().await;
        let held = harness.attempt("a:443");
        tokio::time::sleep(Duration::from_millis(100)).await;
        harness.finish(Outcome::H2);
        assert!(first.await.unwrap());
        let negotiated = Instant::now();
        // An attempt that starts before the pool can have the connection is
        // held the same way.
        let late = harness.attempt("a:443");
        assert!(held.await.unwrap() && late.await.unwrap());
        assert_eq!(negotiated.elapsed(), TIMING.grace);
        assert_eq!(harness.dials(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn held_attempts_dial_at_once_when_the_first_fails_or_is_cancelled() {
        let harness = Harness::new();
        let first = harness.attempt("a:443");
        settle().await;
        let held: Vec<_> = (0..3).map(|_| harness.attempt("a:443")).collect();
        settle().await;
        first.abort();
        settle().await;
        assert_eq!(harness.dials(), 4);
        harness.finish(Outcome::Fail);
        for attempt in held {
            assert!(!attempt.await.unwrap());
        }
        // Nothing is remembered: the next attempt goes first.
        let started = Instant::now();
        assert!(!harness.attempt("a:443").await.unwrap());
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(harness.dials(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_first_attempt_holds_the_others_no_longer_than_the_hold() {
        let harness = Harness::new();
        let _first = harness.attempt("a:443");
        settle().await;
        let started = Instant::now();
        let held = harness.attempt("a:443");
        tokio::time::sleep(TIMING.hold).await;
        assert_eq!(harness.dials(), 2);
        harness.finish(Outcome::H2);
        assert!(held.await.unwrap());
        assert!(started.elapsed() < TIMING.hold + Duration::from_millis(10));
    }

    #[tokio::test(start_paused = true)]
    async fn an_http1_origin_goes_straight_through_until_it_is_probed_again() {
        let harness = Harness::new();
        let first = harness.attempt("a:443");
        settle().await;
        let held: Vec<_> = (0..3).map(|_| harness.attempt("a:443")).collect();
        settle().await;
        harness.finish(Outcome::Http1);
        assert!(first.await.unwrap());
        for attempt in held {
            assert!(attempt.await.unwrap());
        }
        assert_eq!(harness.dials(), 4);
        // Not held, even while another attempt is under way.
        assert!(harness.abandoned("a:443").await.unwrap());
        tokio::time::sleep(TIMING.reprobe).await;
        // Probed again: the next one goes first, and the one after is held.
        harness.outcome.send_replace(None);
        let next = harness.attempt("a:443");
        settle().await;
        let after = harness.abandoned("a:443");
        assert!(!after.await.unwrap());
        harness.finish(Outcome::H2);
        assert!(next.await.unwrap());
        assert_eq!(harness.dials(), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn what_a_first_attempt_leaves_behind_expires_without_an_exchange() {
        let harness = Harness::new();
        // A first attempt that finishes in the background, long after every
        // exchange to its origin ended.
        let first = harness.abandoned_first("a:443");
        tokio::time::sleep(Duration::from_secs(9)).await;
        harness.finish(Outcome::H2);
        assert!(first.await.unwrap());
        tokio::time::sleep(TIMING.grace).await;
        // A new first attempt goes at once.
        let started = Instant::now();
        assert!(harness.attempt("a:443").await.unwrap());
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(harness.dials(), 2);
    }

    impl Harness {
        /// A first attempt finished in a task of its own.
        fn abandoned_first(&self, origin: &str) -> JoinHandle<bool> {
            let mut gated = self.gated.clone();
            let attempt = ORIGIN.sync_scope(origin.to_owned(), || gated.call(()));
            tokio::spawn(async move { attempt.await.is_ok() })
        }
    }
}

/// Bursts through a real `Network` to a local TLS server, counting the
/// connections it accepts.
#[cfg(test)]
mod connections {
    use super::Timing;
    use crate::{Network, Transport};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const TIMING: Timing = Timing {
        hold: Duration::from_millis(500),
        grace: Duration::from_millis(200),
        reprobe: Duration::from_millis(300),
    };
    /// How long the server takes to answer a request, so requests that run
    /// in parallel overlap.
    const ANSWER: Duration = Duration::from_millis(200);

    /// What the server does with the first connection it accepts.
    #[derive(Clone, Copy, PartialEq)]
    enum FirstConnection {
        Serve,
        /// Close it before the TLS handshake.
        DropBeforeTls,
        /// Close it right after the TLS handshake, which negotiated h2.
        DropAfterTls,
        /// Wait this long before the TLS handshake.
        DelayTls(Duration),
    }

    struct Server {
        url: reqwest::Url,
        ca: reqwest::Certificate,
        cert: rustls::pki_types::CertificateDer<'static>,
        key: Vec<u8>,
        alpn: Mutex<Vec<Vec<u8>>>,
        first_connection: FirstConnection,
        /// The first request takes a second, so the rest run while it waits.
        slow_first_request: AtomicBool,
        connections: AtomicUsize,
        open: AtomicUsize,
        answering: AtomicUsize,
        /// The most requests it answered at once.
        most: AtomicUsize,
        shutdown: tokio::sync::watch::Sender<bool>,
    }

    impl Server {
        async fn start(alpn: &[&[u8]], first_connection: FirstConnection) -> Arc<Self> {
            let ca_key = rcgen::KeyPair::generate().unwrap();
            let mut ca_params = rcgen::CertificateParams::default();
            ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            let ca = ca_params.self_signed(&ca_key).unwrap();
            let leaf_key = rcgen::KeyPair::generate().unwrap();
            let mut leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
            leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
            let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);
            let cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let server = Arc::new(Self {
                url: format!("https://{}/", listener.local_addr().unwrap())
                    .parse()
                    .unwrap(),
                ca: reqwest::Certificate::from_der(ca.der()).unwrap(),
                cert: cert.der().clone(),
                key: leaf_key.serialize_der(),
                alpn: Mutex::new(Vec::new()),
                first_connection,
                slow_first_request: AtomicBool::new(false),
                connections: AtomicUsize::new(0),
                open: AtomicUsize::new(0),
                answering: AtomicUsize::new(0),
                most: AtomicUsize::new(0),
                shutdown: tokio::sync::watch::channel(false).0,
            });
            server.offer(alpn);
            let serving = server.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let index = serving.connections.fetch_add(1, Ordering::SeqCst);
                    let server = serving.clone();
                    tokio::spawn(async move { server.connection(index, stream).await });
                }
            });
            server
        }

        /// The ALPN protocols offered from now on.
        fn offer(&self, alpn: &[&[u8]]) {
            *self.alpn.lock().unwrap() = alpn.iter().map(|protocol| protocol.to_vec()).collect();
        }

        async fn connection(self: Arc<Self>, index: usize, stream: tokio::net::TcpStream) {
            let first = if index == 0 {
                self.first_connection
            } else {
                FirstConnection::Serve
            };
            match first {
                FirstConnection::DropBeforeTls => return,
                FirstConnection::DelayTls(delay) => tokio::time::sleep(delay).await,
                _ => {}
            }
            let mut config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![self.cert.clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(self.key.clone().into()),
            )
            .unwrap();
            config.alpn_protocols = self.alpn.lock().unwrap().clone();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
            let Ok(stream) = acceptor.accept(stream).await else {
                return;
            };
            if first == FirstConnection::DropAfterTls {
                return;
            }
            self.open.fetch_add(1, Ordering::SeqCst);
            self.clone().serve(stream).await;
            self.open.fetch_sub(1, Ordering::SeqCst);
        }

        async fn serve(
            self: Arc<Self>,
            stream: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
        ) {
            if stream.get_ref().1.alpn_protocol() == Some(b"h2") {
                // A client may drop a connection it no longer needs.
                let Ok(mut connection) = h2::server::handshake(stream).await else {
                    return;
                };
                let mut shutdown = self.shutdown.subscribe();
                let mut closing = false;
                loop {
                    tokio::select! {
                        request = connection.accept() => {
                            let Some(Ok((_, mut respond))) = request else { return };
                            let server = self.clone();
                            tokio::spawn(async move {
                                server.answer().await;
                                if let Ok(mut body) =
                                    respond.send_response(http::Response::new(()), false)
                                {
                                    let _ = body.send_data(bytes::Bytes::from_static(b"ok"), true);
                                }
                            });
                        }
                        _ = shutdown.wait_for(|closed| *closed), if !closing => {
                            connection.graceful_shutdown();
                            closing = true;
                        }
                    }
                }
            } else {
                // HTTP/1.1, one request per connection.
                let (read, mut write) = tokio::io::split(stream);
                let mut read = BufReader::new(read);
                let mut line = String::new();
                loop {
                    line.clear();
                    match read.read_line(&mut line).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) if line == "\r\n" => break,
                        Ok(_) => {}
                    }
                }
                self.answer().await;
                let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
                let _ = write.write_all(answer).await;
                let _ = write.shutdown().await;
            }
        }

        async fn answer(&self) {
            let slow = self.slow_first_request.swap(false, Ordering::SeqCst);
            let now = self.answering.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(if slow { Duration::from_secs(1) } else { ANSWER }).await;
            self.answering.fetch_sub(1, Ordering::SeqCst);
        }

        fn network(&self) -> Network {
            let ca = self.ca.clone();
            Network::configured(false, TIMING, |builder| builder.tls_certs_only([ca])).unwrap()
        }

        fn connections(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }

        /// Close every open connection, and wait until the client has seen
        /// it and the gate's memory of them has expired.
        async fn close_all(&self) {
            self.shutdown.send_replace(true);
            while self.open.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            self.shutdown.send_replace(false);
            tokio::time::sleep(TIMING.hold).await;
        }

        /// `count` requests at once; each one's result and how long it took.
        async fn burst(&self, network: &Network, count: usize) -> Vec<(bool, Duration)> {
            let sends = (0..count).map(|index| {
                let url = self.url.join(&format!("r/{index}")).unwrap();
                let network = network.clone();
                async move {
                    let started = Instant::now();
                    let response = network
                        .send(reqwest::Request::new(reqwest::Method::GET, url))
                        .await;
                    let ok = response.is_ok_and(|response| {
                        response.status == reqwest::StatusCode::OK && response.body == b"ok"[..]
                    });
                    (ok, started.elapsed())
                }
            });
            futures_util::future::join_all(sends).await
        }
    }

    fn all_ok(results: &[(bool, Duration)]) -> bool {
        results.iter().all(|(ok, _)| *ok)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_burst_to_an_http2_origin_shares_one_connection() {
        let server = Server::start(&[b"h2", b"http/1.1"], FirstConnection::Serve).await;
        server.slow_first_request.store(true, Ordering::SeqCst);
        assert!(all_ok(&server.burst(&server.network(), 32).await));
        assert_eq!(server.connections(), 1);
        // Every request ran on it at once: none waited for the first answer.
        assert_eq!(server.most.load(Ordering::SeqCst), 32);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_burst_to_an_http1_origin_still_runs_in_parallel() {
        let server = Server::start(&[b"http/1.1"], FirstConnection::Serve).await;
        server.slow_first_request.store(true, Ordering::SeqCst);
        assert!(all_ok(&server.burst(&server.network(), 8).await));
        assert_eq!(server.connections(), 8);
        assert_eq!(server.most.load(Ordering::SeqCst), 8);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_connection_that_dies_after_negotiating_h2_leaves_no_request_stuck() {
        let server = Server::start(&[b"h2"], FirstConnection::DropAfterTls).await;
        let network = server.network();
        // Requests sent on the dead connection fail, as they would without
        // the gate. Any the pool could not serve dial; none waits for the
        // connect timeout.
        let results = server.burst(&network, 16).await;
        assert!(
            results
                .iter()
                .all(|(_, took)| *took < Duration::from_secs(3))
        );
        tokio::time::sleep(TIMING.hold).await;
        let before = server.connections();
        assert!(all_ok(&server.burst(&network, 16).await));
        assert!(server.connections() - before <= 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_origin_whose_first_attempt_failed_keeps_working() {
        let server = Server::start(&[b"h2"], FirstConnection::DropBeforeTls).await;
        let network = server.network();
        // The first request fails with its connection; the others dial.
        let results = server.burst(&network, 16).await;
        assert!(results.iter().filter(|(ok, _)| !ok).count() <= 1);
        assert!(
            results
                .iter()
                .all(|(_, took)| *took < Duration::from_secs(3))
        );
        // Once those connections close, a new burst opens one again.
        server.close_all().await;
        let before = server.connections();
        let results = server.burst(&network, 16).await;
        assert!(all_ok(&results));
        assert!(
            results
                .iter()
                .all(|(_, took)| *took < Duration::from_secs(3))
        );
        assert_eq!(server.connections() - before, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_slow_first_connection_lets_the_others_dial_well_within_the_timeout() {
        let delay = Duration::from_secs(2);
        let server = Server::start(&[b"h2"], FirstConnection::DelayTls(delay)).await;
        let results = server.burst(&server.network(), 8).await;
        assert!(all_ok(&results));
        // At most the first request waits for its own connection.
        let waited = results.iter().filter(|(_, took)| *took >= delay).count();
        assert!(waited <= 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_http1_origin_is_probed_again_and_held_once_it_speaks_h2() {
        let server = Server::start(&[b"http/1.1"], FirstConnection::Serve).await;
        let network = server.network();
        assert!(all_ok(&server.burst(&network, 4).await));
        assert_eq!(server.connections(), 4);
        server.offer(&[b"h2"]);
        tokio::time::sleep(TIMING.reprobe).await;
        assert!(all_ok(&server.burst(&network, 8).await));
        assert_eq!(server.connections(), 5);
    }
}
