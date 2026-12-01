use crate::utils::sql;
use serde_json::Value;

use crate::{
    AppState, item_map,
    services::{
        context::{AppContext, RequestSource},
        errors::AlcedoError,
        items::{query::Query, service::ItemsService},
        registry_client::normalize_registry_base,
    },
};

const COLLECTION: &str = "alcedocore_registries";
const SYSTEM_REGISTRY_NAME: &str = "AlcedoSystemPlugins";
const LOCAL_REGISTRY_NAME: &str = "local";

pub struct RegistriesService<'a> {
    app_state: &'a AppState,
}

impl RegistriesService<'_> {
    pub fn new(state: &AppState) -> RegistriesService<'_> {
        RegistriesService { app_state: state }
    }

    /// Ensure the two built-in registries exist.
    ///
    /// - `id = 0` **AlcedoSystemPlugins** (empty URL): the pass-through default for
    ///   bare/Docker-Hub-style image refs. Forced to id 0 so it stays the lowest-id
    ///   default (serial inserts start at 1).
    /// - **local** from `LOCAL_REGISTRY_URL`: the pull/push target. Seeded whenever a
    ///   `local` row is absent, so it still appears on a DB that only has the system
    ///   row. Idempotent across restarts.
    pub async fn ensure_default(&self) -> Result<(), AlcedoError> {
        let context = AppContext::system(RequestSource::API);
        let collection = COLLECTION.to_string();

        let schema = context.schema_name();
        // The system registry (id 0) is the pass-through default for bare image
        // refs. By default it has an empty URL, so the daemon resolves those
        // against Docker Hub. `SYSTEM_REGISTRY_URL` / `SYSTEM_REGISTRY_PULL_URL`
        // let a deployment point it at its own registry (e.g. the compose-local
        // one) instead; the row is upserted so a changed env value takes effect
        // on restart.
        let system_url = std::env::var("SYSTEM_REGISTRY_URL").unwrap_or_default();
        let system_pull_url = std::env::var("SYSTEM_REGISTRY_PULL_URL").unwrap_or_default();
        sql::query(&format!(
            "INSERT INTO {schema}.alcedocore_registries (id, name, url, pull_url, auth_type) \
             VALUES (0, '{SYSTEM_REGISTRY_NAME}', $1, $2, 'none') \
             ON CONFLICT (id) DO UPDATE SET url = EXCLUDED.url, pull_url = EXCLUDED.pull_url"
        ))
        .bind(&system_url)
        .bind(&system_pull_url)
        .execute(self.app_state.database_pool.as_ref())
        .await?;

        let reader = ItemsService::new(self.app_state, &context, &collection);
        let existing = reader
            .read_items_by_query(Query {
                fields: vec!["id".to_string()],
                limit: 0,
                ..Query::eq("name", Value::String(LOCAL_REGISTRY_NAME.to_string()))
            })
            .await?;
        if !existing.is_empty() {
            let mut writer = ItemsService::new(self.app_state, &context, &collection);
            writer
                .update_items_by_query(
                    &mut Query::eq("name", Value::String(LOCAL_REGISTRY_NAME.to_string())),
                    item_map! { "pull_url" => self.app_state.config.host_url.clone() },
                    &mut None,
                )
                .await?;
            return Ok(());
        }

        let url = normalize_registry_base(&self.app_state.config.local_registry_url);
        let map = item_map! {
            "name" => LOCAL_REGISTRY_NAME,
            "url" => url,
            "pull_url" => self.app_state.config.host_url.clone(),
            "auth_type" => "none",
        };

        let mut writer = ItemsService::new(self.app_state, &context, &collection);
        writer.create_many(vec![map], &mut None).await?;

        tracing::info!("[REGISTRIES] Seeded 'local' registry from LOCAL_REGISTRY_URL");
        Ok(())
    }
}
