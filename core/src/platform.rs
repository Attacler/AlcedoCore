use axum::{Router, routing::get};

use crate::{controllers, services::app_state::AppState};

pub fn platform_controller() -> Router<AppState> {
    return Router::new()
        .nest("/auth", controllers::auth::auth_controller())
        .nest("/users", controllers::users::users_controller())
        .nest("/sessions", controllers::sessions::sessions_controller())
        .nest("/apps", controllers::apps::apps_controller())
        .nest("/versions", controllers::versions::versions_controller())
        .nest(
            "/developer-keys",
            controllers::developer_keys::developer_keys_controller(),
        )
        .route("/me/apps", get(controllers::apps::me_apps))
        .route("/app-versions", get(controllers::apps::list_app_versions))
        .route(
            "/users/{id}/app-access",
            get(controllers::apps::get_user_app_access)
                .put(controllers::apps::set_user_app_access),
        )
        .nest("/settings", controllers::settings::settings_controller())
        .nest(
            "/settings/route-mappings",
            controllers::route_mappings::route_mappings_controller(),
        )
        .nest("/logs", controllers::logs::logs_platform_controller())
        .nest(
            "/registries",
            controllers::registries::registries_controller(),
        )
        .nest("/plugins", controllers::plugins::plugins_controller())
        .nest("/devmode", controllers::devmode::devmode_controller());
}
