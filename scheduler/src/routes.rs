use std::sync::Arc;

use axum::{
    extract::Request,
    http::HeaderMap,
    middleware::{self, Next},
    response::Response,
    routing::{delete, get, post, put},
    Router,
};
use common::api_response::*;

use crate::{
    api::{healthcheck, jobs, services},
    config::CONFIG,
    state::AppState,
};

fn bearer_matches(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get("Authorization")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == format!("Bearer {token}"))
}

pub fn is_authorized(headers: &HeaderMap) -> bool {
    bearer_matches(headers, &CONFIG.auth_token)
}

async fn auth(req: Request, next: Next) -> Result<Response, ApiResponse<()>> {
    if is_authorized(req.headers()) {
        return Ok(next.run(req).await);
    }
    Err(unauthorized("Unauthorized"))
}

pub fn create_routes() -> Router<Arc<AppState>> {
    let routes = Router::new()
        .route("/healthcheck", get(healthcheck::handle_healthcheck))
        .route("/jobs", post(jobs::create_job::handle_create_job))
        .route("/jobs", get(jobs::get_jobs::handle_get_jobs))
        .route("/jobs/:job_id", get(jobs::get_job::handle_get_job))
        .route("/jobs/:job_id", delete(jobs::cancel_job::handle_cancel_job));

    let auth_routes = Router::new()
        .route(
            "/services",
            get(services::get_services::handle_get_services),
        )
        .route(
            "/services",
            post(services::create_service::handle_create_service),
        )
        .route(
            "/services/scale/down/all",
            post(services::services_scale_down_all::handle_services_scale_down_all),
        )
        .route(
            "/services/:service_id",
            put(services::update_service::handle_update_service),
        )
        .route(
            "/services/:service_id",
            delete(services::delete_service::handle_delete_service),
        )
        .route(
            "/services/:service_id/scale/info",
            get(services::services_info::handle_services_info),
        )
        .route(
            "/services/:service_id/scale/up",
            post(services::services_scale_up::handle_services_scale_up),
        )
        .route(
            "/services/:service_id/scale/down",
            post(services::services_scale_down::handle_services_scale_down),
        )
        .layer(middleware::from_fn(auth));

    routes.merge(auth_routes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("Authorization", value.parse().unwrap());
        headers
    }

    #[test]
    fn bearer_matches_only_the_exact_token() {
        assert!(bearer_matches(&headers_with("Bearer secret"), "secret"));
        assert!(!bearer_matches(&headers_with("Bearer wrong"), "secret"));
        assert!(!bearer_matches(&headers_with("secret"), "secret"));
        assert!(!bearer_matches(&HeaderMap::new(), "secret"));
    }
}
