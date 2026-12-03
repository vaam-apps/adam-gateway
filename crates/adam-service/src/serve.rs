//! Serve a router until the process is told to stop, then drain.
//!
//! `cratestack_service::run` serves until the process is killed and never drains; a rolling
//! update would cut in-flight requests, which for commerce can be a settlement call mid-commit.

use std::net::SocketAddr;

use axum::Router;

use crate::telemetry;

/// Resolves on SIGTERM (what Kubernetes sends) or Ctrl-C.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "could not install the Ctrl-C handler");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(error) => {
                tracing::error!(%error, "could not install the SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received, draining");
}

/// Bind `addr` and serve `router` with request tracing (and W3C trace-context extraction) until
/// [`shutdown_signal`] fires.
pub async fn serve(router: Router, addr: SocketAddr) -> std::io::Result<()> {
    serve_until(router, addr, shutdown_signal()).await
}

/// [`serve`], with the stop condition supplied by the caller (tests use a oneshot).
pub async fn serve_until(
    router: Router,
    addr: SocketAddr,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "listening");
    serve_listener(router, listener, shutdown).await
}

/// Serve on an already bound listener (lets a test bind port 0 and read the address back).
pub async fn serve_listener(
    router: Router,
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let router = router
        .layer(axum::middleware::from_fn(telemetry::record_http_metrics))
        .layer(telemetry::request_tracing());
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}
