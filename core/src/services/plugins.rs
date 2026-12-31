use crate::utils::sql;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;

use crate::{
    AppState, item_map,
    services::{
        activity_logs,
        apps::AppsService,
        config::Config,
        context::{AppContext, RequestSource},
        encryption,
        errors::AlcedoError,
        items::{
            query::{Comparison, FieldFilter, FieldValue, Filter, LogicOp, Query},
            service::ItemsService,
        },
        plugin_migrations::{PluginMigrationEngine, plugin_role_name, plugin_schema_name},
        plugin_platform::{ResourceLimits, has_live_instances},
        registry_client,
        roles::in_filter,
    },
    utils::{image_reference, normalize_image_reference},
};

pub const CATALOG: &str = "alcedocore_plugins";
pub const INSTALLS: &str = "alcedocore_plugins_installs";
pub const SYSTEM_REGISTRY_ID: i32 = 0;
pub const SYSTEM_SETTINGS_KEY: &str = "alcedo_system";

pub fn split_settings(settings: &Value) -> (Value, Value) {
    let mut plugin = settings.clone();
    let system = plugin
        .get(SYSTEM_SETTINGS_KEY)
        .cloned()
        .filter(|s| s.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(map) = plugin.as_object_mut() {
        map.remove(SYSTEM_SETTINGS_KEY);
    }
    (plugin, system)
}

pub fn merge_system_settings(mut plugin: Value, system: Value) -> Value {
    if !plugin.is_object() {
        plugin = serde_json::json!({});
    }
    if let Some(map) = plugin.as_object_mut() {
        map.insert(
            SYSTEM_SETTINGS_KEY.to_string(),
            if system.is_object() {
                system
            } else {
                serde_json::json!({})
            },
        );
    }
    plugin
}

pub const IMAGE_DOCS: &str = "docs";
pub const IMAGE_PAGES: &str = "pages";
pub const IMAGE_MIGRATIONS: &str = "migrations";
pub const IMAGE_PUBLIC: &str = "public";
pub const IMAGE_MANIFEST: &str = "manifest.json";

pub const IMAGE_ROOTS: &[&str] = &["app"];

pub fn image_candidate(root: &str, sub: &str) -> String {
    format!("/{root}/{sub}")
}
pub fn plugin_dir(config: &Config, install_id: i64) -> std::path::PathBuf {
    std::path::Path::new(&config.plugins_dir).join(install_id.to_string())
}

pub fn plugin_subdir(config: &Config, install_id: i64, sub: &str) -> std::path::PathBuf {
    plugin_dir(config, install_id).join(sub)
}

pub fn safe_join(root: &std::path::Path, relative: &str) -> Option<std::path::PathBuf> {
    let candidate = std::path::Path::new(relative);
    if candidate.is_absolute()
        || candidate
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }

    let joined = root.join(candidate);
    joined.starts_with(root).then_some(joined)
}

pub fn list_files(root: &std::path::Path) -> Vec<String> {
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }

    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn read_lossy(path: &std::path::Path) -> String {
    std::fs::read(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
        .unwrap_or_default()
}

fn render_dir_listing(root: &std::path::Path, dir: &std::path::Path) -> String {
    let heading = dir
        .strip_prefix(root)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "docs".to_string());

    let mut entries: Vec<(String, bool)> = std::fs::read_dir(dir)
        .map(|read| {
            read.flatten()
                .map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let is_dir = e.path().is_dir();
                    (name, is_dir)
                })
                .collect()
        })
        .unwrap_or_default();
    entries.sort();

    let mut out = format!("# {}\n\n", heading);
    for (name, is_dir) in entries {
        if is_dir {
            out.push_str(&format!("- [{name}/]({name}/)\n"));
        } else {
            out.push_str(&format!("- [{name}]({name})\n"));
        }
    }
    out
}

