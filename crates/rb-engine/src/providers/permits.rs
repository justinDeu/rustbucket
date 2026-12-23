//! Request limits shared by all drivers of a provider. Lowering a limit
//! lets active streams finish before another starts.

use anyhow::Result;
use futures_util::Stream;
use rb_agent::host::ProviderHandle;
use rb_providers::{
    ModelListing, Provider, ProviderEventStream, ProviderRequest, ResponseFormatSupport,
    SubscriptionUsage,
};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::sync::Notify;

#[derive(Default)]
struct Permits {
    state: Mutex<(usize, usize)>, // limit, active
    changed: Notify,
}
impl Permits {
    fn set_limit(&self, limit: usize) {
        let mut state = self.state.lock().unwrap();
        if state.0 != limit {
            state.0 = limit;
            drop(state);
            self.changed.notify_waiters();
        }
    }
    async fn acquire(self: &Arc<Self>) -> Permit {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.state.lock().unwrap();
                if state.0 == 0 || state.1 < state.0 {
                    state.1 += 1;
                    return Permit(self.clone());
                }
            }
            changed.await;
        }
    }
}
struct Permit(Arc<Permits>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().1 -= 1;
        self.0.changed.notify_waiters();
    }
}

impl Permit {
    fn hold(self, stream: ProviderEventStream) -> ProviderEventStream {
        Box::pin(PermitStream {
            inner: stream,
            permit: Some(self),
        })
    }
}

/// A response stream that gives its permit back when it ends or is dropped.
struct PermitStream {
    inner: ProviderEventStream,
    permit: Option<Permit>,
}

impl Stream for PermitStream {
    type Item = <ProviderEventStream as Stream>::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let next = self.inner.as_mut().poll_next(cx);
        if let Poll::Ready(None) = next {
            self.permit = None;
        }
        next
    }
}

/// Every model and session on a provider shares one counter. Update that
/// counter on daemon reload so existing streams and waiters stay counted.
#[derive(Default)]
pub(super) struct ProviderLimits(Mutex<HashMap<String, Arc<Permits>>>);

impl ProviderLimits {
    pub(super) fn configure(&self, providers: &[rb_providers::config::ProviderConfig]) {
        let mut counters = self.0.lock().unwrap();
        for cfg in providers {
            counters
                .entry(cfg.name.clone())
                .or_default()
                .set_limit(cfg.max_concurrent_requests.unwrap_or(0));
        }
        counters.retain(|name, permits| {
            if providers.iter().any(|cfg| &cfg.name == name) {
                return true;
            }
            permits.set_limit(0);
            Arc::strong_count(permits) > 1
        });
    }

    pub(super) fn wrap(&self, name: &str, inner: ProviderHandle) -> ProviderHandle {
        let permits = self
            .0
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_default()
            .clone();
        Arc::new(LimitedProvider { inner, permits })
    }
}

struct LimitedProvider {
    inner: ProviderHandle,
    permits: Arc<Permits>,
}

#[async_trait::async_trait]
impl Provider for LimitedProvider {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        let permit = self.permits.acquire().await;
        Ok(permit.hold(self.inner.send(request).await?))
    }

    async fn subscription_usage(&self) -> Result<Option<SubscriptionUsage>> {
        self.inner.subscription_usage().await
    }

    async fn list_models(&self) -> ModelListing {
        self.inner.list_models().await
    }

    fn response_format_support(&self, model: &str) -> ResponseFormatSupport {
        self.inner.response_format_support(model)
    }
}

#[cfg(test)]
pub(crate) fn limited_for_test(inner: ProviderHandle, limit: usize) -> ProviderHandle {
    let permits = Arc::new(Permits::default());
    permits.set_limit(limit);
    Arc::new(LimitedProvider { inner, permits })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn only_configured_providers_wait_and_their_drivers_share_slots() {
        use crate::testing::{FnProvider, text};
        use futures_util::StreamExt;
        let limits = ProviderLimits::default();
        let mut cfg = rb_providers::config::builtin_catalog().remove(0);
        cfg.max_concurrent_requests = Some(1);
        limits.configure(std::slice::from_ref(&cfg));
        let (provider, _) = FnProvider::new(|_, _| text("ok"));
        let a = limits.wrap(&cfg.name, provider.clone());
        let b = limits.wrap(&cfg.name, provider.clone());
        let other = limits.wrap("other", provider);
        let mut first = a.send(Default::default()).await.unwrap();
        let next = b.send(Default::default());
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        let mut parallel = Vec::new();
        for _ in 0..10 {
            parallel.push(other.send(Default::default()).await.unwrap());
        }
        while first.next().await.is_some() {}
        let second = next.await.unwrap();
        let third = a.send(Default::default());
        tokio::pin!(third);
        assert!(futures_util::poll!(&mut third).is_pending());
        drop(second);
        let active = third.await.unwrap();
        let fourth = b.send(Default::default());
        tokio::pin!(fourth);
        assert!(futures_util::poll!(&mut fourth).is_pending());
        cfg.max_concurrent_requests = None;
        limits.configure(&[cfg]);
        drop(fourth.await.unwrap());
        drop(active);
    }

    #[tokio::test]
    async fn shrink_keeps_active_permits_and_providers_are_independent() {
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
