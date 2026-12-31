mod controllers;
mod migrations;
mod services;
mod utils;

use anyhow::Result;
use axum::{Router, middleware};
use std::sync::Arc;

use tokio::sync::{Mutex, RwLock};
use tracing::Level;
use tracing_subscriber::EnvFilter;

mod app;
mod platform;

mod middelware;
use crate::{
    app::app_controller,
    migrations::{app_migrations::run_app_migrations, system_migrations::run_system_migrations},
    platform::platform_controller,
    services::{
        app_state::AppState,
        auth::AuthService,
        cache::{SystemCache, in_memory::InMemoryCache, redis::RedisCache},
        collections::schema::SchemaService,
        config::get_config,
        context::{AppContext, RequestSource},
        hooks::{
            HookContext, MultiEventBus, systemhooks::setup_system_hooks,
            types::lifecycle::CoreLoaded,
        },
        plugin_platform,
        postgres::inspector::DatabaseSchema,
        versions::service::VersionsService,
    },
};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive(Level::INFO.into()))
        .with_writer(utils::logging::SplitWriter)
        .init();
    let config = get_config();
    let database_pool = services::postgres::pool::setup_pool(&config).await?;
    let pool_for_shutdown = database_pool.clone();

    run_system_migrations(&database_pool).await;
    run_app_migrations(&database_pool).await;

    let event_bus = Arc::new(MultiEventBus::new());
    let bus_clone = Arc::clone(&event_bus);

    let cache = if config.cache_strategy == "redis" {
        SystemCache::Redis(RedisCache::new().await)
    } else {
        SystemCache::InMemory(InMemoryCache::new())
    };
    let kv_cache = SystemCache::kv_from_env(cache.clone()).await;

    let file_storage = services::files::build_file_storage(&config).await;

    let platform = plugin_platform::build_platform(Arc::clone(&database_pool), &config).await?;

    // Activity-log async channel: hooks send entries here, a background writer
    // batch-inserts them. On a full channel, entries spill to a file.
    let (log_tx, log_rx) =
        tokio::sync::mpsc::channel::<services::activity_logs::ActivityLogEntry>(1024);
    let spill_path = std::path::Path::new("./activity-log-spill.jsonl");
    let spill_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(spill_path)
        .unwrap_or_else(|e| {
            tracing::warn!(
                "could not open activity-log spill file {}: {}",
                spill_path.display(),
                e
            );
            // Fall back to a sink file in /tmp so the channel still works
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("/tmp/alcedo-activity-log-spill.jsonl")
                .expect("cannot open spill file")
        });
    let activity_log_tx =
        services::activity_logs::ActivityLogChannel::new(log_tx, Arc::new(Mutex::new(spill_file)));

    let state = AppState {
        database_pool,
        database_schema: Arc::new(RwLock::new(DatabaseSchema::new())),
        event_bus,
        config,
        cache,
        kv_cache,
        file_storage,
        schema_cache_gen: Arc::new(Mutex::new(String::new())),
        schema_cache_last_save: Arc::new(std::sync::Mutex::new(None)),
        schema_dirty_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        schema_refreshed_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        platform,
        route_map: Arc::new(RwLock::new(services::app_state::RouteMapState::default())),
        activity_log_tx,
    };

    let log_shutdown = Arc::new(tokio::sync::Notify::new());
    let log_writer = services::activity_logs::spawn_log_writer(
        state.clone(),
        log_rx,
        100,
        std::time::Duration::from_secs(5),
        Arc::clone(&log_shutdown),
    );

    state.refresh_schema().await;

    // Seed the route map cache from the DB so the first request doesn't wait
    // for the staleness window.
    {
        let service = services::route_mappings::RouteMappingsService::new(&state);
        if let Err(e) = service.sync_cache().await {
            tracing::warn!("[ROUTEMAP] Initial cache sync failed: {}", e);
        }
    }

    // Plugin log retention: sweep hourly (first tick is immediate).
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60 * 60));
            loop {
                interval.tick().await;
                services::plugin_logs::prune_plugin_logs(&state).await;
            }
        });
    }

    // Plugin crash recovery: watch platform events and restart crashed
    // containers with exponential backoff. The platform decides whether
    // it has an event stream (Docker does, Mock does not).
    {
        let platform = state.platform.clone();
        tokio::spawn(async move {
            platform.watch_events().await;
        });
    }

    SchemaService::refresh_all_meta(&state).await?;
    VersionsService::new(&state).ensure_default().await?;
    services::registries::RegistriesService::new(&state)
        .ensure_default()
        .await?;

    services::system_plugins::bootstrap(&state).await;

    // Converge the platform with the DB: every enabled dynamic install should
    // have a live deployment. The manifest bootstrap above covers system
    // plugins; this sweep catches normal (app-scoped) installs and anything
    // the bootstrap could not bring up.
    services::plugins::ensure_running_installs(&state).await;

    AuthService::new(&state, &AppContext::system(RequestSource::API))
        .ensure_root_developer_token()
        .await?;

    setup_system_hooks(bus_clone).await;

    {
        let app_context = AppContext::system(services::context::RequestSource::Inspector);
        let mut event = CoreLoaded {};
        let mut transaction = state.database_pool.begin().await?;
        let hook_context = HookContext {
            context: app_context,
            state: state.clone(),
            tx: Some(&mut transaction),
        };
        state
            .event_bus
            .trigger("core.loaded", &mut event, hook_context)
            .await;
        transaction.commit().await?;
    }

    if let Err(e) = apalis_postgres::PostgresStorage::<()>::setup(&state.database_pool).await {
        tracing::error!("[EVENTS] apalis schema setup failed: {e}");
    }
    tokio::spawn(services::event_forwarder::run_queue_consumer(state.clone()));

    let listen_address = format!("{}:{}", state.config.listen_ip, state.config.listen_port);

    // Build the proxy router separately so the route-alias fallback can
    // re-dispatch rewritten requests to it. We need two copies: one merged
    // into the main router (with state) and one state-resolved copy for the
    // fallback to call via oneshot.
    let proxy_router = controllers::proxy::proxy_controller();
    let proxy_router_for_fallback = proxy_router
        .clone()
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            state.config.max_proxy_body_size,
        ))
        .with_state(state.clone());

    let cors_origins = &state.config.security_headers.cors_origins;
    let cors = if cors_origins == "*" {
        tower_http::cors::CorsLayer::permissive()
    } else {
        let origins: Vec<axum::http::HeaderValue> = cors_origins
            .as_str()
            .split(',')
            .filter_map(|o| {
                let trimmed = o.trim();
                if trimmed.is_empty() || trimmed == "null" || trimmed == "undefined" {
                    None
                } else {
                    trimmed.parse::<axum::http::HeaderValue>().ok()
                }
            })
            .collect();
        tower_http::cors::CorsLayer::new()
            .allow_origin(origins)
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::PUT,
                axum::http::Method::PATCH,
                axum::http::Method::DELETE,
                axum::http::Method::OPTIONS,
            ])
            .allow_headers([
                axum::http::header::CONTENT_TYPE,
                axum::http::header::AUTHORIZATION,
                axum::http::header::HeaderName::from_static("x-request-id"),
                axum::http::header::HeaderName::from_static("x-app"),
                axum::http::header::HeaderName::from_static("x-version"),
            ])
    };
    let api_router = Router::new()
        .nest("/health", controllers::health::health_controller())
        .nest("/api/app", app_controller())
        .nest("/api/platform", platform_controller())
        .nest("/api/dev", controllers::dev::dev_controller())
        .nest("/api/docs", controllers::docs::docs_controller())
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            state.config.max_request_body_size,
        ));

    let proxy_router = proxy_router.layer(tower_http::limit::RequestBodyLimitLayer::new(
        state.config.max_proxy_body_size,
    ));

    let app = Router::new()
        .merge(api_router)
        .merge(controllers::registry_proxy::registry_proxy_controller())
        .merge(proxy_router)
        .fallback(middelware::route_alias::route_alias_fallback(
            state.clone(),
            proxy_router_for_fallback,
        ))
        .layer(cors)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            middelware::security_headers::security_headers_middleware,
        ))
        .layer(middleware::from_fn(middelware::log::log_request))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            middelware::host_calls::record_host_calls,
        ))
        .layer(middleware::from_fn(middelware::request_id::add_request_id))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            middelware::rate_limit::rate_limit_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            middelware::schema_cache::load_schema,
        ))
        .with_state(state);

    println!("🚀 Listening on {listen_address}");
    let listener = tokio::net::TcpListener::bind(listen_address).await.unwrap();

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .unwrap();

    // Drain the activity-log channel so queued entries are flushed before
    // exit. Capped well under the K8s terminationGracePeriodSeconds (30s
    // default) so a stuck DB cannot delay SIGKILL.
    tracing::info!("shutdown: draining activity log writer");
    log_shutdown.notify_one();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(25), log_writer).await;
    pool_for_shutdown.close().await;
    tracing::info!("shutdown: complete");

    Ok(())
}

/// Resolves on SIGINT, SIGTERM, or SIGQUIT — the same set v1 handles
/// (`core/bins/src/bin/k8s.rs`), so `docker stop` / K8s pod termination
/// trigger a graceful drain.
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut term = signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
    let mut quit = signal(SignalKind::quit()).expect("failed to install SIGQUIT handler");

    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("received SIGINT"),
        _ = term.recv() => tracing::info!("received SIGTERM"),
        _ = quit.recv() => tracing::info!("received SIGQUIT"),
    }
}
