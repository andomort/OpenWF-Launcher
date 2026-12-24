//! Cooperative cancellation shared between a job handle and blocking/async work.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Notify;

#[derive(Debug, Clone, Default)]
pub struct CancelFlag {
    requested: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        // Publish the flag before waking waiters. A waiter that was not yet
        // registered will observe the flag after enabling its notification.
        self.notify.notify_waiters();
    }

    pub fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    /// Resolve once cancellation is requested. Used by async `select!` waits.
    pub async fn requested(&self) {
        loop {
            if self.is_requested() {
                return;
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register the waiter before rechecking the atomic flag so a
            // request between the first check and registration cannot be lost.
            notified.as_mut().enable();
            if self.is_requested() {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CancelFlag;
    use std::time::Duration;

    #[tokio::test]
    async fn request_wakes_a_waiting_flag_without_polling_delay() {
        let flag = CancelFlag::new();
        let waiter = flag.clone();
        let task = tokio::spawn(async move {
            waiter.requested().await;
        });
        tokio::task::yield_now().await;
        let started = std::time::Instant::now();
        flag.request();
        tokio::time::timeout(Duration::from_millis(50), task)
            .await
            .expect("cancellation notification must wake the waiter promptly")
            .expect("waiter task completes");
        assert!(started.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn pre_requested_flag_resolves_immediately() {
        let flag = CancelFlag::new();
        flag.request();
        tokio::time::timeout(Duration::from_millis(50), flag.requested())
            .await
            .expect("already requested cancellation resolves without waiting");
    }
}
