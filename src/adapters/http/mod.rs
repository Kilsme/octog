// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! HTTP protocol adapters.

use std::sync::Arc;

use axum::Router;
use tokio_util::sync::CancellationToken;

use crate::contracts::ports::{RuntimeMonitoring, ServiceHealth, TaskManagement};

pub mod health_api;
pub mod inbox_api;
pub mod operation_review;
pub mod protocol;
pub mod status_api;
pub mod task_api;
pub mod watchdog_api;

pub use health_api::{ProcessIdentity, health_router, service_router};
pub use inbox_api::router as inbox_router;
pub use protocol::{API_VERSION, TASK_API_SCHEMA};
pub use status_api::status_router;
pub use task_api::router as task_router;
pub use watchdog_api::{TaskWatchdogEvent, TaskWatchdogFeed, watchdog_router};

/// Builder for the one production router.
///
/// Every delivered HTTP boundary is attached here, so the set of routes the main service answers
/// is read off a single construction site.
#[derive(Debug, Clone)]
pub struct ServiceRouter {
    router: Router,
}

impl ServiceRouter {
    /// Starts from the Phase 6 Task routes and health routes; `/healthz` reports `identity`.
    pub fn new(
        task_manager: Arc<dyn TaskManagement>,
        health: Arc<dyn ServiceHealth>,
        identity: ProcessIdentity,
    ) -> Self {
        Self {
            router: service_router(task_manager, health, identity),
        }
    }

    /// Adds the sanitized runtime status snapshot route.
    pub fn with_runtime_status(mut self, monitoring: Arc<dyn RuntimeMonitoring>) -> Self {
        self.router = self.router.merge(status_router(monitoring));
        self
    }

    /// Adds an already assembled Prometheus `/metrics` route.
    ///
    /// The route is built in `runtime`, next to `export_metrics`, because `adapters` must not
    /// depend on `runtime`. No authenticator is attached, exactly like `/api/status`.
    pub fn with_metrics_route(mut self, routes: Router) -> Self {
        self.router = self.router.merge(routes);
        self
    }

    /// Adds the Task Watchdog SSE route; open streams end when `shutdown` fires.
    pub fn with_watchdog_feed(
        mut self,
        feed: TaskWatchdogFeed,
        shutdown: CancellationToken,
    ) -> Self {
        self.router = self.router.merge(watchdog_router(feed, shutdown));
        self
    }

    /// Adds already assembled trusted-host routes.
    ///
    /// The caller decides the authorization state: routes merged here must carry their own
    /// authorization check, and the composition root has none to offer.
    pub fn with_trusted_host_routes(mut self, routes: Router) -> Self {
        self.router = self.router.merge(routes);
        self
    }

    /// Adds the Phase 20 Inbox routes over the notice ledger.
    pub fn with_inbox(
        mut self,
        notices: Arc<dyn crate::contracts::notices::NoticeRepository>,
    ) -> Self {
        self.router = self.router.merge(inbox_router(notices));
        self
    }

    /// Returns the assembled router.
    pub fn build(self) -> Router {
        self.router
    }
}