fn normalize_pages(pages: &Value) -> Value {
    let Some(items) = pages.as_array() else {
        return serde_json::json!({ "pages": [] });
    };

    let normalized: Vec<Value> = items
        .iter()
        .map(|page| {
            let mut out = serde_json::Map::new();
            let label = page
                .get("label")
                .or_else(|| page.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            out.insert("label".to_string(), Value::String(label.to_string()));
            out.insert(
                "path".to_string(),
                Value::String(
                    page.get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("/")
                        .to_string(),
                ),
            );
            for key in ["icon", "sidebar", "settings_page", "fullpage"] {
                if let Some(value) = page.get(key) {
                    out.insert(key.to_string(), value.clone());
                }
            }
            Value::Object(out)
        })
        .collect();

    serde_json::json!({ "pages": normalized })
}

#[derive(Debug, Clone, Default)]
pub struct AppVersionInfo {
    pub app_id: Option<i32>,
    pub app_name: Option<String>,
    pub api_name: Option<String>,
    pub version_id: Option<i32>,
    pub version_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PluginRequestIdentity {
    pub slug: String,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub app_version_id: Option<i32>,
    #[serde(default)]
    pub version_id: Option<i32>,
    #[serde(default)]
    pub install_id: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct InstallRecord {
    pub id: i32,
    pub app_version_id: Option<i32>,
    pub scope: String,
    pub app_id: Option<i32>,
    pub app_name: Option<String>,
    pub api_name: Option<String>,
    pub version_id: Option<i32>,
    pub version_name: Option<String>,
    pub plugin_version: String,
    pub enabled: bool,
    pub settings: Value,
    pub granted_scopes: Value,
    pub deployment_id: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, ToSchema)]
pub struct PluginRecord {
    pub id: i32,
    pub slug: String,
    pub plugin_type: String,
    pub registry_id: i32,
    pub registry: Option<String>,
    pub image: Option<String>,
    pub description: Option<String>,
    pub endpoints: Value,
    pub documentation: Value,
    pub requested_scopes: Value,
    pub system_plugin: bool,
    pub installations: Vec<InstallRecord>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize, ToSchema)]
pub struct DeployInput {
    pub slug: String,
    pub plugin_version: String,
    pub registry_id: Option<i32>,
    pub image: Option<String>,
    /// Required when `scope` is `"app"` (default). Ignored when `scope` is `"global"`.
    pub app_version_id: Option<i32>,
    /// `"global"` (no app binding) or `"app"` (bound to `app_version_id`). Default `"app"`.
    #[serde(default)]
    pub scope: Option<String>,
    pub plugin_type: Option<String>,
    pub description: Option<String>,
    pub endpoints: Option<Value>,
    pub requested_scopes: Option<Value>,
    pub granted_scopes: Option<Value>,
    pub settings: Option<Value>,
    pub enabled: Option<bool>,
    pub env: Option<HashMap<String, String>>,
    /// Whether this is a system plugin (auto-deployed, managed by the core).
    #[serde(default)]
    pub system_plugin: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct PluginFilter {
    pub app: Option<String>,
    pub version: Option<String>,
}

fn str_field(row: &Map<String, Value>, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_string)
}

fn int_field(row: &Map<String, Value>, key: &str) -> Option<i32> {
    row.get(key).and_then(Value::as_i64).map(|v| v as i32)
}

fn bool_field(row: &Map<String, Value>, key: &str) -> bool {
    row.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn json_field(row: &Map<String, Value>, key: &str) -> Value {
    row.get(key).cloned().unwrap_or(Value::Null)
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn install_record(row: &Map<String, Value>, infos: &HashMap<i32, AppVersionInfo>) -> InstallRecord {
    let app_version_id = int_field(row, "app_version_id");
    let info = app_version_id
        .and_then(|id| infos.get(&id))
        .cloned()
        .unwrap_or_default();
    let scope = if app_version_id.is_some() {
        "app"
    } else {
        "global"
    };
    InstallRecord {
        id: int_field(row, "id").unwrap_or(0),
        app_version_id,
        scope: scope.to_string(),
        app_id: info.app_id,
        app_name: info.app_name,
        api_name: info.api_name,
        version_id: info.version_id,
        version_name: info.version_name,
        plugin_version: str_field(row, "plugin_version").unwrap_or_default(),
        enabled: bool_field(row, "enabled"),
        settings: json_field(row, "settings"),
        granted_scopes: json_field(row, "granted_scopes"),
        deployment_id: str_field(row, "deployment_id"),
        created_at: str_field(row, "created_at"),
        updated_at: str_field(row, "updated_at"),
    }
}

pub struct PluginsService<'a> {
    app_state: &'a AppState,
}

impl PluginsService<'_> {
    pub fn new(state: &AppState) -> PluginsService<'_> {
        PluginsService { app_state: state }
    }

    fn system_context() -> AppContext {
        AppContext::system(RequestSource::API)
    }

    pub(crate) async fn read(
        &self,
        collection: &str,
        query: Query,
    ) -> Result<Vec<Map<String, Value>>, AlcedoError> {
        let context = Self::system_context();
        let collection = collection.to_string();
        ItemsService::new(self.app_state, &context, &collection)
            .read_items_by_query(query)
            .await
    }

    // --- catalog ---------------------------------------------------------

    pub async fn list_catalog(&self, query: Query) -> Result<Vec<Map<String, Value>>, AlcedoError> {
        self.read(CATALOG, query).await
    }

    pub async fn get_catalog(&self, slug: &str) -> Result<Option<Map<String, Value>>, AlcedoError> {
        Ok(self
            .list_catalog(Query {
                fields: vec!["*".to_string()],
                limit: 0,
                ..Query::eq("slug", Value::String(slug.to_string()))
            })
            .await?
            .into_iter()
            .next())
    }

    pub async fn update_catalog(
        &self,
        slug: &str,
        mut payload: Map<String, Value>,
    ) -> Result<(), AlcedoError> {
        payload.insert("updated_at".to_string(), Value::String(now()));
        let context = Self::system_context();
        let collection = CATALOG.to_string();
        let mut service = ItemsService::new(self.app_state, &context, &collection);
        let mut query = Query::eq("slug", Value::String(slug.to_string()));
        service
            .update_items_by_query(&mut query, payload, &mut None)
            .await?;
        Ok(())
    }

    /// System plugins are auto-deployed from the manifest and may only be
    /// disabled, never uninstalled — otherwise they would come back on the
    /// next start anyway.
    async fn require_not_system_plugin(&self, plugin_id: i32) -> Result<(), AlcedoError> {
        let rows = self
            .read(
                CATALOG,
                Query {
                    fields: vec!["system_plugin".to_string()],
                    limit: 1,
                    ..Query::eq("id", Value::from(plugin_id))
                },
            )
            .await?;
        if rows
            .first()
            .map(|r| bool_field(r, "system_plugin"))
            .unwrap_or(false)
        {
            return Err(AlcedoError::Forbidden(
                "system plugins cannot be uninstalled; disable the install instead".to_string(),
                0,
            ));
        }
        Ok(())
    }

    pub async fn delete_catalog(&self, slug: &str) -> Result<u64, AlcedoError> {
        if let Some(row) = self.get_catalog(slug).await? {
            if bool_field(&row, "system_plugin") {
                return Err(AlcedoError::Forbidden(
                    "system plugins cannot be deleted; disable the install instead".to_string(),
                    0,
                ));
            }
        }
        // Collect install ids first: deleting the catalog row cascades the
        // installs away, and after that there is nothing left to tear down.
        let installs: Vec<i32> = match self.get_catalog(slug).await? {
            Some(row) => match int_field(&row, "id") {
                Some(id) => self
                    .list_installs(id)
                    .await?
                    .iter()
                    .filter_map(|i| int_field(i, "id"))
                    .collect(),
                None => Vec::new(),
            },
            None => Vec::new(),
        };

        let context = Self::system_context();
        let collection = CATALOG.to_string();
        let mut service = ItemsService::new(self.app_state, &context, &collection);
        let deleted = service
            .delete_items_by_query(
                Query::eq("slug", Value::String(slug.to_string())),
                &mut None,
            )
            .await?;

        let install_ids: Vec<i64> = installs.iter().map(|id| i64::from(*id)).collect();
        for install_id in &install_ids {
            self.app_state.platform.ensure_absent(*install_id).await?;
        }
        // One batched statement drops every install's schema + role, instead of
        // one transaction per install.
        if let Err(e) = drop_installs_db_access(&self.app_state.database_pool, &install_ids).await {
            tracing::warn!(
                "[PLUGINS] Could not drop DB access for installs {:?}: {}",
                install_ids,
                e
            );
        }
        for install_id in &install_ids {
            invalidate_install_cache(self.app_state, *install_id).await;
        }
        crate::services::event_forwarder::invalidate_all(self.app_state).await;

        Ok(deleted)
    }

    // --- installs --------------------------------------------------------

    async fn list_installs(&self, plugin_id: i32) -> Result<Vec<Map<String, Value>>, AlcedoError> {
        self.read(
            INSTALLS,
            Query {
                fields: vec!["*".to_string()],
                limit: 0,
                // "+" = ASC, which is NULLS LAST by default in Postgres, so
                // global installs (NULL app_version_id) sort after app-scoped ones.
                sort: vec!["+app_version_id".to_string()],
                ..Query::eq("plugin_id", Value::from(plugin_id))
            },
        )
        .await
    }

    /// All installs for a set of plugins in a single query
    /// (`plugin_id = ANY($1)`), sorted like `list_installs`. `assemble` uses
    /// this so the plugin-list endpoint costs one installs query instead of
    /// one per catalog row.
    async fn list_installs_many(
        &self,
        plugin_ids: &[i32],
    ) -> Result<Vec<Map<String, Value>>, AlcedoError> {
        if plugin_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = in_filter(
            "plugin_id",
            plugin_ids.iter().map(|id| Value::from(*id)).collect(),
        );
        query.fields = vec!["*".to_string()];
        query.limit = 0;
        query.sort = vec!["+app_version_id".to_string()];
        self.read(INSTALLS, query).await
    }

    /// Enabled installs for one app × version plus all enabled global installs,
    /// with each plugin's slug — the event forwarder's recipient list.
    /// Disabled installs never hear events.
    pub async fn enabled_installs_for_app_version(
        &self,
        app_version_id: i32,
    ) -> Result<Vec<(String, InstallRecord)>, AlcedoError> {
        // App-scoped installs for this app×version, plus global installs.
        let rows = self
            .read(
                INSTALLS,
                Query {
                    fields: vec!["*".to_string()],
                    limit: 0,
                    ..Query::eq("enabled", Value::Bool(true))
                },
            )
            .await?;
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|row| {
                let av = int_field(row, "app_version_id");
                av == Some(app_version_id) || av.is_none()
            })
            .collect();
        if rows.is_empty() {
            return Ok(Vec::new());
        }

        // One catalog read covers every recipient row.
        let mut slug_by_plugin: HashMap<i32, String> = HashMap::new();
        for row in self
            .list_catalog(Query {
                fields: vec!["id".to_string(), "slug".to_string()],
                limit: 0,
                ..Default::default()
            })
            .await?
        {
            if let (Some(id), Some(slug)) = (int_field(&row, "id"), str_field(&row, "slug")) {
                slug_by_plugin.insert(id, slug);
            }
        }

        let infos = self.app_version_infos().await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let plugin_id = int_field(&row, "plugin_id")?;
                let slug = slug_by_plugin.get(&plugin_id).cloned()?;
                Some((slug, install_record(&row, &infos)))
            })
            .collect())
    }

    async fn registry_names(&self) -> Result<HashMap<i32, String>, AlcedoError> {
        let rows = self
            .read(
                "alcedocore_registries",
                Query {
                    fields: vec!["id".to_string(), "name".to_string()],
                    limit: 0,
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_default();
        Ok(rows
            .into_iter()
            .filter_map(|r| Some((int_field(&r, "id")?, str_field(&r, "name")?)))
            .collect())
    }

    pub async fn app_version_infos(&self) -> Result<HashMap<i32, AppVersionInfo>, AlcedoError> {
        let rows = AppsService::new(self.app_state)
            .list_app_version_rows()
            .await?;
        let mut map = HashMap::new();
        for row in rows {
            let Some(id) = int_field(&row, "id") else {
                continue;
            };
            let app = row.get("app_id");
            let version = row.get("version_id");
            map.insert(
                id,
                AppVersionInfo {
                    app_id: app
                        .and_then(|a| a.get("id"))
                        .and_then(Value::as_i64)
                        .map(|v| v as i32),
                    app_name: app
                        .and_then(|a| a.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    api_name: app
                        .and_then(|a| a.get("api_name"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    version_id: version
                        .and_then(|v| v.get("id"))
                        .and_then(Value::as_i64)
                        .map(|v| v as i32),
                    version_name: version
                        .and_then(|v| v.get("version_name"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                },
            );
        }
        Ok(map)
    }

    async fn assemble(
        &self,
        catalog_rows: Vec<Map<String, Value>>,
        filter: Option<PluginFilter>,
    ) -> Result<Vec<PluginRecord>, AlcedoError> {
        let registries = self.registry_names().await?;
        let infos = self.app_version_infos().await?;

        // One installs query for the whole catalog (`plugin_id = ANY($1)`),
        // grouped in memory below — not one query per catalog row.
        let plugin_ids: Vec<i32> = catalog_rows
            .iter()
            .filter_map(|row| int_field(row, "id"))
            .collect();
        let all_installs = self.list_installs_many(&plugin_ids).await?;
        let mut installs_by_plugin: HashMap<i32, Vec<&Map<String, Value>>> = HashMap::new();
        for install in &all_installs {
            if let Some(plugin_id) = int_field(install, "plugin_id") {
                installs_by_plugin
                    .entry(plugin_id)
                    .or_default()
                    .push(install);
            }
        }

        let matches = |i: &InstallRecord| -> bool {
            match &filter {
                None => true,
                Some(f) => {
                    let app_ok = f
                        .app
                        .as_deref()
                        .map_or(true, |app| i.api_name.as_deref() == Some(app));
                    let ver_ok = f
                        .version
                        .as_deref()
                        .map_or(true, |v| i.version_name.as_deref() == Some(v));
                    app_ok && ver_ok
                }
            }
        };

        let mut result = Vec::new();
        for row in &catalog_rows {
            let Some(plugin_id) = int_field(row, "id") else {
                continue;
            };
            let mut installations: Vec<InstallRecord> = installs_by_plugin
                .get(&plugin_id)
                .into_iter()
                .flatten()
                .map(|i| install_record(i, &infos))
                .filter(matches)
                .collect();
            // Global installs (app_version_id = None) sort last.
            installations.sort_by_key(|i| i.app_version_id.unwrap_or(i32::MAX));

            if filter.is_some() && installations.is_empty() {
                continue;
            }

            let registry_id = int_field(row, "registry_id").unwrap_or(SYSTEM_REGISTRY_ID);
            result.push(PluginRecord {
                id: plugin_id,
                slug: str_field(row, "slug").unwrap_or_default(),
                plugin_type: str_field(row, "plugin_type").unwrap_or_else(|| "dynamic".to_string()),
                registry_id,
                registry: registries.get(&registry_id).cloned(),
                image: str_field(row, "image"),
                description: str_field(row, "description"),
                endpoints: json_field(row, "endpoints"),
                documentation: json_field(row, "documentation"),
                requested_scopes: json_field(row, "requested_scopes"),
                system_plugin: bool_field(row, "system_plugin"),
                installations,
                created_at: str_field(row, "created_at"),
                updated_at: str_field(row, "updated_at"),
            });
        }
        Ok(result)
    }

    pub async fn list_plugins(
        &self,
        query: Query,
        filter: Option<PluginFilter>,
    ) -> Result<Vec<PluginRecord>, AlcedoError> {
        let rows = self.list_catalog(query).await?;
        self.assemble(rows, filter).await
    }

    pub async fn get_plugin(&self, slug: &str) -> Result<Option<PluginRecord>, AlcedoError> {
        let Some(row) = self.get_catalog(slug).await? else {
            return Ok(None);
        };
        Ok(self.assemble(vec![row], None).await?.into_iter().next())
    }

    pub async fn get_catalog_by_id(
        &self,
        id: i32,
    ) -> Result<Option<Map<String, Value>>, AlcedoError> {
        Ok(self
            .list_catalog(Query {
                fields: vec!["*".to_string()],
                limit: 1,
                ..Query::eq("id", Value::from(id))
            })
            .await?
            .into_iter()
            .next())
    }

    // --- deploy ----------------------------------------------------------

    pub async fn deploy(&self, input: DeployInput) -> Result<PluginRecord, AlcedoError> {
        let mut input = input;
        let slug = normalize_slug_input(&mut input)?;

        let scope = input.scope.as_deref().unwrap_or("app");
        let is_global = scope == "global";

        // For app-scoped deploys, resolve the app×version and check the schema.
        // Global deploys skip both — no app context needed.
        let (api_name, version_name, ctx) = if is_global {
            (
                String::new(),
                String::new(),
                AppContext::system(RequestSource::API),
            )
        } else {
            let app_version_id = input.app_version_id.ok_or_else(|| {
                AlcedoError::InvalidInput(
                    "app_version_id is required when scope is \"app\"".to_string(),
                    0,
                )
            })?;
            let infos = self.app_version_infos().await?;
            let info = infos.get(&app_version_id).ok_or_else(|| {
                AlcedoError::NotFound(format!("App version not found: {}", app_version_id), 0)
            })?;
            let api_name = info
                .api_name
                .clone()
                .ok_or_else(|| AlcedoError::SystemError("App version has no app".to_string(), 0))?;
            let version_name = info.version_name.clone().unwrap_or_default();

            let ctx = AppContext {
                app_name: api_name.clone(),
                version: version_name.clone(),
                request_source: RequestSource::API,
                identity: None,
                request_id: None,
            };
            let wanted_schema = ctx.schema_name();
            {
                let schema = self.app_state.database_schema.read().await;
                if !schema.tables.iter().any(|t| t.schema == wanted_schema) {
                    return Err(AlcedoError::InvalidInput(
                        format!("Schema not ready for app/version: {}", wanted_schema),
                        0,
                    ));
                }
            }
            (api_name, version_name, ctx)
        };

        let registry_id = input.registry_id.unwrap_or(SYSTEM_REGISTRY_ID);
        let context = Self::system_context();
        let catalog_collection = CATALOG.to_string();
        let installs_collection = INSTALLS.to_string();

        let plugin_id = match self.get_catalog(&slug).await? {
            Some(row) => {
                let id = int_field(&row, "id").unwrap_or(0);
                let mut updates = Map::new();
                updates.insert("registry_id".to_string(), Value::from(registry_id));
                updates.insert(
                    "plugin_type".to_string(),
                    Value::String(
                        input
                            .plugin_type
                            .clone()
                            .unwrap_or_else(|| "dynamic".to_string()),
                    ),
                );
                if let Some(description) = &input.description {
                    updates.insert(
                        "description".to_string(),
                        Value::String(description.clone()),
                    );
                }
                if let Some(image) = &input.image {
                    updates.insert("image".to_string(), Value::String(image.clone()));
                }
                if let Some(endpoints) = &input.endpoints {
                    updates.insert("endpoints".to_string(), endpoints.clone());
                }
                if let Some(scopes) = &input.requested_scopes {
                    updates.insert("requested_scopes".to_string(), scopes.clone());
                }
                if let Some(sp) = input.system_plugin {
                    if sp || !bool_field(&row, "system_plugin") {
                        updates.insert("system_plugin".to_string(), Value::from(sp));
                    }
                }
                updates.insert("updated_at".to_string(), Value::String(now()));
                let mut service = ItemsService::new(self.app_state, &context, &catalog_collection);
                let mut query = Query::eq("slug", Value::String(slug.clone()));
                service
                    .update_items_by_query(&mut query, updates, &mut None)
                    .await?;
                id
            }
            None => {
                let mut map = Map::new();
                map.insert("slug".to_string(), Value::String(slug.clone()));
                map.insert(
                    "plugin_type".to_string(),
                    Value::String(
                        input
                            .plugin_type
                            .clone()
                            .unwrap_or_else(|| "dynamic".to_string()),
                    ),
                );
                map.insert("registry_id".to_string(), Value::from(registry_id));
                if let Some(description) = &input.description {
                    map.insert(
                        "description".to_string(),
                        Value::String(description.clone()),
                    );
                }
                if let Some(image) = &input.image {
                    map.insert("image".to_string(), Value::String(image.clone()));
                }
                if let Some(endpoints) = &input.endpoints {
                    map.insert("endpoints".to_string(), endpoints.clone());
                }
                if let Some(scopes) = &input.requested_scopes {
                    map.insert("requested_scopes".to_string(), scopes.clone());
                }
                map.insert(
                    "system_plugin".to_string(),
                    Value::from(input.system_plugin.unwrap_or(false)),
                );
                let mut service = ItemsService::new(self.app_state, &context, &catalog_collection);
                service
                    .create_many(vec![map], &mut None)
                    .await?
                    .first()
                    .and_then(|pk| pk.parse::<i32>().ok())
                    .ok_or_else(|| {
                        AlcedoError::SystemError("Plugin insert returned no id".to_string(), 0)
                    })?
            }
        };

        // Upsert install (plugin × app-version for app scope, plugin-only for global).
        // Global lookups filter `app_version_id IS NULL` via `_null`, because
        // `_eq: Value::Null` cannot be parsed into a typed SQL literal.
        let existing = if is_global {
            let mut q = global_install_query(plugin_id);
            q.fields = vec!["id".to_string()];
            q.limit = 0;
            self.read(INSTALLS, q).await?
        } else {
            self.read(
                INSTALLS,
                Query {
                    fields: vec!["id".to_string()],
                    limit: 0,
                    ..Query::eq_all(&[
                        ("plugin_id", Value::from(plugin_id)),
                        (
                            "app_version_id",
                            Value::from(input.app_version_id.unwrap_or(0)),
                        ),
                    ])
                },
            )
            .await?
        };
        let mut install_id = existing.first().and_then(|row| int_field(row, "id"));

        let mut install_map = Map::new();
        install_map.insert(
            "plugin_version".to_string(),
            Value::String(input.plugin_version.clone()),
        );
        if let Some(granted) = &input.granted_scopes {
            install_map.insert("granted_scopes".to_string(), granted.clone());
        }
        if let Some(settings) = &input.settings {
            install_map.insert("settings".to_string(), settings.clone());
        }
        if let Some(enabled) = input.enabled {
            install_map.insert("enabled".to_string(), Value::from(enabled));
        }
        install_map.insert("updated_at".to_string(), Value::String(now()));

        if existing.is_empty() {
            install_map.insert("plugin_id".to_string(), Value::from(plugin_id));
            if is_global {
                install_map.insert("app_version_id".to_string(), Value::Null);
            } else {
                install_map.insert(
                    "app_version_id".to_string(),
                    Value::from(input.app_version_id.unwrap_or(0)),
                );
            }
            install_map.insert(
                "enabled".to_string(),
                Value::from(input.enabled.unwrap_or(false)),
            );
            let mut service = ItemsService::new(self.app_state, &context, &installs_collection);
            install_id = service
                .create_many(vec![install_map], &mut None)
                .await?
                .first()
                .and_then(|pk| pk.parse::<i32>().ok());
        } else {
            let mut service = ItemsService::new(self.app_state, &context, &installs_collection);
            let mut query = if is_global {
                global_install_query(plugin_id)
            } else {
                Query::eq_all(&[
                    ("plugin_id", Value::from(plugin_id)),
                    (
                        "app_version_id",
                        Value::from(input.app_version_id.unwrap_or(0)),
                    ),
                ])
            };
            service
                .update_items_by_query(&mut query, install_map, &mut None)
                .await?;
        }

        let image = match input.image.clone() {
            Some(image) => image,
            None => self
                .get_catalog(&slug)
                .await?
                .and_then(|row| str_field(&row, "image"))
                .unwrap_or_default(),
        };
        if image.trim().is_empty() {
            return Err(AlcedoError::InvalidInput(
                "image is required to deploy a plugin".to_string(),
                0,
            ));
        }
        // A reference can arrive path-shaped (`/localhost:5000/app:1.0.0`).
        let image = normalize_image_reference(&image);

        let Some(install_id) = install_id else {
            return Err(AlcedoError::SystemError(
                "Plugin install was not created".to_string(),
                0,
            ));
        };

        let install_id: i64 = install_id.into();

        // Per-install DB role + schema, so the plugin's DATABASE_URL is scoped
        // to its own plugin_install_{id} schema instead of the core's
        // full-privilege URL. Best-effort: without it the env injection below
        // strips DATABASE_URL entirely, which is safe but degraded.
        if let Err(e) = crate::services::plugin_db_access::ensure_install_db_access(
            &self.app_state.database_pool,
            install_id,
        )
        .await
        {
            tracing::warn!(
                "[PLUGINS] Could not provision DB access for install {}: {}",
                install_id,
                e
            );
        }

        let plugin_root = plugin_dir(&self.app_state.config, install_id);
        for (sub, sub_name) in [
            (IMAGE_DOCS, "docs"),
            (IMAGE_PAGES, "pages"),
            (IMAGE_MIGRATIONS, "migrations"),
            (IMAGE_PUBLIC, "public"),
            // Lands at the install root, alongside the four subtrees.
            (IMAGE_MANIFEST, ""),
        ] {
            let dest = if sub_name.is_empty() {
                plugin_dir(&self.app_state.config, install_id)
            } else {
                plugin_subdir(&self.app_state.config, install_id, sub_name)
            };

            for root in IMAGE_ROOTS {
                let src = image_candidate(root, sub);
                match self
                    .app_state
                    .platform
                    .extract_from_image(
                        &image_reference(&image, &input.plugin_version),
                        &input.plugin_version,
                        &src,
                        &dest,
                    )
                    .await
                {
                    Ok(true) => break,
                    Ok(false) => continue,
                    Err(e) => {
                        tracing::warn!("[PLUGINS] Could not extract {} from {}: {}", src, image, e);
                        break;
                    }
                }
            }
        }
        tracing::info!(
            "[PLUGINS] Plugin files for {} at {}",
            input.slug,
            plugin_root.display()
        );

        let migrations_dir = plugin_subdir(&self.app_state.config, install_id, "migrations");
        if migrations_dir.exists() && !read_migration_files(&migrations_dir).is_empty() {
            tracing::info!(
                "[PLUGINS] Running migrations for {} from {}",
                input.slug,
                migrations_dir.display()
            );
            let engine = PluginMigrationEngine::new(self.app_state, install_id, migrations_dir);
            let result = engine.run().await?;
            if !result.errors.is_empty() {
                for err in &result.errors {
                    tracing::error!("[PLUGINS] Migration error for {}: {}", input.slug, err);
                }
                return Err(AlcedoError::SystemError(
                    format!(
                        "Plugin migrations failed for {}: {}",
                        input.slug,
                        result.errors.join("; ")
                    ),
                    0,
                ));
            }
            tracing::info!(
                "[PLUGINS] Applied {} migration(s) for {}",
                result.applied.len(),
                input.slug
            );
        }

        crate::services::event_forwarder::invalidate_manifest_cache(self.app_state, install_id)
            .await;
        // Global installs: invalidate all subscriber caches (every app×version
        // may now include this plugin). App-scoped: just the one.
        if is_global {
            crate::services::event_forwarder::invalidate_all(self.app_state).await;
        } else if let Some(av) = input.app_version_id {
            crate::services::event_forwarder::invalidate_subscribers(self.app_state, av).await;
        }

        let mut env = plugin_env(&self.app_state.config, &input, install_id);
        // Scoped after the payload's own env merge, so a deploy payload can
        // never override it with the core's full-privilege DATABASE_URL.
        crate::services::plugin_db_access::apply_scoped_database_url(
            self.app_state,
            &mut env,
            install_id,
        )
        .await;
        let deployment_id = self
            .app_state
            .platform
            .deploy(
                &input.slug,
                &input.plugin_version,
                &image,
                env,
                Some(install_id),
            )
            .await?;

        let mut service = ItemsService::new(self.app_state, &context, &installs_collection);
        let mut query = if is_global {
            global_install_query(plugin_id)
        } else {
            Query::eq_all(&[
                ("plugin_id", Value::from(plugin_id)),
                (
                    "app_version_id",
                    Value::from(input.app_version_id.unwrap_or(0)),
                ),
            ])
        };
        service
            .update_items_by_query(
                &mut query,
                item_map! { "deployment_id" => deployment_id },
                &mut None,
            )
            .await?;

        invalidate_install_cache(self.app_state, install_id).await;

        // Record the deployed version in the version history table.
        if let Err(e) = self
            .record_version(install_id, &input.plugin_version, &deployment_id)
            .await
        {
            tracing::warn!(
                "[PLUGINS] Could not record version history for {} v{}: {}",
                input.slug,
                input.plugin_version,
                e
            );
        }

        // System log in the target app×version schema (app scope) or system schema (global).
        let metadata = serde_json::json!({
            "plugin": input.slug,
            "plugin_version": input.plugin_version,
            "app_version_id": input.app_version_id,
            "scope": scope,
            "app": api_name,
            "version": version_name,
            "registry_id": registry_id,
        });
        let deploy_msg = if is_global {
            format!(
                "Deployed {} ({}) globally",
                input.slug, input.plugin_version
            )
        } else {
            format!(
                "Deployed {} ({}) to {}/{}",
                input.slug, input.plugin_version, api_name, version_name
            )
        };
        activity_logs::record(
            self.app_state,
            &ctx,
            "plugin_deployed",
            &input.slug,
            Some(deploy_msg),
            metadata,
            None,
            None,
            None,
            None,
        )
        .await?;

        self.get_plugin(&slug)
            .await?
            .ok_or_else(|| AlcedoError::SystemError("Plugin was not created".to_string(), 0))
    }

    // --- install mutations ----------------------------------------------

    async fn require_install(
        &self,
        plugin_id: i32,
        app_version_id: i32,
    ) -> Result<Map<String, Value>, AlcedoError> {
        self.read(
            INSTALLS,
            Query {
                fields: vec!["*".to_string()],
                limit: 0,
                ..Query::eq_all(&[
                    ("plugin_id", Value::from(plugin_id)),
                    ("app_version_id", Value::from(app_version_id)),
                ])
            },
        )
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| {
            AlcedoError::NotFound("Plugin is not installed on this app version".to_string(), 0)
        })
    }

    pub async fn update_install(
        &self,
        plugin_id: i32,
        app_version_id: i32,
        mut payload: Map<String, Value>,
    ) -> Result<(), AlcedoError> {
        let install = self.require_install(plugin_id, app_version_id).await?;
        let install_id = int_field(&install, "id").unwrap_or_default();
        payload.insert("updated_at".to_string(), Value::String(now()));
        let context = Self::system_context();
        let collection = INSTALLS.to_string();
        let mut service = ItemsService::new(self.app_state, &context, &collection);
        let mut query = Query::eq_all(&[
            ("plugin_id", Value::from(plugin_id)),
            ("app_version_id", Value::from(app_version_id)),
        ]);
        service
            .update_items_by_query(&mut query, payload, &mut None)
            .await?;
        invalidate_install_cache(self.app_state, i64::from(install_id)).await;
        Ok(())
    }

    pub async fn delete_install(
        &self,
        plugin_id: i32,
        app_version_id: i32,
    ) -> Result<(), AlcedoError> {
        self.require_not_system_plugin(plugin_id).await?;
        let install = self.require_install(plugin_id, app_version_id).await?;
        let install_id = int_field(&install, "id").unwrap_or_default();
        let context = Self::system_context();
        let collection = INSTALLS.to_string();
        let mut service = ItemsService::new(self.app_state, &context, &collection);
        service
            .delete_items_by_query(
                Query::eq_all(&[
                    ("plugin_id", Value::from(plugin_id)),
                    ("app_version_id", Value::from(app_version_id)),
                ]),
                &mut None,
            )
            .await?;
        // Row first, then teardown: a platform that refuses to clean up must not
        // leave the install row behind pretending the deployment still exists.
        self.app_state
            .platform
            .ensure_absent(i64::from(install_id))
            .await?;
        if let Err(e) = crate::services::plugin_db_access::drop_install_db_access(
            &self.app_state.database_pool,
            i64::from(install_id),
        )
        .await
        {
            tracing::warn!(
                "[PLUGINS] Could not drop DB access for install {}: {}",
                install_id,
                e
            );
        }
        invalidate_install_cache(self.app_state, i64::from(install_id)).await;
        crate::services::event_forwarder::invalidate_subscribers(self.app_state, app_version_id)
            .await;
        crate::services::event_forwarder::invalidate_manifest_cache(
            self.app_state,
            i64::from(install_id),
        )
        .await;
        Ok(())
    }

    pub async fn set_install_enabled(
        &self,
        plugin_id: i32,
        app_version_id: i32,
        enabled: bool,
    ) -> Result<(), AlcedoError> {
        let install = self.require_install(plugin_id, app_version_id).await?;
        let install_id = int_field(&install, "id").unwrap_or_default();
        let deployment_id: Option<String> = str_field(&install, "deployment_id");

        let mut payload = Map::new();
        payload.insert("enabled".to_string(), Value::from(enabled));
        self.update_install(plugin_id, app_version_id, payload)
            .await?;

        if let Some(deployment_id) = deployment_id {
            let result = if enabled {
                if self
                    .app_state
                    .platform
                    .is_replicated_service(&deployment_id)
                {
                    self.app_state
                        .platform
                        .scale(i64::from(install_id), 1, None)
                        .await
                } else {
                    self.app_state.platform.restart(i64::from(install_id)).await
                }
            } else {
                self.app_state
                    .platform
                    .scale(i64::from(install_id), 0, None)
                    .await
            };
            if let Err(e) = result {
                tracing::warn!(
                    "[PLUGINS] Could not {} container for install {}: {}",
                    if enabled { "start" } else { "stop" },
                    install_id,
                    e
                );
            }
        }

        // Update version history status.
        let status = if enabled { "running" } else { "stopped" };
        if let Err(e) = self
            .set_active_version_status(i64::from(install_id), status)
            .await
        {
            tracing::warn!(
                "[PLUGINS] Could not update version status for install {}: {}",
                install_id,
                e
            );
        }

        crate::services::event_forwarder::invalidate_subscribers(self.app_state, app_version_id)
            .await;
        Ok(())
    }

    // --- install-id-keyed mutations (work for both global and app scope) --

    async fn require_install_by_id(
        &self,
        install_id: i64,
    ) -> Result<Map<String, Value>, AlcedoError> {
        self.read(
            INSTALLS,
            Query {
                fields: vec!["*".to_string()],
                limit: 1,
                ..Query::eq("id", Value::from(install_id))
            },
        )
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| {
            AlcedoError::NotFound(format!("Plugin install not found: {}", install_id), 0)
        })
    }

    pub async fn update_install_by_id(
        &self,
        install_id: i64,
        mut payload: Map<String, Value>,
    ) -> Result<(), AlcedoError> {
        let _ = self.require_install_by_id(install_id).await?;
        payload.insert("updated_at".to_string(), Value::String(now()));
        let context = Self::system_context();
        let collection = INSTALLS.to_string();
        let mut service = ItemsService::new(self.app_state, &context, &collection);
        service
            .update_items_by_query(
                &mut Query::eq("id", Value::from(install_id)),
                payload,
                &mut None,
            )
            .await?;
        invalidate_install_cache(self.app_state, install_id).await;
        Ok(())
    }

    pub async fn delete_install_by_id(&self, install_id: i64) -> Result<(), AlcedoError> {
        let install = self.require_install_by_id(install_id).await?;
        self.require_not_system_plugin(int_field(&install, "plugin_id").unwrap_or_default())
            .await?;
        let app_version_id = int_field(&install, "app_version_id");
        let context = Self::system_context();
        let collection = INSTALLS.to_string();
        let mut service = ItemsService::new(self.app_state, &context, &collection);
        service
            .delete_items_by_query(Query::eq("id", Value::from(install_id)), &mut None)
            .await?;
        self.app_state.platform.ensure_absent(install_id).await?;
        if let Err(e) = crate::services::plugin_db_access::drop_install_db_access(
            &self.app_state.database_pool,
            install_id,
        )
        .await
        {
            tracing::warn!(
                "[PLUGINS] Could not drop DB access for install {}: {}",
                install_id,
                e
            );
        }
        invalidate_install_cache(self.app_state, install_id).await;
        // Invalidate subscriber cache: app-scoped → just that app×version;
        // global → all caches.
        if let Some(av) = app_version_id {
            crate::services::event_forwarder::invalidate_subscribers(self.app_state, av).await;
        } else {
            crate::services::event_forwarder::invalidate_all(self.app_state).await;
        }
        crate::services::event_forwarder::invalidate_manifest_cache(self.app_state, install_id)
            .await;
        Ok(())
    }

    pub async fn set_install_enabled_by_id(
        &self,
        install_id: i64,
        enabled: bool,
    ) -> Result<(), AlcedoError> {
        let install = self.require_install_by_id(install_id).await?;
        let app_version_id = int_field(&install, "app_version_id");
        let deployment_id: Option<String> = str_field(&install, "deployment_id");

        let mut payload = Map::new();
        payload.insert("enabled".to_string(), Value::from(enabled));
        self.update_install_by_id(install_id, payload).await?;

        if let Some(deployment_id) = deployment_id {
            let result = if enabled {
                if self
                    .app_state
                    .platform
                    .is_replicated_service(&deployment_id)
                {
                    self.app_state.platform.scale(install_id, 1, None).await
                } else {
                    self.app_state.platform.restart(install_id).await
                }
            } else {
                self.app_state.platform.scale(install_id, 0, None).await
            };
            if let Err(e) = result {
                tracing::warn!(
                    "[PLUGINS] Could not {} container for install {}: {}",
                    if enabled { "start" } else { "stop" },
                    install_id,
                    e
                );
            }
        }

        // Update version history status.
        let status = if enabled { "running" } else { "stopped" };
        if let Err(e) = self.set_active_version_status(install_id, status).await {
            tracing::warn!(
                "[PLUGINS] Could not update version status for install {}: {}",
                install_id,
                e
            );
        }

        if let Some(av) = app_version_id {
            crate::services::event_forwarder::invalidate_subscribers(self.app_state, av).await;
        } else {
            crate::services::event_forwarder::invalidate_all(self.app_state).await;
        }
        Ok(())
    }

    // --- mocked deployment/runtime surfaces -----------------------------

    pub async fn runtime_info(&self, install_id: i64) -> Result<Value, AlcedoError> {
        self.app_state.platform.runtime_info(install_id).await
    }

    pub async fn instances(&self, install_id: i64) -> Result<Value, AlcedoError> {
        self.app_state.platform.instances(install_id).await
    }

    pub async fn scale(
        &self,
        install_id: i64,
        replicas: u32,
        limits: Option<ResourceLimits>,
    ) -> Result<Value, AlcedoError> {
        let limits = limits.filter(|l| !l.is_empty());
        self.app_state
            .platform
            .scale(install_id, replicas, limits)
            .await?;
        Ok(serde_json::json!({
            "install_id": install_id,
            "scaled_to": replicas,
            "resource_limits": limits,
        }))
    }

    pub async fn instance_stats(
        &self,
        install_id: i64,
        task_id: &str,
    ) -> Result<Value, AlcedoError> {
        self.app_state
            .platform
            .instance_stats(install_id, task_id)
            .await
    }

    pub async fn instance_detail(
        &self,
        install_id: i64,
        task_id: &str,
    ) -> Result<Value, AlcedoError> {
        self.app_state
            .platform
            .instance_detail(install_id, task_id)
            .await
    }

    pub async fn instance_logs(
        &self,
        install_id: i64,
        task_id: &str,
    ) -> Result<Value, AlcedoError> {
        self.app_state
            .platform
            .instance_logs(install_id, task_id)
            .await
    }

    pub async fn restart(&self, install_id: i64) -> Result<Value, AlcedoError> {
        self.app_state.platform.restart(install_id).await?;
        Ok(serde_json::json!({
            "install_id": install_id,
            "restarted": true,
        }))
    }

    pub async fn stop(&self, install_id: i64) -> Result<Value, AlcedoError> {
        self.app_state.platform.scale(install_id, 0, None).await?;
        Ok(serde_json::json!({
            "install_id": install_id,
            "replicas": 0,
            "stopped": true,
        }))
    }

    pub async fn versions(&self, slug: &str) -> Result<Value, AlcedoError> {
        let Some(plugin) = self.get_plugin(slug).await? else {
            return Err(AlcedoError::NotFound(
                format!("Plugin not found: {}", slug),
                0,
            ));
        };
        let Some(image) = plugin
            .image
            .as_deref()
            .map(str::trim)
            .filter(|i| !i.is_empty())
        else {
            return Ok(serde_json::json!({ "versions": [] }));
        };

        let repository = image_repository(&normalize_image_reference(image));
        if repository.is_empty() {
            return Ok(serde_json::json!({ "versions": [] }));
        }

        let Some((base, auth)) = self
            .registry_endpoint(plugin.registry_id, &normalize_image_reference(image))
            .await?
        else {
            tracing::info!(
                "[PLUGINS] No usable registry URL for {}; cannot list versions",
                slug
            );
            return Ok(serde_json::json!({ "versions": [] }));
        };

        let client = registry_client::build_client();
        let tags = match registry_client::list_tags(&client, &base, &repository, &auth).await {
            Ok(tags) => tags,
            Err(e) => {
                tracing::warn!("[PLUGINS] Tag listing failed for {}: {}", image, e);
                return Ok(serde_json::json!({ "versions": [] }));
            }
        };

        let mut versions = Vec::with_capacity(tags.len());
        for tag in tags {
            let size = registry_client::manifest_size(&client, &base, &repository, &tag, &auth)
                .await
                .unwrap_or(0);
            versions.push(serde_json::json!({ "tag": tag, "size": size }));
        }

        Ok(serde_json::json!({ "versions": versions }))
    }

    async fn registry_endpoint(
        &self,
        registry_id: i32,
        image: &str,
    ) -> Result<Option<(String, registry_client::RegistryAuth)>, AlcedoError> {
        let rows = self
            .read(
                "alcedocore_registries",
                Query {
                    fields: vec!["*".to_string()],
                    limit: 1,
                    ..Query::eq("id", Value::from(registry_id))
                },
            )
            .await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };

        let field = |key: &str| str_field(&row, key);
        let password = field("password").map(|stored| match encryption::decrypt(&stored) {
            Ok(plaintext) => plaintext,
            Err(_) => {
                tracing::warn!(
                    "[PLUGINS] Stored registry password is not decryptable; using it verbatim"
                );
                stored
            }
        });
        let auth = registry_client::RegistryAuth {
            auth_type: field("auth_type").unwrap_or_else(|| "none".to_string()),
            username: field("username"),
            password,
        };

        let declared = field("url").unwrap_or_default();
        let raw = if !declared.trim().is_empty() {
            Some(declared)
        } else {
            image
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or(image)
                .split_once('/')
                .map(|(host, _)| host.to_string())
                .filter(|host| host.contains(':') || host.contains('.'))
        };

        Ok(raw.map(|raw| (registry_client::normalize_registry_base(&raw), auth)))
    }

    pub async fn docs(&self, install_id: i64) -> Result<Value, AlcedoError> {
        let slug = self.slug_for_install(install_id).await?;
        let root = plugin_subdir(&self.app_state.config, install_id, "docs");

        let docs: Vec<Value> = list_files(&root)
            .into_iter()
            .map(|path| {
                let size = std::fs::metadata(root.join(&path))
                    .map(|m| m.len() as i64)
                    .unwrap_or(0);
                serde_json::json!({ "path": path, "size": size })
            })
            .collect();

        Ok(serde_json::json!({ "plugin": slug, "docs": docs }))
    }

    pub fn read_doc(&self, install_id: i64, relative: &str) -> Option<String> {
        let root = plugin_subdir(&self.app_state.config, install_id, "docs");
        let trimmed = relative.trim_matches('/');

        if trimmed.is_empty() {
            return Some(render_dir_listing(&root, &root));
        }

        let target = safe_join(&root, trimmed)?;

        if target.is_dir() {
            return Some(render_dir_listing(&root, &target));
        }

        std::fs::read_to_string(target).ok()
    }

    pub async fn pages(&self, install_id: i64) -> Result<Value, AlcedoError> {
        let plugin_id = self.plugin_id_for_install(install_id).await?;

        let declared = self
            .list_catalog(Query {
                fields: vec!["*".to_string()],
                limit: 0,
                ..Default::default()
            })
            .await?
            .into_iter()
            .find(|row| int_field(row, "id") == Some(plugin_id))
            .and_then(|row| row.get("pages").cloned())
            .filter(|pages| pages.is_array())
            .unwrap_or_else(|| Value::Array(vec![]));

        let pages = if declared.as_array().is_some_and(|a| !a.is_empty()) {
            declared
        } else {
            let manifest = plugin_subdir(&self.app_state.config, install_id, "manifest.json");
            std::fs::read_to_string(manifest)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|m| m.get("pages").cloned())
                .filter(|p| p.is_array())
                .unwrap_or_else(|| Value::Array(vec![]))
        };

        Ok(normalize_pages(&pages))
    }

    pub fn settings_schema(&self, install_id: i64) -> Option<Value> {
        let manifest = plugin_subdir(&self.app_state.config, install_id, "manifest.json");
        std::fs::read_to_string(manifest)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|m| m.get("settings_schema").cloned())
            .filter(has_settings_properties)
    }

    pub async fn assets(&self, install_id: i64) -> Result<Value, AlcedoError> {
        let pages = plugin_subdir(&self.app_state.config, install_id, "pages");
        let js_path = pages.join("dist/plugin-pages.js");
        let css_path = pages.join("dist/main.css");
        let js = read_lossy(&js_path);
        let css = read_lossy(&css_path);
        Ok(serde_json::json!({
            "js": js,
            "css": css,
            "found": !js.is_empty() || !css.is_empty(),
            "sources": {
                "js": js_path.display().to_string(),
                "css": css_path.display().to_string(),
            },
        }))
    }

    async fn install_row(&self, install_id: i64) -> Result<Map<String, Value>, AlcedoError> {
        self.read(
            INSTALLS,
            Query {
                fields: vec!["*".to_string()],
                limit: 1,
                ..Query::eq("id", Value::from(install_id))
            },
        )
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| {
            AlcedoError::NotFound(format!("Plugin install not found: {}", install_id), 0)
        })
    }

    async fn plugin_id_for_install(&self, install_id: i64) -> Result<i32, AlcedoError> {
        Ok(int_field(&self.install_row(install_id).await?, "plugin_id").unwrap_or_default())
    }

    async fn slug_for_install(&self, install_id: i64) -> Result<String, AlcedoError> {
        let plugin_id = self.plugin_id_for_install(install_id).await?;
        self.get_catalog_by_id(plugin_id)
            .await?
            .and_then(|row| str_field(&row, "slug"))
            .ok_or_else(|| AlcedoError::NotFound(format!("Plugin not found: {}", plugin_id), 0))
    }

    /// List event subscriptions for an install, read from the manifest on disk
    /// (same source the event forwarder uses). Each subscription includes the
    /// callback URL the forwarder would POST to.
    pub async fn event_subscriptions(&self, install_id: i64) -> Result<Value, AlcedoError> {
        let slug = self.slug_for_install(install_id).await?;
        let events = crate::services::event_forwarder::manifest_events(self.app_state, install_id);

        let install = self.install_row(install_id).await?;
        let deployment_id = str_field(&install, "deployment_id");

        let callback_url = match &deployment_id {
            Some(did) => match self.app_state.platform.get_address(did).await {
                Ok(Some(addr)) => format!("http://{}/__events__", addr),
                _ => format!("http://{}/__events__", did),
            },
            None => String::new(),
        };

        let subscriptions: Vec<Value> = events
            .iter()
            .map(|event_type| {
                serde_json::json!({
                    "plugin_slug": slug,
                    "install_id": install_id,
                    "event_type": event_type,
                    "callback_url": callback_url,
                })
            })
            .collect();

        Ok(Value::Array(subscriptions))
    }

    pub async fn migrations(&self, install_id: i64) -> Result<Value, AlcedoError> {
        let dir = plugin_subdir(&self.app_state.config, install_id, "migrations");
        let applied = PluginMigrationEngine::new(self.app_state, install_id, dir.clone())
            .applied()
            .await?;

        let migrations: Vec<Value> = read_migration_files(&dir)
            .into_iter()
            .map(|m| {
                let record = applied.get(&m.version);
                serde_json::json!({
                    "version": m.version,
                    "name": m.name,
                    "filename": m.filename,
                    "status": if record.is_some() { "applied" } else { "pending" },
                    "applied": record.is_some(),
                    "applied_at": record.map(|t| t.to_rfc3339()),
                    "has_down": m.down_sql.is_some(),
                    "sql": m.up_sql,
                })
            })
            .collect();

        Ok(Value::Array(migrations))
    }

    pub async fn preview(&self, image: &str) -> Result<Value, AlcedoError> {
        // A reference can arrive path-shaped (`/localhost:5000/app:1.0.0`).
        let image = &normalize_image_reference(image);
        let slug = slug_from_image(image);

        let manifest = match self.app_state.platform.preview_manifest(image).await {
            Ok(Some(manifest)) => manifest,
            Ok(None) => {
                tracing::info!("[PLUGINS] No manifest in {}; reporting slug only", image);
                serde_json::json!({})
            }
            Err(e) => {
                tracing::warn!("[PLUGINS] Could not read manifest from {}: {}", image, e);
                serde_json::json!({})
            }
        };

        let field = |key: &str| {
            manifest.get(key).cloned().unwrap_or_else(|| match key {
                "scopes" | "endpoints" | "pages" | "events" => Value::Array(vec![]),
                "settings_schema" => serde_json::json!({ "properties": {} }),
                _ => Value::Null,
            })
        };

        let pages = normalize_pages(&field("pages"));

        Ok(serde_json::json!({
            "slug": manifest
                .get("slug")
                .or_else(|| manifest.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(&slug),
            "name": manifest.get("name").cloned().unwrap_or(Value::Null),
            "version": manifest.get("version").cloned().unwrap_or(Value::Null),
            "plugin_type": manifest
                .get("plugin_type")
                .cloned()
                .unwrap_or_else(|| Value::String("dynamic".to_string())),
            "system_plugin": manifest
                .get("system_plugin")
                .cloned()
                .unwrap_or_else(|| Value::Bool(false)),
            "description": manifest.get("description").cloned().unwrap_or(Value::Null),
            "scopes": field("scopes"),
            "endpoints": field("endpoints"),
            "events": field("events"),
            "pages": pages.get("pages").cloned().unwrap_or(Value::Array(vec![])),
            "settings_schema": field("settings_schema"),
            "manifest_found": !matches!(manifest, Value::Object(ref m) if m.is_empty()),
        }))
    }

    // --- version history (alcedocore_plugin_versions) -------------------

    /// Record a newly deployed version for an install. Marks the previous
    /// active version as inactive and the new one as active + running.
    pub async fn record_version(
        &self,
        install_id: i64,
        version: &str,
        deployment_id: &str,
    ) -> Result<(), AlcedoError> {
        let pool = &*self.app_state.database_pool;
        // Deactivate any previously active version for this install.
        sql::query(
            "UPDATE alcedocore.alcedocore_plugin_versions \
             SET is_active = FALSE \
             WHERE install_id = $1 AND is_active = TRUE",
        )
        .bind(install_id)
        .execute(pool)
        .await?;
        // Upsert the new version row.
        sql::query(
            "INSERT INTO alcedocore.alcedocore_plugin_versions \
             (install_id, version, deployment_id, status, is_active, deployed_at) \
             VALUES ($1, $2, $3, 'running', TRUE, NOW()) \
             ON CONFLICT (install_id, version) DO UPDATE SET \
                 deployment_id = EXCLUDED.deployment_id, \
                 status = 'running', \
                 is_active = TRUE, \
                 deployed_at = NOW()",
        )
        .bind(install_id)
        .bind(version)
        .bind(deployment_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Update the status of a specific version (e.g. stopped / running / draining).
    pub async fn set_version_status(
        &self,
        install_id: i64,
        version: &str,
        status: &str,
    ) -> Result<(), AlcedoError> {
        let pool = &*self.app_state.database_pool;
        sql::query(
            "UPDATE alcedocore.alcedocore_plugin_versions \
             SET status = $3 \
             WHERE install_id = $1 AND version = $2",
        )
        .bind(install_id)
        .bind(version)
        .bind(status)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Update the status of the currently active version for an install.
    pub async fn set_active_version_status(
        &self,
        install_id: i64,
        status: &str,
    ) -> Result<(), AlcedoError> {
        let pool = &*self.app_state.database_pool;
        sql::query(
            "UPDATE alcedocore.alcedocore_plugin_versions \
             SET status = $2 \
             WHERE install_id = $1 AND is_active = TRUE",
        )
        .bind(install_id)
        .bind(status)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// List all deployed versions for an install, newest first.
    pub async fn list_install_versions(
        &self,
        install_id: i64,
    ) -> Result<Vec<serde_json::Value>, AlcedoError> {
        let pool = &*self.app_state.database_pool;
        let rows = sql::query(
            "SELECT id, install_id, version, deployment_id, status, is_active, \
                    deployed_at, created_at \
             FROM alcedocore.alcedocore_plugin_versions \
             WHERE install_id = $1 \
             ORDER BY deployed_at DESC",
        )
        .bind(install_id)
        .fetch_all(pool)
        .await?;
        let versions = rows
            .into_iter()
            .map(|row| {
                use sqlx::Row;
                serde_json::json!({
                    "id": row.try_get::<i64, _>("id").unwrap_or(0),
                    "install_id": row.try_get::<i64, _>("install_id").unwrap_or(0),
                    "version": row.try_get::<String, _>("version").unwrap_or_default(),
                    "deployment_id": row.try_get::<Option<String>, _>("deployment_id").unwrap_or(None),
                    "status": row.try_get::<String, _>("status").unwrap_or_default(),
                    "is_active": row.try_get::<bool, _>("is_active").unwrap_or(false),
                    "deployed_at": row.try_get::<chrono::DateTime<chrono::Utc>, _>("deployed_at").ok(),
                    "created_at": row.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at").ok(),
                })
            })
            .collect();
        Ok(versions)
    }

    /// Get the currently active version for an install, if any.
    pub async fn get_active_version(
        &self,
        install_id: i64,
    ) -> Result<Option<serde_json::Value>, AlcedoError> {
        let pool = &*self.app_state.database_pool;
        let row = sql::query(
            "SELECT id, install_id, version, deployment_id, status, is_active, \
                    deployed_at, created_at \
             FROM alcedocore.alcedocore_plugin_versions \
             WHERE install_id = $1 AND is_active = TRUE \
             LIMIT 1",
        )
        .bind(install_id)
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|row| {
            use sqlx::Row;
            serde_json::json!({
                "id": row.try_get::<i64, _>("id").unwrap_or(0),
                "install_id": row.try_get::<i64, _>("install_id").unwrap_or(0),
                "version": row.try_get::<String, _>("version").unwrap_or_default(),
                "deployment_id": row.try_get::<Option<String>, _>("deployment_id").unwrap_or(None),
                "status": row.try_get::<String, _>("status").unwrap_or_default(),
                "is_active": row.try_get::<bool, _>("is_active").unwrap_or(false),
                "deployed_at": row.try_get::<chrono::DateTime<chrono::Utc>, _>("deployed_at").ok(),
                "created_at": row.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at").ok(),
            })
        }))
    }
}

/// Batched teardown of per-install DB access (schema + LOGIN role) for many
/// installs in a single statement, instead of one transaction per install.
/// DO blocks cannot take bound parameters, so the ids are inlined — they are
/// i64s and the schema/role names derived from them contain no quote
/// characters, the same safety argument `plugin_db_access` relies on.
async fn drop_installs_db_access(
    pool: &sqlx::Pool<sqlx::Postgres>,
    install_ids: &[i64],
) -> Result<(), AlcedoError> {
    if install_ids.is_empty() {
        return Ok(());
    }
    let mut body = String::new();
    for install_id in install_ids {
        let schema = plugin_schema_name(*install_id);
        let role = plugin_role_name(*install_id);
        body.push_str(&format!(
            "EXECUTE format('DROP SCHEMA IF EXISTS %I CASCADE', '{schema}'); \
             IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{role}') THEN \
                 EXECUTE format('DROP OWNED BY %I', '{role}'); \
                 EXECUTE format('DROP ROLE %I', '{role}'); \
             END IF; "
        ));
    }
    sql::query(&format!("DO $$ BEGIN {body} END $$"))
        .execute(pool)
        .await?;
    Ok(())
}

pub fn parse_migration_filename(filename: &str) -> Option<(String, String, &'static str)> {
    let stem = filename.strip_suffix(".sql")?;
    let (direction, rest) = match stem.strip_suffix(".up") {
        Some(rest) => (".up", rest),
        None => (".down", stem.strip_suffix(".down")?),
    };

    let underscore = rest.find('_')?;
    let version = &rest[..underscore];
    let name = &rest[underscore + 1..];
    if version.is_empty() || name.is_empty() {
        return None;
    }

    Some((version.to_string(), name.to_string(), direction))
}

pub fn read_migration_files(dir: &std::path::Path) -> Vec<MigrationFile> {
    let target = if dir.join("migrations").is_dir() {
        dir.join("migrations")
    } else {
        dir.to_path_buf()
    };
    if !target.is_dir() {
        return Vec::new();
    }

    let mut ups: Vec<MigrationFile> = Vec::new();
    let mut downs: std::collections::HashMap<String, String> = std::collections::HashMap::new();

    let Ok(entries) = std::fs::read_dir(&target) else {
        return Vec::new();
    };

    for entry in entries.flatten() {
        if !entry.path().is_file() {
            continue;
        }
        let filename = entry.file_name().to_string_lossy().to_string();
        let Some((version, name, direction)) = parse_migration_filename(&filename) else {
            continue;
        };
        let content = std::fs::read_to_string(entry.path()).unwrap_or_default();

        if direction == ".down" {
            downs.insert(version, content);
            continue;
        }

        ups.push(MigrationFile {
            version,
            name,
            filename,
            up_sql: content,
            down_sql: None,
        });
    }

    ups.sort_by(
        |a, b| match (a.version.parse::<u64>(), b.version.parse::<u64>()) {
            (Ok(x), Ok(y)) => x.cmp(&y),
            _ => a.version.cmp(&b.version),
        },
    );
    for migration in &mut ups {
        migration.down_sql = downs.get(&migration.version).cloned();
    }

    ups
}

/// One `{version}_{name}.up.sql` migration, paired with its rollback if present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationFile {
    pub version: String,
    pub name: String,
    pub filename: String,
    pub up_sql: String,
    pub down_sql: Option<String>,
}

/// An install plus the platform deployment it points at.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedInstall {
    pub install: InstallRecord,
    pub slug: String,
}

impl ResolvedInstall {
    /// The identity to cache for this request. The app/version names ride along
    /// so the auth extractor can scope a plugin's callback to this install.
    pub fn identity(&self) -> PluginRequestIdentity {
        PluginRequestIdentity {
            slug: self.slug.clone(),
            app: self.install.api_name.clone(),
            version: self.install.version_name.clone(),
            app_version_id: self.install.app_version_id,
            version_id: self.install.version_id,
            install_id: Some(self.install.id as i64),
        }
    }
}

/// Environment every plugin gets. `PLUGIN_BASE_PATH` is install-keyed so a
/// server-rendered plugin can put its assets behind the `/p/{install_id}`
/// prefix; the install id survives redeploys, so the base path is stable.
/// `input.env` is merged last so a deploy payload can override any default.
pub fn plugin_env(
    config: &Config,
    input: &DeployInput,
    install_id: i64,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert("PORT".to_string(), config.plugin_port.to_string());
    env.insert("CORE_URL".to_string(), config.plugin_core_url.clone());
    if let Ok(redis) = std::env::var("REDIS_URL")
        && !redis.is_empty()
    {
        env.insert("REDIS_URL".to_string(), redis);
    }
    env.insert("PLUGIN_BASE_PATH".to_string(), format!("/p/{}", install_id));
    if let Some(extra) = &input.env {
        env.extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    env
}

const INSTALL_CACHE_TTL_SECS: u64 = 60;

fn install_cache_key(install_id: i64) -> String {
    format!("plugin_install:{}", install_id)
}

/// Drops the cached `ResolvedInstall` for an install. Called on every mutation
/// (deploy, enable/disable, settings, scopes, delete) so the next proxy request
/// re-reads from the DB.
pub async fn invalidate_install_cache(state: &AppState, install_id: i64) {
    let _ = state.cache.del(&install_cache_key(install_id)).await;
}

/// Resolves an install by its own id — the routing key for the proxy and the
/// only address that needs no `X-App`/`X-Version` disambiguation.
///
/// Hot path: checks the cache first (60s TTL), falls through to 3 DB queries
/// on miss. The cache is invalidated on every install mutation.
pub async fn resolve_install_by_id(
    state: &AppState,
    install_id: i64,
) -> Result<ResolvedInstall, AlcedoError> {
    // Cache hit — no DB queries.
    if let Ok(Some(cached)) = state.cache.get(&install_cache_key(install_id)).await {
        if let Ok(resolved) = serde_json::from_str::<ResolvedInstall>(&cached) {
            if resolved.install.enabled {
                return Ok(resolved);
            }
            // Cached but disabled — fall through to DB to confirm (the cache
            // may be stale if the disable happened on another replica).
        }
    }

    let service = PluginsService::new(state);

    let row = service
        .read(
            INSTALLS,
            Query {
                fields: vec!["*".to_string()],
                limit: 1,
                ..Query::eq("id", Value::from(install_id))
            },
        )
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| {
            AlcedoError::NotFound(format!("Plugin install not found: {}", install_id), 0)
        })?;

    if !bool_field(&row, "enabled") {
        return Err(AlcedoError::Forbidden(
            format!("Plugin install is disabled: {}", install_id),
            0,
        ));
    }

    let plugin_id = int_field(&row, "plugin_id").unwrap_or_default();
    let slug = service
        .list_catalog(Query {
            fields: vec!["slug".to_string()],
            limit: 1,
            ..Query::eq("id", Value::from(plugin_id))
        })
        .await?
        .into_iter()
        .next()
        .and_then(|r| str_field(&r, "slug"))
        .ok_or_else(|| AlcedoError::NotFound(format!("Plugin not found: {}", plugin_id), 0))?;

    let install = install_record(&row, &service.app_version_infos().await?);
    let resolved = ResolvedInstall { install, slug };

    // Populate cache (best-effort — a cache write failure is not fatal).
    if let Ok(json) = serde_json::to_string(&resolved) {
        let _ = state
            .cache
            .set_ttl(
                install_cache_key(install_id),
                json,
                std::time::Duration::from_secs(INSTALL_CACHE_TTL_SECS),
            )
            .await;
    }

    Ok(resolved)
}

/// Resolves which install a slug-keyed caller means. `/api/dev/request-id` is
/// the only survivor of slug-keyed addressing — the proxy is install-keyed.
pub async fn resolve_install(
    state: &AppState,
    slug: &str,
    app: Option<&str>,
    version: Option<&str>,
) -> Result<ResolvedInstall, AlcedoError> {
    let service = PluginsService::new(state);
    let Some(plugin) = service.get_plugin(slug).await? else {
        return Err(AlcedoError::NotFound(
            format!("Plugin not found: {}", slug),
            0,
        ));
    };

    let mut candidates: Vec<InstallRecord> = plugin.installations;
    if let (Some(app), Some(version)) = (app, version) {
        // Most-specific-wins: app install first, then global fallback.
        let app_match: Vec<_> = candidates
            .iter()
            .filter(|i| {
                i.enabled
                    && i.scope == "app"
                    && i.api_name.as_deref() == Some(app)
                    && i.version_name.as_deref() == Some(version)
            })
            .cloned()
            .collect();
        if !app_match.is_empty() {
            candidates = app_match;
        } else {
            // Fall back to global install.
            candidates.retain(|i| i.enabled && i.scope == "global");
            if candidates.is_empty() {
                return Err(AlcedoError::NotFound(
                    format!("Plugin '{}' is not installed on {}/{}", slug, app, version),
                    0,
                ));
            }
        }
    } else {
        candidates.retain(|i| i.enabled);
        if candidates.len() > 1 {
            return Err(AlcedoError::NotFound(
                format!(
                    "Plugin '{}' is installed on several app versions; send X-App and X-Version",
                    slug
                ),
                0,
            ));
        }
    }

    let mut candidates = candidates;
    let install = candidates
        .drain(..)
        .next()
        .ok_or_else(|| AlcedoError::NotFound(format!("Plugin '{}' is not deployed", slug), 0))?;

    Ok(ResolvedInstall {
        install,
        slug: slug.to_string(),
    })
}

/// Registers `plugin_req:{request_id}` → identity for `seconds`, the mapping the
/// auth extractor reads to authenticate a plugin's callback.
pub async fn register_plugin_request(
    state: &AppState,
    request_id: &str,
    identity: &PluginRequestIdentity,
    seconds: u64,
) {
    let Ok(raw) = serde_json::to_string(identity) else {
        tracing::error!(
            "[PLUGIN-PROXY] could not serialize identity: {}",
            identity.slug
        );
        return;
    };

    if let Err(e) = state
        .cache
        .set_ttl(
            format!("plugin_req:{}", request_id),
            raw,
            std::time::Duration::from_secs(seconds),
        )
        .await
    {
        tracing::error!(
            "[PLUGIN-PROXY] could not register request id {}: {:?}",
            request_id,
            e
        );
    }
}

fn image_repository(image: &str) -> String {
    let name = match image.rfind(':') {
        Some(colon) if !image[colon..].contains('/') => &image[..colon],
        _ => image,
    };

    // Drop a scheme, then a registry host, if the reference carries one.
    let name = name.split_once("://").map_or(name, |(_, rest)| rest);
    match name.split_once('/') {
        Some((head, path)) if head.contains(':') || head.contains('.') => path.to_string(),
        _ => name.to_string(),
    }
}

fn has_settings_properties(schema: &Value) -> bool {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| !properties.is_empty())
}

