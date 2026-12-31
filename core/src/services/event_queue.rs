//! Durable plugin-event delivery queue backed by **apalis-postgres**
//! (`apalis.jobs` table). Producers push one job per (event, subscriber) via
//! [`PostgresStorage::push`]; any number of core consumers (multiple replicas,
//! restarts) drain it through a real apalis `Worker` — locking, retries with
//! backoff, and abandoned-task recovery are all handled by apalis, so events
//! are never dropped and work spreads across consumers automatically.

use apalis::prelude::*;
use apalis_postgres::{Config as ApalisConfig, PostgresStorage};
use serde::{Deserialize, Serialize};
// apalis-postgres 1.2 is built on sqlx 0.9, which is also the core's sqlx
// version — its PgPool is the same type as the core's main pool.
use apalis_postgres::PgPool;

use crate::services::plugins::PluginRequestIdentity;

/// One queued plugin event delivery — this is the apalis job payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedEvent {
    pub event_type: String,
    pub payload: serde_json::Value,
    pub slug: String,
    pub install_id: i64,
    pub deployment_id: String,
    pub identity: PluginRequestIdentity,
}

#[derive(Debug, Clone)]
pub struct QueuedEventSubscriber {
    pub slug: String,
    pub install_id: i64,
    pub deployment_id: String,
    pub identity: PluginRequestIdentity,
}

/// Queue name used in `apalis.jobs.job_type` (via apalis `Config::queue`).
pub const EVENT_QUEUE: &str = "plugin_events";

/// Build the shared apalis storage for `QueuedEvent` jobs.
pub fn storage(pool: &PgPool) -> PostgresStorage<QueuedEvent> {
    // note: `pool` here is apalis-postgres's own sqlx-0.9 PgPool.
    let config = ApalisConfig::default()
        .queue(EVENT_QUEUE)
        .batch_size(50)
        .lock_tasks(true);
    PostgresStorage::new(pool).with_config(config)
}

/// Enqueue one job per matching subscriber. Called from the item-CRUD hooks.
pub async fn enqueue(
    pool: &PgPool,
    event_type: &str,
    payload: &serde_json::Value,
    subscribers: &[QueuedEventSubscriber],
) -> Result<u64, apalis_core::backend::TaskSinkError<apalis_postgres::Error>> {
    let mut storage = storage(pool);
    let mut inserted = 0u64;
    for sub in subscribers {
        storage
            .push(QueuedEvent {
                event_type: event_type.to_string(),
                payload: payload.clone(),
                slug: sub.slug.clone(),
                install_id: sub.install_id,
                deployment_id: sub.deployment_id.clone(),
                identity: sub.identity.clone(),
            })
            .await?;
        inserted += 1;
    }
    Ok(inserted)
}


