//! A small, cheap model a tool may ask for one bounded job, such as
//! extracting an answer from a page it fetched.
//!
//! The tools crate never builds a provider. The host puts a
//! [`PageSummaryHandle`] in the call's [`crate::ToolState`] when the user
//! configured a small model, and a tool that finds none does its job without
//! one.

use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[async_trait]
pub trait PageSummary: Send + Sync {
    /// One completion: `system` and a single user message in, the reply's
    /// text out. `cancel` stops the request.
    async fn complete(
        &self,
        system: &str,
        user: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<String>;
}

/// The small model of a session's tool calls. Cloning shares the model.
#[derive(Clone)]
pub struct PageSummaryHandle(pub Arc<dyn PageSummary>);