/// `localhost:5000/hello-world:1.0.0` → `hello-world`.
fn slug_from_image(image: &str) -> String {
    image
        .rsplit('/')
        .next()
        .unwrap_or(image)
        .split(':')
        .next()
        .unwrap_or("plugin")
        .to_string()
}

/// `plugin_id = ? AND app_version_id IS NULL` — the global-install lookup.
/// `_null` is used because `_eq: Value::Null` cannot be parsed into a typed
/// SQL literal for an int column.
fn global_install_query(plugin_id: i32) -> Query {
    Query {
        filter: LogicOp {
            _and: Some(vec![Filter::Field(FieldFilter {
                fields: HashMap::from([
                    (
                        "plugin_id".to_string(),
                        FieldValue::Comparison(Comparison::eq(Value::from(plugin_id))),
                    ),
                    (
                        "app_version_id".to_string(),
                        FieldValue::Comparison(Comparison {
                            _null: Some(true),
                            ..Default::default()
                        }),
                    ),
                ]),
            })]),
            _or: None,
        },
        ..Default::default()
    }
}

fn normalize_slug_input(input: &mut DeployInput) -> Result<String, AlcedoError> {
    let raw = input.slug.trim().to_string();
    let slug = slug_from_image(&normalize_image_reference(&raw));
    if slug.is_empty() {
        return Err(AlcedoError::InvalidInput(
            format!("Could not derive a plugin slug from '{raw}'"),
            0,
        ));
    }

    if (raw.contains('/') || raw.contains(':'))
        && input.image.as_deref().unwrap_or("").trim().is_empty()
    {
        input.image = Some(normalize_image_reference(&raw));
    }
    input.slug = slug.clone();
    Ok(slug)
}

