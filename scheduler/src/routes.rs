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
        .route("/jobs/:job_id", get(jobs::get_job::handle_get_job));

    let auth_routes = Router::new()
        .route("/jobs/:job_id", delete(jobs::cancel_job::handle_cancel_job))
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

    async fn send(method: &str, uri: &str, auth: Option<&str>) -> axum::http::StatusCode {
        use std::time::Duration;

        use axum::body::Body;
        use sqlx::postgres::PgPoolOptions;
        use tower::Service;

        use crate::{repository::Repositories, service_scaler::ServiceScalerRegistry};

        if std::env::var("DATABASE_URL").is_err() {
            std::env::set_var("DATABASE_URL", "postgres://127.0.0.1:1/unused");
        }
        // The pool never connects; handlers that reach the database fail fast.
        let pool = PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let state = Arc::new(AppState::new(
            Arc::new(Repositories::new(pool)),
            Arc::new(ServiceScalerRegistry::new()),
        ));
        let mut router = create_routes().with_state(state);

        let mut request = Request::builder().method(method).uri(uri);
        if let Some(value) = auth {
            request = request.header("Authorization", value);
        }
        router
            .call(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn cancel_job_requires_token_but_get_job_does_not() {
        let uri = "/jobs/00000000-0000-4000-8000-000000000001";
        let unauthorized = axum::http::StatusCode::UNAUTHORIZED;

        assert_eq!(send("DELETE", uri, None).await, unauthorized);
        assert_eq!(
            send("DELETE", uri, Some("Bearer wrong")).await,
            unauthorized
        );
        assert_ne!(send("GET", uri, None).await, unauthorized);
    }
}
