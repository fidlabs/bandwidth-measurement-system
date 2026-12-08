use std::sync::Arc;

use axum::{
    debug_handler,
    extract::{Query, State},
    http::HeaderMap,
};
use axum_extra::extract::WithRejection;
use common::api_response::*;
use serde::{Deserialize, Serialize};
use tracing::error;
use utoipa::{IntoParams, ToSchema};

use crate::{job_repository::JobWithSubJobs, routes::is_authorized, state::AppState};

#[derive(Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct GetJobsQueryParams {
    #[schema(example = 0)]
    page: Option<i64>,
    #[schema(example = 100)]
    limit: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct GetJobsResponse(pub Vec<JobWithSubJobs>);

/// Get paginated jobs with sub jobs
#[utoipa::path(
    get,
    path = "/jobs",
    params (GetJobsQueryParams),
    description = r#"
**Get paginated jobs with sub jobs.**

Without a valid `Authorization: Bearer <token>` header, jobs that are not finished
(`Created`, `Pending`, `Processing`) hide their target: `url` is an empty string and
`details.entity` and `details.note` are omitted.
"#,
    security((), ("bearer_auth" = [])),
    responses(
        (status = 200, description = "Jobs Data", body = GetJobsResponse),
        (status = 400, description = "Bad Request", body = ErrorResponse),
        (status = 500, description = "Internal Server Error", body = ErrorResponse),
    ),
    tags = ["Jobs"],
)]
#[debug_handler]
pub async fn handle_get_jobs(
    WithRejection(Query(params), _): WithRejection<
        Query<GetJobsQueryParams>,
        ApiResponse<ErrorResponse>,
    >,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<ApiResponse<GetJobsResponse>, ApiResponse<()>> {
    let mut jobs = state
        .repo
        .job
        .get_jobs_with_subjobs(
            params.page.unwrap_or(0),
            params.limit.unwrap_or(100).max(100),
        )
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => not_found("Job not found"),
            _ => {
                error!("Failed to get job from the database: {:?}", e);
                bad_request("Failed to get job from the database")
            }
        })?;

    if !is_authorized(&headers) {
        jobs.iter_mut()
            .for_each(JobWithSubJobs::hide_target_if_unfinished);
    }

    Ok(ok_response(GetJobsResponse(jobs)))
}
