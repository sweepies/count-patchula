//! Transport boundary: requests can be built without constructing a network client.
#![forbid(unsafe_code)]

use bytes::Bytes;
use futures_util::Stream;
use reqwest::{Request, StatusCode, header::HeaderMap};
use std::{future::Future, pin::Pin, task::Poll};
use tracing::Instrument;

/// Provenance for an answer served from the cache while the registry was
/// rate limited: when the entry was fetched upstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stale {
    pub fetched_at: i64,
}

/// Buffered response. Debug deliberately excludes headers and body. The body
/// is a shared buffer: cloning a response, caching it or answering coalesced
/// callers with it never copies the bytes.
#[derive(Clone)]
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    /// Set when the cache served the entry because the registry was rate
    /// limited; `None` for answers that came from the network or a fresh hit.
    pub stale: Option<Stale>,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// Decoded body chunks as the transport yields them.
pub type BodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, Error>> + Send>>;

/// A response whose body still arrives as decoded chunks. Reads that derive
/// a compact body take it, so a large document is never held whole; every
/// other read collects it.
pub struct Streaming {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: BodyStream,
}

impl Streaming {
    /// Buffer the rest of the body, for a status the client reads whole:
    /// redirects, rate-limit answers and errors are small.
    pub async fn collect(self) -> Result<Response, Error> {
        use futures_util::StreamExt;
        let mut body = self.body;
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next().await {
            bytes.extend_from_slice(&chunk?);
        }
        Ok(Response {
            status: self.status,
            headers: self.headers,
            body: bytes.into(),
            stale: None,
        })
    }
}

impl From<Response> for Streaming {
    /// A whole body as one chunk: fakes and replays answer this way, and the
    /// streaming path accepts it unchanged.
    fn from(response: Response) -> Self {
        Self {
            status: response.status,
            headers: response.headers,
            body: Box::pin(futures_util::stream::once(async move { Ok(response.body) })),
        }
    }
}

/// Network errors keep only their kind: reqwest's URL-bearing details are
/// discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("HTTP transport failed")]
    Network,
    /// The request or its body did not finish in time.
    #[error("HTTP request timed out")]
    Timeout,
    /// No connection: name resolution, TCP or TLS failed.
    #[error("HTTP connection failed")]
    Connect,
    #[error("HTTP client could not be configured")]
    Configuration,
}
impl Error {
    /// The redacted kind of a reqwest failure.
    fn of(error: &reqwest::Error) -> Self {
        if error.is_timeout() {
            Error::Timeout
        } else if error.is_connect() {
            Error::Connect
        } else {
            Error::Network
        }
    }
}

pub type Exchange<'a> = Pin<Box<dyn Future<Output = Result<Response, Error>> + Send + 'a>>;
pub type StreamingExchange<'a> =
    Pin<Box<dyn Future<Output = Result<Streaming, Error>> + Send + 'a>>;

/// Implementations must not log credentials or response bodies.
pub trait Transport: Send + Sync {
    fn send(&self, request: Request) -> Exchange<'_>;
    /// The same exchange with the body as decoded chunks. Transports that
    /// answer whole bodies — fakes and replays — keep the default, which
    /// buffers `send`'s answer into one chunk.
    fn send_streaming(&self, request: Request) -> StreamingExchange<'_> {
        Box::pin(async move { self.send(request).await.map(Streaming::from) })
    }
}

/// The User-Agent every request the Count sends carries.
pub const USER_AGENT: &str = concat!("patchula/", env!("PATCHULA_VERSION"));

/// One shared reqwest connection pool per batch; clones share its pool.
#[derive(Clone)]
pub struct Network {
    client: reqwest::Client,
    loopback_http: bool,
}

impl Network {
    /// HTTPS only.
    pub fn new() -> Result<Self, Error> {
        Self::build(false)
    }
    /// HTTPS, plus plain HTTP to loopback addresses, for a local `patchula serve`.
    pub fn with_loopback_http() -> Result<Self, Error> {
        Self::build(true)
    }
    fn build(loopback_http: bool) -> Result<Self, Error> {
        Self::configured(loopback_http, opening::Timing::DEFAULT, |builder| builder)
    }
    /// The client `build` makes, with the gate's `timing` and `configure`
    /// applied last; tests use them for short waits and their own certificate
    /// authority.
    fn configured(
        loopback_http: bool,
        timing: opening::Timing,
        configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<Self, Error> {
        use std::time::Duration;
        let builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(60))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(32)
            // Pagination validates origins; automatic redirects must not bypass it.
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .https_only(!loopback_http)
            .dns_resolver(std::sync::Arc::new(resolve::Resolver::default()))
            .connector_layer(opening::Gate(std::sync::Arc::new(opening::Openings::new(
                timing,
            ))));
        configure(builder)
            .build()
            .map(|client| Self {
                client,
                loopback_http,
            })
            .map_err(|_| Error::Configuration)
    }
    fn allowed(&self, url: &reqwest::Url) -> bool {
        url.scheme() == "https"
            || (self.loopback_http
                && url.scheme() == "http"
                && url.host_str().is_some_and(|host| {
                    host == "localhost"
                        || host
                            .trim_start_matches('[')
                            .trim_end_matches(']')
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback())
                }))
    }
}

