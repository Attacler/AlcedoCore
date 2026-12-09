use axum::{Json, Router, extract::State, http::HeaderMap, routing::put};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::{
    AppState,
    controllers::require_admin,
    middelware::auth::AuthLevel,
    services::{
        errors::AlcedoError,
        respond::{JSendResponse, success},
        sessions,
    },
    utils::session_cookie::read_session_cookie,
};

/// Session-scoped dev mode flag, mounted at `/api/platform/devmode`.
pub fn devmode_controller() -> Router<AppState> {
    Router::new().route("/", put(set_devmode))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct DevModeRequest {
    pub enable: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DevModeResponse {
    pub enabled: bool,
}

/// Enables or disables dev mode for the caller's session. While enabled, the
/// core omits CSP and CORS headers on responses to this session so a plugin
/// dev server on another origin can be reached from the admin UI.
#[utoipa::path(put, path = "/api/platform/devmode", tag = "Dev",
    request_body = DevModeRequest,
    responses((status = OK, body = JSendResponse<DevModeResponse>))
)]
async fn set_devmode(
    State(state): State<AppState>,
    auth_level: AuthLevel,
    headers: HeaderMap,
    Json(body): Json<DevModeRequest>,
) -> Result<Json<JSendResponse<DevModeResponse>>, AlcedoError> {
    require_admin(&state, auth_level).await?;
    let session_id = read_session_cookie(&headers, &state.config.session_cookie_name)
        .ok_or_else(AlcedoError::UnAuthenticated)?;
    sessions::set_devmode(
        &state.cache,
        &session_id,
        body.enable,
        std::time::Duration::from_secs(state.config.session_ttl_seconds as u64),
    )
    .await?;
    Ok(Json(success(DevModeResponse {
        enabled: body.enable,
    })))
}
