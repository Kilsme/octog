// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 7 service lifecycle orchestration.
//!
//! The service starts runtime work only after the HTTP listener is bound, so a failed bind cannot
//! leave watchdogs running against no ingress. Shutdown runs in the reverse order: stop ingress,
//! wait for aborted tasks, and then run resource-release hooks; every stage has a bounded budget.
//! The budgets bound the wall clock only while the runtime keeps polling: a background task that
//! blocks its runtime thread synchronously (`std::thread::sleep`, a blocking foreign call) cannot
//! be preempted, so tasks must run such work on a dedicated thread or a blocking pool.

use futures_util::future::BoxFuture;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::contracts::errors::StorageError;
use crate::contracts::ports::{ServiceHealth, TaskManagement};

/// Why a shutdown or startup lifecycle operation failed.
#[derive(Debug, thiserror::Error)]
pub enum ServiceLifecycleError {
    /// The HTTP listener could not be bound.
    #[error("failed to bind service listener: {reason}")]
    Bind {
        /// Operator-facing, non-sensitive reason.
        reason: String,
    },
    /// The listen address is already taken by another process: exit code 4 (RFC 0269 §4a), the
    /// signal the Supervisor classifies as `PortOccupied`.
    #[error("the listen address is already in use")]
    AddressInUse,
    /// A shutdown hook exceeded its bounded deadline.
    #[error("service shutdown exceeded the configured timeout")]
    ShutdownTimeout,
}

/// A unit of resource cleanup run after ingress and background work are cancelled.
#[async_trait::async_trait]
pub trait ServiceShutdownHook: Send + Sync {
    /// Releases resources owned by this hook.
    async fn shutdown(&self);
}

#[async_trait::async_trait]
impl ServiceHealth for Arc<dyn ServiceHealth> {
    async fn ready(&self) -> Result<(), StorageError> {
        self.as_ref().ready().await
    }
}

/// Runs one runtime task until service cancellation.
pub type ServiceTask = Box<
    dyn FnOnce(CancellationToken) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send,
>;

/// Assembled service lifecycle state.
pub struct ServiceLifecycle {
    router: axum::Router,
    health: Arc<dyn ServiceHealth>,
    tasks: Vec<ServiceTask>,
    hooks: Vec<Arc<dyn ServiceShutdownHook>>,
    shutdown_timeout: Duration,
    /// Fires when HTTP intake stops; long-lived responses such as SSE must end when it fires.
    ingress: CancellationToken,
}

impl Clone for ServiceLifecycle {
    fn clone(&self) -> Self {
        Self {
            router: self.router.clone(),
            health: self.health.clone(),
            tasks: Vec::new(),
            hooks: self.hooks.clone(),
            shutdown_timeout: self.shutdown_timeout,
            ingress: self.ingress.clone(),
        }
    }
}

impl std::fmt::Debug for ServiceLifecycle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceLifecycle")
            .field("hooks", &self.hooks.len())
            .field("tasks", &self.tasks.len())
            .field("shutdown_timeout", &self.shutdown_timeout)
            .finish_non_exhaustive()
    }
}

impl ServiceLifecycle {
    /// Builds a service lifecycle from assembled protocol and runtime parts.
    pub fn new(router: axum::Router, health: Arc<dyn ServiceHealth>) -> Self {
        Self {
            router,
            health,
            tasks: Vec::new(),
            hooks: Vec::new(),
            shutdown_timeout: Duration::from_secs(10),
            ingress: CancellationToken::new(),
        }
    }

    /// Supplies the token that ends HTTP intake and any long-lived response on shutdown.
    ///
    /// Routes that stream without a natural end must hold this token, otherwise graceful shutdown
    /// waits on them indefinitely.
    pub fn with_ingress_shutdown(mut self, ingress: CancellationToken) -> Self {
        self.ingress = ingress;
        self
    }

    /// Returns the assembled HTTP router, for composition-level reachability tests.
    pub fn router(&self) -> axum::Router {
        self.router.clone()
    }

    /// Sets the bounded shutdown timeout.
    ///
    /// A zero timeout is rejected because even resource release needs one scheduling point.
    pub fn with_shutdown_timeout(
        mut self,
        timeout: Duration,
    ) -> Result<Self, ServiceLifecycleError> {
        if timeout.is_zero() {
            return Err(ServiceLifecycleError::ShutdownTimeout);
        }
        self.shutdown_timeout = timeout;
        Ok(self)
    }

    /// Adds one cancellable background task, such as the Watchdog.
    ///
    /// The task must not block its runtime thread synchronously: the blocked thread cannot be
    /// preempted, which delays shutdown on a current-thread runtime (the production entry) and
    /// delays the task's own deadline on every runtime until it yields.
    pub fn with_task(
        mut self,
        task: impl FnOnce(
            CancellationToken,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + 'static,
    ) -> Self {
        self.tasks.push(Box::new(task));
        self
    }

    /// Adds one ordered resource-release hook.
    pub fn with_hook(mut self, hook: Arc<dyn ServiceShutdownHook>) -> Self {
        self.hooks.push(hook);
        self
    }

    /// Returns the ready state without exposing internal storage.
    pub async fn ready(&self) -> Result<(), StorageError> {
        self.health.ready().await
    }

    /// Binds the listener, verifies readiness, starts background tasks, and serves HTTP.
    pub async fn serve(
        self,
        bind: SocketAddr,
        shutdown: CancellationToken,
    ) -> Result<(), ServiceLifecycleError> {
        let listener = TcpListener::bind(bind).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::AddrInUse {
                ServiceLifecycleError::AddressInUse
            } else {
                ServiceLifecycleError::Bind {
                    reason: error.to_string(),
                }
            }
        })?;
        self.health
            .ready()
            .await
            .map_err(|error| ServiceLifecycleError::Bind {
                reason: error.to_string(),
            })?;

