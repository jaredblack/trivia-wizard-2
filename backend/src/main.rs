use std::time::Duration;

use axum::{Router, routing::get};
use log::*;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::mpsc,
};
use tokio_tungstenite::tungstenite::Result;
use tower_http::cors::{Any, CorsLayer};

use backend::{
    auth,
    heartbeat::HeartbeatConfig,
    infra::{self, ServiceDiscovery},
    persistence::PersistenceClient,
    server::start_ws_server,
    timer::ShutdownTimer,
};
use std::sync::Arc;

const SHUTDOWN_MINS: u64 = 30;

async fn health_check() -> &'static str {
    "OK"
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();
    env_logger::init();
    info!("Starting Trivia Wizard 2 backend");

    // ECS sends SIGTERM when it stops the task. Listen from the start, so a stop
    // during startup still gets the DNS cleanup below.
    let mut sigterm = signal(SignalKind::terminate())?;

    let registration = if infra::is_local() {
        info!("Running locally, skipping AWS service setup...");
        None
    } else {
        info!("Running in ECS Fargate. Setting up service discovery...");
        let hosted_zone_id =
            std::env::var("ROUTE53_HOSTED_ZONE_ID").expect("ROUTE53_HOSTED_ZONE_ID must be set");
        let service_discovery = ServiceDiscovery::new(
            "TriviaWizardServer".to_string(),
            hosted_zone_id,
            "ws-origin.trivia.jarbla.com.".to_string(),
        )
        .await?;

        let public_ip = service_discovery.register().await?;
        Some((service_discovery, public_ip))
    };

    let (shutdown_tx, mut shutdown_rx) = mpsc::channel(1);

    let ws_listener = TcpListener::bind("0.0.0.0:80").await?;
    let timer = ShutdownTimer::new(shutdown_tx.clone(), Duration::from_secs(SHUTDOWN_MINS * 60));
    let validator: Arc<dyn auth::JwtValidator> = if infra::is_local() {
        Arc::new(auth::LocalDevValidator)
    } else {
        auth::create_validator_from_env()
    };
    let persistence = Arc::new(PersistenceClient::new().await);
    let ws_server = start_ws_server(
        ws_listener,
        timer,
        validator,
        persistence,
        HeartbeatConfig::default(),
    );

    let health_app = Router::new()
        .route("/health", get(health_check))
        .layer(CorsLayer::new().allow_origin(Any));

    let health_listener = TcpListener::bind("0.0.0.0:8080").await.unwrap();

    tokio::select! {
        _ = ws_server => {
            info!("WS server task finished");
        },
        _ = axum::serve(health_listener, health_app) => {
            info!("Health check server task finished");
        },
        _ = shutdown_rx.recv() => {
            info!("Shutting down...");
        },
        _ = sigterm.recv() => {
            info!("Asked to stop by ECS, shutting down...");
        }
    }

    if let Some((service_discovery, public_ip)) = registration
        && let Err(e) = service_discovery.deregister(&public_ip).await
    {
        // Expected if a newer server has already taken over the record.
        warn!("Couldn't park the DNS record: {e:?}");
    }

    Ok(())
}
