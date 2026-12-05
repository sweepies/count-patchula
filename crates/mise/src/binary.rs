//! The mise binary the Count starts: found, or installed, when a run first
//! needs it, and kept once it is there. A failed install is not kept, so the
//! next run that needs mise tries again: a network failure at start heals
//! without a restart.
use std::{future::Future, path::PathBuf, pin::Pin};

/// Finds the mise to start, installing it if it can: `Ok(None)` when there
/// is none and nothing to install it with.
pub type Locate = Box<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Option<PathBuf>, String>> + Send>> + Send + Sync,
>;

/// The name started when no mise is found, so the spawn failure names it.
const ON_PATH: &str = "mise";

pub struct Binary {
    locate: Locate,
    found: tokio::sync::OnceCell<PathBuf>,
}

impl Binary {
    pub fn new(locate: Locate) -> Self {
        Self {
            locate,
            found: tokio::sync::OnceCell::new(),
        }
    }
    /// A mise known in advance, which is never looked for.
    pub fn at(path: PathBuf) -> Self {
        Self {
            locate: Box::new(|| Box::pin(async { Ok(None) })),
            found: tokio::sync::OnceCell::new_with(Some(path)),
        }
    }
    /// The mise to start, found or installed on the first call that needs
    /// it. Calls at once wait for one attempt. An install that fails is the
    /// error, and the next call tries again; with no mise and nothing to
    /// install it, the plain name, whose spawn then fails.
    pub async fn path(&self) -> Result<PathBuf, String> {
        let found = self
            .found
            .get_or_try_init(|| async {
                match (self.locate)().await {
                    Ok(Some(path)) => Ok(path),
                    Ok(None) => Err(None),
                    Err(error) => Err(Some(error)),
                }
            })
            .await;
        match found {
            Ok(path) => Ok(path.clone()),
            Err(None) => Ok(ON_PATH.into()),
            Err(Some(error)) => Err(error),
        }
    }
    /// The mise a previous [`path`](Self::path) found, or the plain name.
    pub fn current(&self) -> PathBuf {
        self.found.get().cloned().unwrap_or_else(|| ON_PATH.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    /// A locate that fails `failures` times, then finds `/store/mise`.
    fn flaky(failures: usize) -> (Binary, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let binary = Binary::new(Box::new(move || {
            let call = counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                tokio::task::yield_now().await;
                if call < failures {
                    Err("download failed".to_owned())
                } else {
                    Ok(Some(PathBuf::from("/store/mise")))
                }
            })
        }));
        (binary, calls)
    }

    #[tokio::test]
    async fn a_failed_install_is_tried_again_and_a_found_mise_kept() {
        let (binary, calls) = flaky(1);
        assert!(binary.path().await.is_err());
        assert_eq!(binary.current(), PathBuf::from("mise"));
        assert_eq!(binary.path().await.unwrap(), PathBuf::from("/store/mise"));
        assert_eq!(binary.path().await.unwrap(), PathBuf::from("/store/mise"));
        assert_eq!(binary.current(), PathBuf::from("/store/mise"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn calls_at_once_share_one_attempt() {
        let (binary, calls) = flaky(0);
        let (a, b, c) = tokio::join!(binary.path(), binary.path(), binary.path());
        for path in [a, b, c] {
            assert_eq!(path.unwrap(), PathBuf::from("/store/mise"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn no_mise_and_nothing_to_install_it_is_looked_for_again() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let binary = Binary::new(Box::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(None) })
        }));
        assert_eq!(binary.path().await.unwrap(), PathBuf::from("mise"));
        assert_eq!(binary.path().await.unwrap(), PathBuf::from("mise"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
