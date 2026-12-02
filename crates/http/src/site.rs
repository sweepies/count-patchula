//! Call-site attribution for test builds' request counters. A caller wraps
//! a stage in [`scope`]; a counting transport reads [`current`] while it
//! sends, so a request is booked under the innermost stage that sent it.
//! Normal builds compile both to nothing: `scope` awaits the work and
//! `current` is always `None`.
//!
//! A shadow run marks its requests with [`UNCOUNTED`] so test transports
//! forward them without booking, logging or charging latency.

/// The header a test build's shadow run adds to every request it sends:
/// the fakes answer it without recording it or consuming fault rules, and
/// counters skip it. Nothing outside test builds sends it.
pub const UNCOUNTED: &str = "x-patchula-uncounted";

#[cfg(feature = "sites")]
tokio::task_local! {
    static SITE: &'static str;
    static SHADOW: ();
}

/// Runs `work` as a shadow run: [`shadowed`] answers true inside it, so
/// test-build counters outside the request path leave it out too.
pub async fn shadow<F: std::future::Future>(work: F) -> F::Output {
    #[cfg(feature = "sites")]
    return SHADOW.scope((), Box::pin(work)).await;
    #[cfg(not(feature = "sites"))]
    work.await
}

/// Whether the current task runs inside [`shadow`].
pub fn shadowed() -> bool {
    #[cfg(feature = "sites")]
    return SHADOW.try_with(|_| ()).is_ok();
    #[cfg(not(feature = "sites"))]
    false
}

/// Runs `work` booked under `name`. Test builds box it: a scope keeps the
/// stage's future, and the write path's are large enough that an unboxed
/// copy in every scope overflows a test thread's stack.
pub async fn scope<F: std::future::Future>(name: &'static str, work: F) -> F::Output {
    #[cfg(feature = "sites")]
    return SITE.scope(name, Box::pin(work)).await;
    #[cfg(not(feature = "sites"))]
    {
        let _ = name;
        work.await
    }
}

/// The innermost stage the current task runs under, if any.
pub fn current() -> Option<&'static str> {
    #[cfg(feature = "sites")]
    return SITE.try_with(|site| *site).ok();
    #[cfg(not(feature = "sites"))]
    None
}

/// Whether `request` belongs to a shadow run.
pub fn uncounted(request: &reqwest::Request) -> bool {
    request.headers().contains_key(UNCOUNTED)
}