        let background = CancellationToken::new();
        let handles: Vec<_> = self
            .tasks
            .into_iter()
            .map(|task| tokio::spawn(task(background.clone())))
            .collect();

        let ingress_for_server = self.ingress.clone();
        let router = self.router.clone();
        let server = tokio::spawn(async move {
            let result = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = ingress_for_server.cancelled().await;
                })
                .await;
            if let Err(error) = result {
                tracing::error!(error = %error, "octog HTTP server failed");
            }
        });

        shutdown.cancelled().await;
        // Background tasks and the HTTP server share one deadline: a task that ignores its
        // token must not keep the process alive past the configured bound. The hooks reuse
        // that deadline unless a forced stop consumed it (see below).
        let deadline = tokio::time::Instant::now() + self.shutdown_timeout;
        self.ingress.cancel();
        background.cancel();
        let mut exceeded = false;
        let mut aborted: Vec<(usize, tokio::task::JoinHandle<()>)> = Vec::new();
        let mut server_aborted = false;
        for (index, mut handle) in handles.into_iter().enumerate() {
            if tokio::time::timeout_at(deadline, &mut handle)
                .await
                .is_err()
            {
                tracing::error!(
                    task = index,
                    "background task exceeded the shutdown deadline; aborting it"
                );
                handle.abort();
                aborted.push((index, handle));
                exceeded = true;
            }
        }
        let mut server = server;
        if tokio::time::timeout_at(deadline, &mut server)
            .await
            .is_err()
        {
            tracing::error!("HTTP server exceeded the shutdown deadline; aborting it");
            server.abort();
            server_aborted = true;
            exceeded = true;
        }

        // After a forced stop every remaining stage gets its own bounded budget, so a stage
        // that cannot finish (a task blocked in user code) cannot starve the next one:
        // shutdown stays bounded by three times the timeout (stop, cancellation drain, hooks).
        let fresh = |exceeded: bool| {
            if exceeded {
                tokio::time::Instant::now() + self.shutdown_timeout
            } else {
                deadline
            }
        };
        // `abort()` only schedules cancellation: the task stops at its next yield and runs
        // its destructors afterwards. Wait for every aborted handle so a hook never releases
        // a resource a task is still dropping.
        let drain_deadline = fresh(exceeded);
        for (index, mut handle) in aborted {
            if tokio::time::timeout_at(drain_deadline, &mut handle)
                .await
                .is_err()
            {
                tracing::error!(
                    task = index,
                    "aborted background task did not finish within the drain budget"
                );
                exceeded = true;
            }
        }
        if server_aborted
            && tokio::time::timeout_at(drain_deadline, &mut server)
                .await
                .is_err()
        {
            tracing::error!("aborted HTTP server did not finish within the drain budget");
            exceeded = true;
        }
        let hooks = self.hooks;
        let hooks_deadline = fresh(exceeded);
        let completed = tokio::time::timeout_at(hooks_deadline, async {
            for hook in &hooks {
                hook.shutdown().await;
            }
        })
        .await;
        if completed.is_err() {
            tracing::error!("shutdown hook exceeded the shutdown deadline");
            exceeded = true;
        }
        if exceeded {
            return Err(ServiceLifecycleError::ShutdownTimeout);
        }
        Ok(())
    }
}

/// Storage-backed readiness check.
pub struct StorageReadiness {
    probe: Box<dyn Fn() -> BoxFuture<'static, Result<(), StorageError>> + Send + Sync>,
}

impl std::fmt::Debug for StorageReadiness {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StorageReadiness")
            .finish_non_exhaustive()
    }
}

impl StorageReadiness {
    /// Compatibility fallback for callers with only a task manager.
    ///
    /// Each check loads the entire task history through [`TaskManagement::list_tasks`].
    /// Its memory and latency grow with the number of tasks. Production services
    /// must use [`Self::from_probe`] with a bounded storage query.
    #[deprecated(
        note = "loads every task on each check, use StorageReadiness::from_probe with a bounded query"
    )]
    pub fn new(task_manager: Arc<dyn TaskManagement>) -> Self {
        Self::from_probe(move || {
            let manager = task_manager.clone();
            async move {
                manager
                    .list_tasks()
                    .await
                    .map(|_| ())
                    .map_err(|error| match error {
                        crate::contracts::errors::TaskError::Storage(storage) => storage,
                        other => StorageError::Unavailable {
                            reason: other.to_string(),
                        },
                    })
            }
        })
    }

    /// Builds a readiness check that runs the supplied probe on each request.
    /// The caller must bound the query independently of history size. The persistent
    /// service checks the task columns and decodes at most one row per request.
    pub fn from_probe<F, Fut>(probe: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), StorageError>> + Send + 'static,
    {
        Self {
            probe: Box::new(move || Box::pin(probe())),
        }
    }
}

#[async_trait::async_trait]
impl ServiceHealth for StorageReadiness {
    async fn ready(&self) -> Result<(), StorageError> {
        (self.probe)().await
    }
}
