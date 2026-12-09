use std::sync::Arc;

use axum::{
    debug_handler,
    extract::{Path, Query, State},
    http::HeaderMap,
};
use axum_extra::extract::WithRejection;
use common::api_response::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{debug, error, info};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::{
    job_repository::JobWithSubJobsWithData, routes::is_authorized, state::AppState,
    sub_job_repository::SubJobType,
};

#[derive(Deserialize, ToSchema, IntoParams)]
pub struct GetJobPathParams {
    job_id: Uuid,
}

#[derive(Serialize, Deserialize, ToSchema, IntoParams)]
pub struct GetJobQueryParams {
    #[schema(example = "false")]
    pub extended: Option<bool>,
}

#[derive(Serialize, ToSchema)]
pub struct GetJobResponse {
    summary: JobSummary,
    #[serde(flatten)]
    job: JobWithSubJobsWithData,
}

#[derive(Serialize, ToSchema)]
pub struct DownloadSpeed {
    sub_job_id: Uuid,
    download_speed: f64,
    average_time_to_first_byte_ms: f64,
}

#[derive(Serialize, ToSchema)]
pub struct JobSummary {
    pub max_download_speed: Option<f64>,
    pub download_speeds: Option<Vec<DownloadSpeed>>,
    pub average_end_latency: Option<f64>,
    pub average_gateway_latency: Option<f64>,
}

/// Get the job with sub jobs and worker data
#[utoipa::path(
    get,
    path = "/jobs/{job_id}",
    params (
        GetJobPathParams,
        GetJobQueryParams
    ),
    description = r#"
**Get the job with sub jobs and worker data.**

Without a valid `Authorization: Bearer <token>` header, jobs that are not finished
(`Created`, `Pending`, `Processing`) hide their target: `url` is an empty string and
`details.entity` and `details.note` are omitted. Its sub jobs return no worker data,
so the summary speeds are 0 until the job finishes.

Each `worker_data` item holds one worker's results in `download`, `ping` and `head`.
`is_success` follows the download result. A failed `download` has these fields:

- `error`: the error text
- `code`: what went wrong, one of the codes below
- `http_status`: the HTTP status for `HTTP_STATUS`, otherwise `null`

Download error codes:

- `WORKER_LATE`: the worker got the job after its start time and did not download
- `TIMEOUT`: the connection or the request to the target timed out
- `CONNECT`: the worker could not connect to the target, DNS errors included
- `HTTP_STATUS`: the target answered with a status other than 2xx
- `BODY`: reading the response body failed
- `EMPTY_BODY`: the target sent no bytes within the 60 s download window
- `REQUEST_OTHER`: any other request error
- `UNKNOWN`: a code that this scheduler version does not know

Results saved before version 1.2.0 have no `code` and no `http_status`.
"#,
    security((), ("bearer_auth" = [])),
    responses(
        (status = 200, description = "Job Data", body = GetJobResponse),
        (status = 400, description = "Bad Request", body = ErrorResponse),
        (status = 500, description = "Internal Server Error", body = ErrorResponse),
    ),
    tags = ["Jobs"],
)]
#[debug_handler]
pub async fn handle_get_job(
    WithRejection(Path(path), _): WithRejection<Path<GetJobPathParams>, ApiResponse<ErrorResponse>>,
    Query(query): Query<GetJobQueryParams>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<ApiResponse<GetJobResponse>, ApiResponse<()>> {
    let job_id = path.job_id;
    let extended = query.extended.unwrap_or(false);

    info!("Getting data for job_id: {}", job_id);

    let mut job = state
        .repo
        .job
        .get_job_by_id_with_subjobs_and_data(job_id, extended)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => not_found("Job data not found"),
            _ => {
                error!("Failed to get data from the database: {:?}", e);
                bad_request("Failed to get data from the database")
            }
        })?;

    debug!("Job data found for job_id: {} {:?}", job_id, job);

    if !is_authorized(&headers) {
        job.hide_target_if_unfinished();
    }

    let download_speeds_iter = job
        .sub_jobs
        .iter()
        .filter(|sub_job| sub_job.r#type == SubJobType::CombinedDHP)
        .map(|sub_job| {
            let sub_job_download_speed = sub_job.worker_data.iter().map(|wd| {
                wd.download
                    .get("download_speed")
                    .unwrap_or(&json!(0.0))
                    .as_f64()
                    .unwrap_or(0.0)
            });

            let sub_job_ttfb = sub_job.worker_data.iter().map(|wd| {
                wd.download
                    .get("time_to_first_byte_ms")
                    .unwrap_or(&json!(0.0))
                    .as_f64()
                    .unwrap_or(0.0)
            });

            let sub_job_ttfb_sum = sub_job_ttfb.sum::<f64>();
            let worker_count = sub_job.worker_data.len() as f64;
            let average_ttfb = if worker_count > 0.0 {
                sub_job_ttfb_sum / worker_count
            } else {
                0.0
            };

            DownloadSpeed {
                sub_job_id: sub_job.id,
                download_speed: sub_job_download_speed.sum::<f64>(),
                average_time_to_first_byte_ms: average_ttfb,
            }
        });

    let download_speeds: Vec<DownloadSpeed> = download_speeds_iter.collect();

    let max_download_speed = download_speeds
        .iter()
        .map(|ds| ds.download_speed)
        .max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        .unwrap_or(0.0);

    Ok(ok_response(GetJobResponse {
        job,
        summary: JobSummary {
            max_download_speed: Some(max_download_speed),
            download_speeds: Some(download_speeds),
            average_end_latency: None,
            average_gateway_latency: None,
        },
    }))
}
