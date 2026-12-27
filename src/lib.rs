//! `snodra-catalog`: Snodra Server's schema catalogue add-on. It connects to every hub like any
//! service (the library's hub client, service `snodra-catalog`), handles the reserved types
//! `snodra.catalog.*` ([`handlers`], [`messages`]) and keeps the history of every contract the hubs
//! record, the compatibility policies, the lifecycle (deprecation, retirement) and the audit in
//! PostgreSQL ([`store`]). Each new document version is checked against the recorded ones under
//! its type's policy ([`compat`]).

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use snodra_messaging::{Config, MessagingError, SnodraMessaging};
use tokio_util::sync::CancellationToken;

pub mod cli;
pub mod compat;
pub mod export;
pub mod handlers;
pub mod health;
pub mod messages;
pub mod proto;
pub mod settings;
pub mod store;
pub mod telemetry;

pub use handlers::handlers;
pub use settings::{SERVICE, Settings};
pub use store::Store;

/// How often the audit entries past their retention are deleted.
pub const PURGE_PERIOD: Duration = Duration::from_secs(3600);
/// How often the health service's status follows the hub connections and the database.
const READINESS_PERIOD: Duration = Duration::from_millis(500);

/// Runs the add-on until `shutdown` on `store`: registers the reserved types with every hub of
/// `config`, serves the health service, purges the audit hourly.
pub async fn serve(
    config: Config,
    settings: Settings,
    store: Store,
    shutdown: impl Future<Output = ()>,
) -> Result<(), MessagingError> {
    if config.service_name != SERVICE {
        return Err(MessagingError::InvalidMessage(format!(
            "the catalogue registers as {SERVICE}, not {}",
            config.service_name.chars().take(128).collect::<String>()
        )));
    }
    for name in &settings.unknown {
        tracing::warn!(variable = %name, "unknown SNODRA_CATALOG_* variable: not read");
    }
    let stop = CancellationToken::new();
    let health = match settings.health_listen {
        Some(addr) => Some(health::serve(addr, stop.clone()).await?),
        None => None,
    };
    let started = async {
        handlers(SnodraMessaging::builder(config).await?, store.clone())
            .start()
            .await
    };
    let app = match started.await {
        Ok(app) => Arc::new(app),
        Err(e) => {
            stop.cancel();
            return Err(e);
        }
    };
    tracing::info!(
        instance = app.instance_id(),
        enforcement = ?settings.enforcement,
        default_policy = %settings.default_policy,
        "catalogue started"
    );
    let mut tasks = Vec::new();
    if let Some(retention) = settings.audit_retention() {
        let (store, stop) = (store.clone(), stop.clone());
        tasks.push(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(PURGE_PERIOD);
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    _ = ticker.tick() => {
                        match store.purge_audit(chrono::Utc::now() - retention).await {
                            Ok(0) => {}
                            Ok(n) => tracing::info!(deleted = n, "audit entries past their retention deleted"),
                            Err(e) => tracing::warn!(error = %e, "audit purge failed"),
                        }
                    }
                }
            }
        }));
    }
    if let Some(health) = &health {
        let (app, health, stop, store) = (
            Arc::clone(&app),
            health.clone(),
            stop.clone(),
            store.clone(),
        );
        tasks.push(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(READINESS_PERIOD);
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    _ = ticker.tick() => {
                        let serving = !app.hub_ids().is_empty() && store.ping().await;
                        health.set(serving).await;
                    }
                }
            }
        }));
    }
    shutdown.await;
    tracing::info!("catalogue stopping");
    stop.cancel();
    if let Some(health) = &health {
        health.set(false).await;
    }
    for task in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }
    match Arc::try_unwrap(app) {
        Ok(app) => app.shutdown().await,
        Err(_) => tracing::warn!("the messaging is still shared at shutdown"),
    }
    if let Some(health) = health {
        health.stopped().await;
    }
    tracing::info!("catalogue stopped");
    Ok(())
}

/// `serve` on the database `settings` name (migrations run first).
pub async fn run(
    config: Config,
    settings: Settings,
    shutdown: impl Future<Output = ()>,
) -> Result<(), MessagingError> {
    let store = Store::connect(
        settings.database_url.expose(),
        settings.default_policy,
        settings.enforcement,
    )
    .await
    .map_err(|e| MessagingError::Storage(format!("the catalogue's database: {e}")))?;
    serve(config, settings, store, shutdown).await
}

/// Ctrl-C or SIGTERM.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %e, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    futures::future::select(ctrl_c.boxed(), terminate.boxed()).await;
}

/// The address the `--health-check` probe asks: the health listener's port on the loopback.
pub fn probe_address(listen: SocketAddr) -> SocketAddr {
    let ip = if listen.ip().is_unspecified() {
        match listen {
            SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        }
    } else {
        listen.ip()
    };
    SocketAddr::new(ip, listen.port())
}
