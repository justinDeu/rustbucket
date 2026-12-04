//! Root-scoped, adjustable request permits. Shrinking never cancels streams or
//! replaces their semaphore: excess active holders drain before another starts.
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[derive(Default)]
pub(crate) struct Permits {
    state: Mutex<(usize, usize)>, // limit, active
    changed: Notify,
}
impl Permits {
    pub(crate) fn set_limit(&self, limit: usize) {
        self.state.lock().unwrap().0 = limit.max(1);
        self.changed.notify_waiters();
    }
    pub(crate) async fn acquire(self: &Arc<Self>) -> Permit {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.state.lock().unwrap();
                if state.1 < state.0 {
                    state.1 += 1;
                    return Permit(self.clone());
                }
            }
            changed.await;
        }
    }
}
pub(crate) struct Permit(Arc<Permits>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().1 -= 1;
        self.0.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn shrink_keeps_active_permits_and_roots_are_independent() {
        let a = Arc::new(Permits::default());
        let b = Arc::new(Permits::default());
        a.set_limit(2);
        b.set_limit(1);
        let first = a.acquire().await;
        let second = a.acquire().await;
        a.set_limit(1);
        let other = b.acquire().await;
        let waiting = a.acquire();
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(first);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(second);
        let acquired = waiting.await;
        a.set_limit(2);
        let extra = a.acquire().await;
        drop((other, acquired, extra));
    }
}
