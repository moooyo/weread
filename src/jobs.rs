//! Lazy Tokio runtime container shared by the native E-ink backend worker.

use std::sync::Mutex;
use std::time::Duration;

use tokio::runtime::Handle;

/// Lazily initializes the multi-threaded Tokio worker pool on first async job,
/// avoiding worker thread creation, epoll setup, and Tokio/mio `.text` page
/// faults before the first Kindle screen is presented.
pub struct LazyTokioRuntime {
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
}

impl LazyTokioRuntime {
    pub fn new() -> Self {
        Self {
            runtime: Mutex::new(None),
        }
    }

    pub fn handle(&self) -> std::io::Result<Handle> {
        let mut guard = self
            .runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("weread-network")
                .enable_all()
                .build()?;
            *guard = Some(runtime);
        }
        Ok(guard.as_ref().expect("runtime initialized").handle().clone())
    }

    pub fn is_initialized(&self) -> bool {
        self.runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub fn shutdown_timeout(&self, timeout: Duration) {
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(runtime) = runtime {
            runtime.shutdown_timeout(timeout);
        }
    }
}

impl Default for LazyTokioRuntime {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_tokio_runtime_initializes_on_first_handle_and_shuts_down() {
        let lazy = LazyTokioRuntime::new();
        assert!(!lazy.is_initialized());
        let handle = lazy.handle().expect("initialize Tokio runtime");
        assert!(lazy.is_initialized());
        let value = handle.block_on(async { 42_u32 });
        assert_eq!(value, 42);
        lazy.shutdown_timeout(Duration::from_secs(1));
        assert!(!lazy.is_initialized());
    }
}