impl Network {
    /// Run one exchange on a runtime worker and `read` its answer there.
    /// Bodies can be hundreds of megabytes, so reading and inflating them
    /// must not block the engine task. `Span::current` is the request's trace
    /// span, so `protocol` and the transport's own events keep landing on it.
    /// A spawned task gets a copy of the caller's task-locals, so nothing in
    /// here may record or read `tracked`: credential use is recorded in the
    /// caller before `send`, and a record made here would be lost.
    async fn spawn_exchange<T, F>(
        &self,
        request: Request,
        read: impl FnOnce(reqwest::Response) -> F + Send + 'static,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, Error>> + Send,
    {
        if !self.allowed(request.url()) {
            return Err(Error::Network);
        }
        let client = self.client.clone();
        let exchange = AbortOnDrop(tokio::spawn(
            async move {
                let url = request.url().clone();
                let response = opening::scope(&url, client.execute(request))
                    .await
                    .map_err(|error| Error::of(&error))?;
                tracing::Span::current()
                    .record("protocol", tracing::field::debug(response.version()));
                read(response).await
            }
            .instrument(tracing::Span::current()),
        ));
        match exchange.await {
            Ok(result) => result,
            Err(join) if join.is_panic() => std::panic::resume_unwind(join.into_panic()),
            Err(_) => Err(Error::Network),
        }
    }
}

impl Transport for Network {
    fn send(&self, request: Request) -> Exchange<'_> {
        Box::pin(self.spawn_exchange(request, |response| async move {
            let status = response.status();
            let headers = response.headers().clone();
            let body = response.bytes().await.map_err(|error| Error::of(&error))?;
            Ok(Response {
                status,
                headers,
                body,
                stale: None,
            })
        }))
    }

    /// The exchange of `send`, with the body left as decoded chunks the
    /// caller's task feeds to a derive worker rather than collecting here.
    fn send_streaming(&self, request: Request) -> StreamingExchange<'_> {
        Box::pin(self.spawn_exchange(request, |response| async move {
            Ok(Streaming {
                status: response.status(),
                headers: response.headers().clone(),
                body: Box::pin(futures_util::StreamExt::map(
                    response.bytes_stream(),
                    |chunk| chunk.map_err(|error| Error::of(&error)),
                )),
            })
        }))
    }
}

/// Abort a spawned task if the future owning it is dropped, so a cancelled
/// send does not leave its exchange running on a worker nobody observes.
pub(crate) struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;
    fn poll(mut self: Pin<&mut Self>, context: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(context)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The upper bound every client concurrency setting shares: registry host
/// limits, the GitHub client's in-flight cap and repository batch parallelism.
pub const MAX_CONCURRENCY: usize = 100;

mod cached;
pub mod conditional;
mod credentials;
mod derive;
mod opening;
mod resolve;
pub use cached::{
    Bearer, Cached, Derived, Error as CacheError, NoRules, Options, RegistryRules, Stats,
};
pub use credentials::{Auth, Credential, entry_for, prefix as url_prefix};
pub mod site;
mod trace;
pub use trace::{PhaseTrace, RequestTrace, Steps, TOKEN_SHAPES};
mod tracked;
pub use tracked::{Sent, tracked};

#[cfg(test)]
mod tests {
    use super::{Network, Transport};

    #[tokio::test]
    async fn loopback_http_serves_a_real_response() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 8192];
            let _ = stream.read(&mut request);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nhi")
                .unwrap();
        });
        let network = Network::with_loopback_http().unwrap();
        let url = reqwest::Url::parse(&format!("http://{address}/")).unwrap();
        let request = reqwest::Request::new(reqwest::Method::GET, url);
        let response = network.send(request).await.unwrap();
        assert_eq!(response.status, reqwest::StatusCode::OK);
        assert_eq!(response.body, &b"hi"[..]);
        assert_eq!(response.stale, None);
    }

    #[test]
    fn only_the_loopback_mode_allows_plain_http_and_only_to_loopback() {
        let url = |u: &str| reqwest::Url::parse(u).unwrap();
        let https = Network::new().unwrap();
        let loopback = Network::with_loopback_http().unwrap();
        for allowed in [
            "http://localhost:8080/",
            "http://127.0.0.1/",
            "http://[::1]:8080/",
        ] {
            assert!(!https.allowed(&url(allowed)), "{allowed}");
            assert!(loopback.allowed(&url(allowed)), "{allowed}");
        }
        for refused in [
            "http://patchula.acme.dev/",
            "http://10.0.0.1/",
            "ftp://localhost/",
        ] {
            assert!(!loopback.allowed(&url(refused)), "{refused}");
        }
        assert!(https.allowed(&url("https://patchula.acme.dev/")));
    }
}
