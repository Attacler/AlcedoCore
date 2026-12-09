use axum::{
    body::Body,
    extract::{Request, State},
    http::header,
    middleware::Next,
    response::Response,
};

use crate::{
    AppState,
    services::{permissions::cache::cached_identity, sessions},
    utils::session_cookie::read_session_cookie,
};

/// Adds security headers to every response. All values come from
/// `Config::security_headers` (env-overridable, with defaults).
///
/// When the caller's session has dev mode enabled (admin-only
/// `/api/platform/devmode`) and the session still belongs to an admin user,
/// CSP and CORS headers are stripped so a plugin dev server on another origin
/// is reachable from the admin UI.
pub async fn security_headers_middleware(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let devmode = match read_session_cookie(request.headers(), &state.config.session_cookie_name) {
        Some(session_id) => match sessions::resolve(&state.cache, &session_id).await {
            Some(user_id) => {
                // Hot path is one cache GET via the cached identity layer (the DB
                // is only hit on a cache miss); UsersService::update invalidates
                // the key on promotion/demotion. Only admins reach the devmode
                // flag lookup, so non-admin sessions never hit that cache key.
                let is_admin = cached_identity(&state, "alcedocore", user_id)
                    .await
                    .map(|identity| identity.is_admin)
                    .unwrap_or(false);
                is_admin && sessions::devmode_enabled(&state.cache, &session_id).await
            }
            None => false,
        },
        None => false,
    };

    let mut response = next.run(request).await;
    let headers = response.headers_mut();

    if devmode {
        headers.remove(header::CONTENT_SECURITY_POLICY);
        headers.remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
        headers.remove(header::ACCESS_CONTROL_ALLOW_METHODS);
        headers.remove(header::ACCESS_CONTROL_ALLOW_HEADERS);
        headers.remove(header::ACCESS_CONTROL_EXPOSE_HEADERS);
        headers.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
        headers.remove(header::ACCESS_CONTROL_MAX_AGE);
        return response;
    }

    let cfg = &state.config.security_headers;

    headers.insert(header::STRICT_TRANSPORT_SECURITY, cfg.hsts.parse().unwrap());
    headers.insert(
        header::X_FRAME_OPTIONS,
        cfg.x_frame_options.parse().unwrap(),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        cfg.x_content_type_options.parse().unwrap(),
    );
    headers.insert(
        header::REFERRER_POLICY,
        cfg.referrer_policy.parse().unwrap(),
    );
    headers.insert(
        "Permissions-Policy",
        cfg.permissions_policy.parse().unwrap(),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        cfg.content_security_policy.parse().unwrap(),
    );

    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, http::Request, middleware, routing::get};
    use tower::ServiceExt;

    async fn headers_for(state: AppState, cookie: Option<&str>) -> header::HeaderMap {
        let app = Router::new().route("/x", get(|| async { "ok" })).layer(
            middleware::from_fn_with_state(state.clone(), security_headers_middleware),
        );
        let mut req = Request::builder().uri("/x");
        if let Some(cookie) = cookie {
            req = req.header(header::COOKIE, cookie);
        }
        app.oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .headers()
            .clone()
    }

    async fn session_for(state: &AppState, email: &str, is_admin: bool) -> String {
        let existing: Option<uuid::Uuid> = crate::utils::sql::query_scalar(
            "SELECT id FROM alcedocore.alcedocore_users WHERE email = $1",
        )
        .bind(email)
        .fetch_optional(&*state.database_pool)
        .await
        .unwrap();
        let user_id = existing.unwrap_or_else(uuid::Uuid::new_v4);
        crate::utils::sql::query(
            "INSERT INTO alcedocore.alcedocore_users (id, email, password_hash, is_admin) \
             VALUES ($1, $2, 'x', $3) \
             ON CONFLICT (id) DO UPDATE SET is_admin = EXCLUDED.is_admin",
        )
        .bind(user_id)
        .bind(email)
        .bind(is_admin)
        .execute(&*state.database_pool)
        .await
        .unwrap();
        crate::services::sessions::create(
            state,
            user_id,
            None,
            std::time::Duration::from_secs(60),
            None,
        )
        .await
        .unwrap()
        .to_string()
    }

    #[tokio::test]
    async fn devmode_session_strips_csp_and_cors_headers() {
        let state = crate::utils::test_utils::get_app_state().await;
        let name = state.config.session_cookie_name.clone();

        let admin_session = session_for(&state, "devmode-admin@test.dev", true).await;
        let user_session = session_for(&state, "devmode-user@test.dev", false).await;
        for sid in [&admin_session, &user_session] {
            crate::services::sessions::set_devmode(
                &state.cache,
                sid,
                true,
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap();
        }

        // Admin session with devmode on: CSP and CORS stripped.
        let admin = headers_for(state.clone(), Some(&format!("{}={}", name, admin_session))).await;
        assert!(admin.get(header::CONTENT_SECURITY_POLICY).is_none());
        assert!(admin.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

        // Non-admin session with the devmode flag set: headers kept.
        let user = headers_for(state.clone(), Some(&format!("{}={}", name, user_session))).await;
        assert!(user.get(header::CONTENT_SECURITY_POLICY).is_some());

        let anon = headers_for(state.clone(), None).await;
        assert!(anon.get(header::CONTENT_SECURITY_POLICY).is_some());
    }
}
