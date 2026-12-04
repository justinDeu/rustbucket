//! Account-wide subscription usage of the registered providers.

use anyhow::Result;
use rb_agent::host::ProviderHandle;
use std::sync::Arc;

/// Each candidate's usage, four probes at a time. `timeout` bounds the whole
/// query, so a probe that waited for a slot gets what is left of it.
pub(super) async fn fetch_provider_usage(
    candidates: Vec<(String, Option<Result<ProviderHandle>>)>,
    timeout: std::time::Duration,
) -> std::collections::BTreeMap<String, rb_schema::usage::ProviderUsage> {
    use rb_schema::usage::ProviderUsage;
    let semaphore = Arc::new(tokio::sync::Semaphore::new(4));
    let deadline = tokio::time::Instant::now() + timeout;
    let mut pending = tokio::task::JoinSet::new();
    let mut results = std::collections::BTreeMap::new();
    for (name, provider) in candidates {
        match provider {
            None => {
                results.insert(name, ProviderUsage::Unsupported);
            }
            Some(Err(_)) => {
                results.insert(name, ProviderUsage::Error("provider unavailable".into()));
            }
            Some(Ok(provider)) => {
                let permit = semaphore.clone();
                pending.spawn(async move {
                    let status = match tokio::time::timeout_at(deadline, async {
                        let _permit = permit.acquire_owned().await.expect("usage semaphore");
                        provider.subscription_usage().await
                    })
                    .await
                    {
                        Ok(Ok(Some(usage))) => ProviderUsage::Available(usage),
                        Ok(Ok(None)) => ProviderUsage::Absent,
                        Ok(Err(_)) => ProviderUsage::Error("usage fetch failed".into()),
                        Err(_) => ProviderUsage::Error("usage fetch timed out".into()),
                    };
                    (name, status)
                });
            }
        }
    }
    while let Some(Ok((name, status))) = pending.join_next().await {
        results.insert(name, status);
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_providers::Provider;
    use rb_schema::usage::{ProviderUsage, SubscriptionUsage, SubscriptionWindow};

    struct Fake(Option<SubscriptionUsage>, bool);

    #[async_trait::async_trait]
    impl Provider for Fake {
        async fn send(
            &self,
            _: rb_providers::ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            unreachable!()
        }
        async fn subscription_usage(&self) -> Result<Option<SubscriptionUsage>> {
            if self.1 {
                anyhow::bail!("secret diagnostic")
            }
            Ok(self.0.clone())
        }
    }

    struct Hangs;

    #[async_trait::async_trait]
    impl Provider for Hangs {
        async fn send(
            &self,
            _: rb_providers::ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            unreachable!()
        }
        async fn subscription_usage(&self) -> Result<Option<SubscriptionUsage>> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn queued_usage_probes_share_the_total_deadline() {
        let candidates = (0..5)
            .map(|i| (i.to_string(), Some(Ok(Arc::new(Hangs) as ProviderHandle))))
            .collect();
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(400),
            fetch_provider_usage(candidates, std::time::Duration::from_millis(250)),
        )
        .await
        .expect("queued probe must not get another full timeout");
        assert_eq!(result.len(), 5);
        assert!(
            result
                .values()
                .all(|status| *status == ProviderUsage::Error("usage fetch timed out".into()))
        );
    }

    #[tokio::test]
    async fn unavailable_provider_does_not_block_other_results() {
        let candidates: Vec<(String, Option<Result<ProviderHandle>>)> = vec![
            ("hung".into(), Some(Ok(Arc::new(Hangs)))),
            ("ready".into(), Some(Ok(Arc::new(Fake(None, false))))),
        ];
        let result = fetch_provider_usage(candidates, std::time::Duration::from_millis(5)).await;
        assert_eq!(
            result["hung"],
            ProviderUsage::Error("usage fetch timed out".into())
        );
        assert_eq!(result["ready"], ProviderUsage::Absent);
    }

    #[tokio::test]
    async fn account_limits_keep_zero_absent_unsupported_and_error_distinct() {
        let zero = SubscriptionUsage {
            five_hour: Some(SubscriptionWindow {
                percent_left: Some(0.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let candidates: Vec<(String, Option<Result<ProviderHandle>>)> = vec![
            (
                "zero".into(),
                Some(Ok(Arc::new(Fake(Some(zero.clone()), false)))),
            ),
            ("absent".into(), Some(Ok(Arc::new(Fake(None, false))))),
            ("unsupported".into(), None),
            ("failed".into(), Some(Ok(Arc::new(Fake(None, true))))),
        ];
        let result = fetch_provider_usage(candidates, std::time::Duration::from_millis(20)).await;
        assert_eq!(result["zero"], ProviderUsage::Available(zero));
        assert_eq!(result["absent"], ProviderUsage::Absent);
        assert_eq!(result["unsupported"], ProviderUsage::Unsupported);
        assert_eq!(
            result["failed"],
            ProviderUsage::Error("usage fetch failed".into())
        );
    }
}