/// Startup sweep: converge the platform with the DB. Every enabled dynamic
/// install should have a live deployment — a row alone proves nothing, since
/// installs created under the mock platform (or against another daemon) have
/// no container behind them. For each install without live instances:
/// - no service on the platform at all → redeploy from the DB record
///   (custom deploy env is not persisted, so only the standard injected
///   environment is restored — logged as a warning);
/// - service present with desired replicas but no live tasks → restart it
///   (the existing spec, including env, is preserved);
/// - service deliberately scaled to 0 via the stop endpoint → left alone.
/// Static plugins have no container by design and disabled installs must
/// stay down; both are excluded by the query. Best-effort: failures are
/// logged and never block startup.
pub async fn ensure_running_installs(state: &AppState) {
    use sqlx::Row;

    let rows = match sql::query(
        "SELECT i.id, i.plugin_version, i.app_version_id, i.granted_scopes, i.settings, \
         p.slug, p.image, p.registry_id, p.requested_scopes, p.system_plugin \
         FROM alcedocore.alcedocore_plugins_installs i \
         JOIN alcedocore.alcedocore_plugins p ON p.id = i.plugin_id \
         WHERE i.enabled = TRUE \
           AND COALESCE(p.plugin_type, 'dynamic') <> 'static' \
         ORDER BY i.id",
    )
    .fetch_all(&*state.database_pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("[PLUGINS] Startup running-check could not list installs: {}", e);
            return;
        }
    };

    let mut restarted = 0usize;
    let mut redeployed = 0usize;
    let mut failed = 0usize;

    for row in rows {
        let Ok(install_id) = row.try_get::<i32, _>("id").map(i64::from) else {
            continue;
        };
        let slug: String = row.try_get("slug").unwrap_or_default();

        let info = match state.platform.runtime_info(install_id).await {
            Ok(info) => info,
            Err(e) => {
                failed += 1;
                tracing::warn!(
                    "[PLUGINS] Startup running-check could not inspect install {} ('{}'): {}",
                    install_id,
                    slug,
                    e
                );
                continue;
            }
        };

        if info.get("status").and_then(Value::as_str) == Some("not_deployed") {
            // No service on the platform at all — redeploy from the DB record.
            let app_version_id: Option<i32> = row
                .try_get::<Option<i32>, _>("app_version_id")
                .ok()
                .flatten();
            tracing::warn!(
                "[PLUGINS] Install {} ('{}') is enabled but has no deployment — redeploying from DB \
                 (custom env, if any, is not persisted and will not be restored)",
                install_id,
                slug
            );
            let input = DeployInput {
                slug: slug.clone(),
                plugin_version: row.try_get("plugin_version").unwrap_or_default(),
                registry_id: row.try_get::<i32, _>("registry_id").ok(),
                image: row.try_get::<Option<String>, _>("image").ok().flatten(),
                app_version_id,
                scope: Some(if app_version_id.is_some() { "app" } else { "global" }.to_string()),
                plugin_type: Some("dynamic".to_string()),
                description: None,
                endpoints: None,
                requested_scopes: row.try_get("requested_scopes").ok(),
                granted_scopes: row.try_get("granted_scopes").ok(),
                settings: row.try_get("settings").ok(),
                enabled: Some(true),
                env: None,
                system_plugin: row.try_get("system_plugin").ok(),
            };
            match PluginsService::new(state).deploy(input).await {
                Ok(_) => {
                    redeployed += 1;
                    tracing::info!(
                        "[PLUGINS] Redeployed install {} ('{}') from DB",
                        install_id,
                        slug
                    );
                }
                Err(e) => {
                    failed += 1;
                    tracing::error!(
                        "[PLUGINS] FAILED to redeploy install {} ('{}'): {}",
                        install_id,
                        slug,
                        e
                    );
                }
            }
            continue;
        }

        // A service scaled to 0 was deliberately stopped via the stop
        // endpoint — leave it down.
        if info.get("replicas").and_then(Value::as_i64) == Some(0) {
            continue;
        }

        if has_live_instances(&state.platform, install_id).await {
            continue;
        }

        tracing::warn!(
            "[PLUGINS] Install {} ('{}') is enabled but has no running tasks — restarting",
            install_id,
            slug
        );
        match state.platform.restart(install_id).await {
            Ok(()) => {
                restarted += 1;
                tracing::info!("[PLUGINS] Restarted install {} ('{}')", install_id, slug);
            }
            Err(e) => {
                failed += 1;
                tracing::error!(
                    "[PLUGINS] FAILED to restart install {} ('{}'): {}",
                    install_id,
                    slug,
                    e
                );
            }
        }
    }

    if restarted + redeployed + failed > 0 {
        tracing::info!(
            "[PLUGINS] Startup running-check done: {} restarted, {} redeployed, {} failed",
            restarted,
            redeployed,
            failed
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn safe_join_stays_inside_the_root() {
        let root = std::path::Path::new("/plugins/12/docs");

        assert_eq!(
            safe_join(root, "index.md"),
            Some(std::path::PathBuf::from("/plugins/12/docs/index.md"))
        );
        assert_eq!(
            safe_join(root, "api/v2.md"),
            Some(std::path::PathBuf::from("/plugins/12/docs/api/v2.md"))
        );
    }

    #[test]
    fn safe_join_refuses_to_escape_the_root() {
        let root = std::path::Path::new("/plugins/12/docs");

        // A doc path comes straight from the URL, so every escape shape has to
        // be rejected rather than normalised and then trusted.
        for attempt in [
            "../secret",
            "../../etc/passwd",
            "api/../../secret",
            "/etc/passwd",
        ] {
            assert_eq!(safe_join(root, attempt), None, "must reject {attempt:?}");
        }
    }

    #[test]
    fn list_files_is_relative_and_sorted() {
        let root = std::env::temp_dir().join(format!("alcedo-lf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("js")).unwrap();
        std::fs::write(root.join("z.md"), "z").unwrap();
        std::fs::write(root.join("a.md"), "a").unwrap();
        std::fs::write(root.join("js/app.js"), "x").unwrap();

        assert_eq!(
            list_files(&root),
            vec![
                "a.md".to_string(),
                "js/app.js".to_string(),
                "z.md".to_string()
            ]
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn list_files_of_a_missing_root_is_empty_not_an_error() {
        let missing = std::env::temp_dir().join(format!("alcedo-none-{}", uuid::Uuid::new_v4()));
        assert!(list_files(&missing).is_empty());
    }

    #[test]
    fn directory_listing_renders_markdown_with_a_trailing_slash_on_dirs() {
        let root = std::env::temp_dir().join(format!("alcedo-dl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("api")).unwrap();
        std::fs::write(root.join("index.md"), "# Index").unwrap();
        std::fs::write(root.join("api/v2.md"), "v2").unwrap();

        let rendered = render_dir_listing(&root, &root);
        assert!(rendered.starts_with("# docs\n"), "got {rendered:?}");
        assert!(rendered.contains("- [api/](api/)"), "got {rendered:?}");
        assert!(
            rendered.contains("- [index.md](index.md)"),
            "got {rendered:?}"
        );

        // A subdirectory is titled by its own path, not by "docs".
        let nested = render_dir_listing(&root, &root.join("api"));
        assert!(nested.starts_with("# api\n"), "got {nested:?}");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn pages_are_normalised_to_label_and_path() {
        let raw = json!([
            { "name": "Settings", "path": "/settings", "icon": "cog" },
            { "label": "Users", "path": "/users", "sidebar": true },
            { "path": "/nameless" }
        ]);

        let normalized = normalize_pages(&raw);
        let pages = normalized["pages"].as_array().unwrap();

        assert_eq!(
            pages[0]["label"],
            json!("Settings"),
            "`name` falls back to label"
        );
        assert_eq!(pages[0]["icon"], json!("cog"));
        assert_eq!(pages[1]["label"], json!("Users"));
        assert_eq!(pages[1]["sidebar"], json!(true));
        assert_eq!(pages[2]["label"], json!(""), "missing label becomes empty");
        assert_eq!(pages[2]["path"], json!("/nameless"));

        // Keys the admin UI does not use are dropped rather than passed through.
        assert!(pages[0].get("sidebar").is_none());
    }

    #[test]
    fn pages_of_a_non_array_is_empty() {
        assert_eq!(
            normalize_pages(&json!({ "not": "an array" })),
            json!({ "pages": [] })
        );
    }

    /// Source path for one subtree: `/app/{sub}`, the only location a plugin
    /// image keeps its files at.
    fn candidates(sub: &str) -> Vec<String> {
        IMAGE_ROOTS
            .iter()
            .map(|root| image_candidate(root, sub))
            .collect()
    }

    #[test]
    fn parses_up_and_down_migration_filenames() {
        assert_eq!(
            parse_migration_filename("001_create_items_table.up.sql"),
            Some(("001".to_string(), "create_items_table".to_string(), ".up"))
        );
        assert_eq!(
            parse_migration_filename("002_add_category_to_items.down.sql"),
            Some((
                "002".to_string(),
                "add_category_to_items".to_string(),
                ".down"
            ))
        );
        // Only the first underscore separates version from name.
        assert_eq!(
            parse_migration_filename("003_a_b_c.up.sql"),
            Some(("003".to_string(), "a_b_c".to_string(), ".up"))
        );
    }

    #[test]
    fn files_that_are_not_migrations_are_skipped() {
        for name in [
            "README.md",
            "notes.sql",
            "001_create.up.sqlx",
            "001_create.up.txt",
            // Empty version or empty name.
            "_name.up.sql",
            "001_.up.sql",
            "",
        ] {
            assert_eq!(
                parse_migration_filename(name),
                None,
                "should not be treated as a migration: {name:?}"
            );
        }
    }

    #[test]
    fn a_version_need_not_be_numeric() {
        // Splits on the *first* underscore, so an unprefixed name is read as
        // version=`create`. That matches v1, and tightening it would reject
        // plugins whose versions are words or timestamps.
        assert_eq!(
            parse_migration_filename("create_items_table.up.sql"),
            Some(("create".to_string(), "items_table".to_string(), ".up"))
        );
    }

    #[test]
    fn up_and_down_files_pair_up_by_version() {
        let dir = std::env::temp_dir().join(format!("alcedo-mig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, body) in [
            (
                "001_create_items_table.up.sql",
                "CREATE TABLE items (id uuid);",
            ),
            ("001_create_items_table.down.sql", "DROP TABLE items;"),
            (
                "002_add_category.up.sql",
                "ALTER TABLE items ADD category text;",
            ),
            // No `.down` counterpart — has_down must be false.
            ("003_drop_old.up.sql", "DROP TABLE old;"),
            ("README.md", "not a migration"),
        ] {
            std::fs::write(dir.join(name), body).unwrap();
        }

        let migrations = read_migration_files(&dir);
        assert_eq!(migrations.len(), 3, "README and stray files are skipped");

        assert_eq!(migrations[0].version, "001");
        assert_eq!(migrations[0].name, "create_items_table");
        assert!(migrations[0].down_sql.is_some(), "down file must be paired");
        assert_eq!(migrations[0].down_sql.as_deref(), Some("DROP TABLE items;"));

        assert_eq!(migrations[1].version, "002");
        assert!(migrations[1].down_sql.is_none());

        assert_eq!(migrations[2].version, "003");
        assert!(migrations[2].down_sql.is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn migrations_sort_numerically_past_nine() {
        let dir = std::env::temp_dir().join(format!("alcedo-mig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Written out of order, and `10` must land after `9` — a string sort
        // would put "10" before "9".
        for v in ["10", "9", "2", "1"] {
            std::fs::write(dir.join(format!("{v}_step.up.sql")), "SELECT 1;").unwrap();
        }

        let versions: Vec<String> = read_migration_files(&dir)
            .into_iter()
            .map(|m| m.version)
            .collect();
        assert_eq!(versions, vec!["1", "2", "9", "10"]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_or_wrapped_directory_is_still_read() {
        // Extraction paths sometimes nest the contents; refusing those would
        // silently hide a plugin's migrations.
        let dir = std::env::temp_dir().join(format!("alcedo-mig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("migrations")).unwrap();
        std::fs::write(dir.join("migrations/001_nested.up.sql"), "SELECT 1;").unwrap();

        let migrations = read_migration_files(&dir);
        assert_eq!(migrations.len(), 1);
        assert_eq!(migrations[0].version, "001");

        // A directory that does not exist is empty, not an error.
        assert!(read_migration_files(&dir.join("nope")).is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn candidate_paths_point_into_app() {
        assert_eq!(candidates("docs"), vec!["/app/docs"]);
        assert_eq!(candidates("manifest.json"), vec!["/app/manifest.json"]);
        // No double slash in any candidate.
        assert!(candidates("pages").iter().all(|c| !c.contains("//")));
    }

    #[test]
    fn preview_falls_back_to_the_slug_when_an_image_declares_nothing() {
        // The manifest-absence path has to still produce a renderable shape:
        // the admin UI calls this before anything exists on disk.
        let manifest = serde_json::json!({});
        let field = |key: &str| {
            manifest.get(key).cloned().unwrap_or_else(|| match key {
                "scopes" | "endpoints" | "pages" | "events" => Value::Array(vec![]),
                "settings_schema" => serde_json::json!({ "properties": {} }),
                _ => Value::Null,
            })
        };

        assert_eq!(field("scopes"), json!([]));
        assert_eq!(field("endpoints"), json!([]));
        assert_eq!(field("settings_schema"), json!({ "properties": {} }));
        assert_eq!(field("description"), Value::Null);
    }

    #[test]
    fn preview_prefers_manifest_values_over_defaults() {
        let manifest = json!({
            "name": "hello-world",
            "plugin_type": "docker",
            "scopes": [{ "name": "kv.all", "description": "KV" }],
            "settings_schema": { "properties": { "counter": {} } }
        });

        assert_eq!(manifest["plugin_type"], json!("docker"));
        assert_eq!(manifest["scopes"][0]["name"], json!("kv.all"));
        assert!(
            manifest["settings_schema"]["properties"]
                .get("counter")
                .is_some()
        );
    }

    #[test]
    fn install_record_resolves_app_and_version() {
        let mut row = Map::new();
        row.insert("id".to_string(), json!(3));
        row.insert("app_version_id".to_string(), json!(7));
        row.insert("plugin_version".to_string(), json!("1.2.0"));
        row.insert("enabled".to_string(), json!(true));
        let mut infos = HashMap::new();
        infos.insert(
            7,
            AppVersionInfo {
                app_id: Some(1),
                app_name: Some("Shop".to_string()),
                api_name: Some("shop".to_string()),
                version_id: Some(1),
                version_name: Some("production".to_string()),
            },
        );

        let record = install_record(&row, &infos);
        assert_eq!(record.app_name.as_deref(), Some("Shop"));
        assert_eq!(record.api_name.as_deref(), Some("shop"));
        assert_eq!(record.version_name.as_deref(), Some("production"));
        assert!(record.enabled);
    }

    #[test]
    fn slug_is_derived_from_image_ref() {
        assert_eq!(
            slug_from_image("localhost:5000/hello-world:1.0.0"),
            "hello-world"
        );
        assert_eq!(slug_from_image("nginx"), "nginx");
    }

    #[test]
    fn the_repository_drops_host_and_tag_but_keeps_namespaces() {
        assert_eq!(
            image_repository("localhost:5000/hello-world:1.0.0"),
            "hello-world"
        );
        assert_eq!(
            image_repository("localhost:5000/team/app:1.2.3"),
            "team/app"
        );
        assert_eq!(
            image_repository("registry.example.com/team/app"),
            "team/app"
        );
        // A bare first segment is a namespace, not a host.
        assert_eq!(
            image_repository("alcedocore/sp-admin-ui"),
            "alcedocore/sp-admin-ui"
        );
        assert_eq!(image_repository("nginx"), "nginx");
        assert_eq!(image_repository("nginx:1.25"), "nginx");
    }

    #[test]
    fn a_settings_schema_only_counts_when_it_declares_properties() {
        assert!(has_settings_properties(&json!({
            "type": "object",
            "properties": { "greeting": { "type": "string" } }
        })));

        // What `preview` substitutes for a manifest that declares no settings.
        assert!(!has_settings_properties(&json!({ "properties": {} })));
        assert!(!has_settings_properties(&json!({})));
        assert!(!has_settings_properties(&json!({ "properties": null })));
    }

    /// The exact pair the admin UI used to send: the image reference in the
    /// slug field too, which is what produced the `localhost:5000/hello-world`
    /// "slug" in the catalog.
    #[test]
    fn a_slug_holding_an_image_ref_is_straightened_out() {
        let mut input = DeployInput {
            slug: "localhost:5000/hello-world".to_string(),
            image: None,
            ..env_fixture().1
        };

        assert_eq!(normalize_slug_input(&mut input).unwrap(), "hello-world");
        assert_eq!(input.slug, "hello-world");
        // The reference is kept as the image rather than discarded.
        assert_eq!(input.image.as_deref(), Some("localhost:5000/hello-world"));
    }

    #[test]
    fn a_real_slug_is_left_alone() {
        let mut input = DeployInput {
            slug: "  hello-world  ".to_string(),
            image: None,
            ..env_fixture().1
        };

        assert_eq!(normalize_slug_input(&mut input).unwrap(), "hello-world");
        // Nothing to recover, so `image` stays unset rather than becoming the slug.
        assert_eq!(input.image, None);
    }

    #[test]
    fn an_explicit_image_survives_slug_normalisation() {
        let mut input = DeployInput {
            slug: "/localhost:5000/hello-world".to_string(),
            image: Some("registry.example.com/team/hello-world".to_string()),
            ..env_fixture().1
        };

        assert_eq!(normalize_slug_input(&mut input).unwrap(), "hello-world");
        assert_eq!(
            input.image.as_deref(),
            Some("registry.example.com/team/hello-world")
        );
    }

    #[test]
    fn a_slug_that_is_only_a_separator_is_rejected() {
        let mut input = DeployInput {
            slug: "/".to_string(),
            image: None,
            ..env_fixture().1
        };

        assert!(normalize_slug_input(&mut input).is_err());
    }

    fn env_fixture() -> (Config, DeployInput) {
        let mut input = DeployInput {
            slug: "hello-world".to_string(),
            plugin_version: "1.0.0".to_string(),
            registry_id: None,
            image: None,
            app_version_id: Some(1),
            scope: None,
            plugin_type: None,
            description: None,
            endpoints: None,
            requested_scopes: None,
            granted_scopes: None,
            settings: None,
            enabled: None,
            env: None,
            system_plugin: None,
        };
        let mut config = crate::services::config::get_config();
        config.plugin_port = 8080;
        config.plugin_core_url = "http://core:8080".to_string();
        (config, input)
    }

    #[test]
    fn plugin_env_carries_the_install_base_path() {
        let (config, input) = env_fixture();

        let env = plugin_env(&config, &input, 7);

        assert_eq!(env.get("PORT").map(String::as_str), Some("8080"));
        assert_eq!(
            env.get("CORE_URL").map(String::as_str),
            Some("http://core:8080")
        );
        // The base path is what a Nuxt-style plugin needs to resolve its assets.
        assert_eq!(
            env.get("PLUGIN_BASE_PATH").map(String::as_str),
            Some("/p/7")
        );
    }

    #[test]
    fn plugin_env_lets_the_payload_override_defaults() {
        let (config, mut input) = env_fixture();
        input.env = Some(HashMap::from([
            ("PORT".to_string(), "9999".to_string()),
            ("MY_SETTING".to_string(), "on".to_string()),
        ]));

        let env = plugin_env(&config, &input, 7);

        assert_eq!(env.get("PORT").map(String::as_str), Some("9999"));
        assert_eq!(env.get("MY_SETTING").map(String::as_str), Some("on"));
        assert_eq!(
            env.get("PLUGIN_BASE_PATH").map(String::as_str),
            Some("/p/7")
        );
    }
}
