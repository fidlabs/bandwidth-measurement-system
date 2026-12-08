use axum::{
    debug_handler,
    extract::{Json, State},
};
use axum_extra::extract::WithRejection;
use chrono::{DateTime, Utc};
use color_eyre::Result;
use common::api_response::*;
use rand::Rng;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{debug, error, info};
use url::Url;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    job_repository::{Job, JobDetails, JobStatus, JobWithSubJobs},
    state::AppState,
    sub_job_repository::{SubJob, SubJobDetails, SubJobStatus, SubJobType},
    Repositories,
};

#[derive(Deserialize, ToSchema, Debug)]
pub struct CreateJobInput {
    #[schema(
        example = "http://yablufc.ddns.net:7878/piece/baga6ea4seaqb4lqf6fzjomlnhn3jahwxg52ewgcbjelzyflqjjuc7by224hbwla"
    )]
    pub url: String,
    #[schema(example = "us_east")]
    pub routing_key: String,
    #[schema(minimum = 1, maximum = 40)]
    pub worker_count: Option<i64>,
    pub entity: Option<String>,
    pub note: Option<String>,
    #[schema(minimum = 10, maximum = 1024)]
    pub size_mb: Option<i64>,
    #[schema(minimum = 100, maximum = 1000)]
    pub log_interval_ms: Option<i64>,
    /// Caller-supplied job id that makes the request safe to retry.
    /// If a job with this id exists and was created with the same parameters, it is returned instead of a new one.
    /// If its parameters differ, the request fails with 409.
    pub job_id: Option<Uuid>,
    /// RFC 3339 time after which no stage of the job starts.
    /// A job with stages left at this time is marked `Failed` with `details.error` set.
    /// Must be in the future for a new job.
    #[schema(example = "2026-01-01T12:00:00Z")]
    pub not_after: Option<DateTime<Utc>>,
}

#[derive(Serialize, ToSchema)]
pub struct CreateJobResponse {
    #[serde(flatten)]
    pub job: Job,
    pub sub_jobs: Vec<SubJob>,
}

impl From<JobWithSubJobs> for CreateJobResponse {
    fn from(job: JobWithSubJobs) -> Self {
        CreateJobResponse {
            job: Job {
                id: job.id,
                url: job.url,
                routing_key: job.routing_key,
                status: job.status,
                details: job.details,
            },
            sub_jobs: job.sub_jobs.0,
        }
    }
}

#[derive(Debug)]
struct CreateJobParams {
    pub url: Url,
    pub routing_key: String,
    pub worker_count: i64,
    pub entity: Option<String>,
    pub note: Option<String>,
    pub size_mb: i64,
    pub log_interval_ms: i64,
    pub job_id: Option<Uuid>,
    pub not_after: Option<DateTime<Utc>>,
}

impl CreateJobParams {
    /// Whether an existing job was created from the same request parameters
    fn matches(&self, job: &Job) -> bool {
        let details = &job.details;

        job.url == self.url.as_str()
            && job.routing_key == self.routing_key
            && details.target_worker_count == Some(self.worker_count)
            && details.entity == self.entity
            && details.note == self.note
            && details.size_mb == self.size_mb
            && details.log_interval_ms == self.log_interval_ms
            && details.not_after == self.not_after
    }

    /// Checked only for a new job, so that a replay after not_after still returns the existing job
    fn check_not_after(&self, now: DateTime<Utc>) -> Result<(), ApiResponse<()>> {
        if self.not_after.is_some_and(|not_after| not_after <= now) {
            return Err(bad_request("not_after must be in the future"));
        }
        Ok(())
    }
}

impl TryFrom<CreateJobInput> for CreateJobParams {
    type Error = ApiResponse<()>;

    fn try_from(input: CreateJobInput) -> Result<Self, Self::Error> {
        let url = Url::parse(&input.url).map_err(|_| bad_request("Invalid URL provided"))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err(bad_request("URL scheme must be http or https"));
        }

        if input.routing_key.is_empty() {
            return Err(bad_request("Routing key cannot be empty"));
        }

        Ok(CreateJobParams {
            url,
            routing_key: input.routing_key,
            worker_count: input.worker_count.unwrap_or(10).clamp(1, 40),
            entity: input.entity,
            note: input.note,
            size_mb: input.size_mb.unwrap_or(100).clamp(10, 1024), // Default 100 MB, Possible size 10-1024 MB
            log_interval_ms: input.log_interval_ms.unwrap_or(1000).clamp(100, 1000), // Default 1000 ms, Possible range 100-1000 ms
            job_id: input.job_id,
            not_after: input.not_after,
        })
    }
}

/// Creates a new Job to be processed by the worker
#[utoipa::path(
    post,
    path = "/jobs",
    request_body(content = CreateJobInput),
    description = r#"
**Creates a new Job to be processed by the worker.**

The Job consists of three subjobs:
- **Scaling SubJob**: Facilitates automatic scaling of the workers.
- **Benchmark SubJob 1**: Performs the first part of the benchmark work.
- **Benchmark SubJob 2**: Performs the second part of the benchmark work.

**All subjobs are carried out sequentially.**

**Idempotency:** send a `job_id` to make retries safe.
A repeated request with the same `job_id` and parameters returns the existing job with status 200.
A request with the same `job_id` and different parameters returns 409.

**Deadline:** send `not_after` to stop the job from running after this time.
When the job's next stage is due after `not_after`, the job is marked `Failed` with the reason in `details.error`.
A stage that is already running is not interrupted.
    "#,
    responses(
        (status = 200, description = "Job Created, or the existing job for a repeated job_id", body = CreateJobResponse),
        (status = 400, description = "Bad Request", body = ErrorResponse),
        (status = 409, description = "A job with this job_id exists with different parameters", body = ErrorResponse),
        (status = 500, description = "Internal Server Error", body = ErrorResponse),
    ),
    tags = ["Jobs"],
)]
#[debug_handler]
pub async fn handle_create_job(
    State(state): State<Arc<AppState>>,
    WithRejection(Json(payload), _): WithRejection<
        Json<CreateJobInput>,
        ApiResponse<ErrorResponse>,
    >,
) -> Result<ApiResponse<CreateJobResponse>, ApiResponse<()>> {
    info!("Creating job with payload: {:?}", payload);

    // Validation
    let params: CreateJobParams = payload.try_into()?;

    // A replay must not depend on the HEAD request, which can fail or pick another range
    if let Some(job_id) = params.job_id {
        if let Some(existing) = get_existing_job(&state.repo, job_id, &params).await? {
            info!("Returning existing job for job_id: {}", job_id);
            return Ok(ok_response(existing));
        }
    }

    params.check_not_after(Utc::now())?;

    let range = get_file_range_for_file(params.url.as_ref(), &params.size_mb).await?;

    let response = create_job_with_sub_jobs(&state.repo, &params, range).await?;

    Ok(ok_response(response))
}

/// Returns the existing job with this id, or 409 when it was created with other parameters
async fn get_existing_job(
    repo: &Repositories,
    job_id: Uuid,
    params: &CreateJobParams,
) -> Result<Option<CreateJobResponse>, ApiResponse<()>> {
    let job = match repo.job.get_job_by_id_with_subjobs(&job_id).await {
        Ok(job) => CreateJobResponse::from(job),
        Err(sqlx::Error::RowNotFound) => return Ok(None),
        Err(e) => {
            error!("Failed to get job {}: {:?}", job_id, e);
            return Err(internal_server_error("Failed to get existing job"));
        }
    };

    if !params.matches(&job.job) {
        return Err(conflict(format!(
            "Job {job_id} already exists with different parameters"
        )));
    }

    Ok(Some(job))
}

/// Creates the job and its sub jobs in one transaction
async fn create_job_with_sub_jobs(
    repo: &Repositories,
    params: &CreateJobParams,
    (start_range, end_range): (i64, i64),
) -> Result<CreateJobResponse, ApiResponse<()>> {
    let job_id = params.job_id.unwrap_or_else(Uuid::new_v4);
    let target_worker_count = params.worker_count;

    let mut tx = repo
        .job
        .begin()
        .await
        .map_err(|_| internal_server_error("Failed to create job"))?;

    let job = repo
        .job
        .create_job_if_absent(
            &mut tx,
            job_id,
            params.url.to_string(),
            &params.routing_key,
            JobStatus::Pending,
            JobDetails {
                not_after: params.not_after,
                ..JobDetails::new(
                    start_range,
                    end_range,
                    target_worker_count,
                    params.entity.clone(),
                    params.note.clone(),
                    params.log_interval_ms,
                    params.size_mb,
                )
            },
        )
        .await
        .map_err(|_| internal_server_error("Failed to create job"))?;

    // A concurrent request with the same job_id committed first
    let Some(job) = job else {
        drop(tx);
        return get_existing_job(repo, job_id, params)
            .await?
            .ok_or_else(|| internal_server_error("Failed to get existing job"));
    };

    debug!("Job created successfully: {:?}", job);

    let scaling_sub_job = (
        SubJobType::Scaling,
        SubJobDetails::topic(job.routing_key.clone()),
    );
    let working_sub_jobs = working_sub_job_details(target_worker_count)
        .into_iter()
        .map(|details| (SubJobType::CombinedDHP, details));

    let mut sub_jobs = Vec::new();
    for (sub_job_type, details) in std::iter::once(scaling_sub_job).chain(working_sub_jobs) {
        let sub_job = repo
            .sub_job
            .create_sub_job(
                &mut tx,
                Uuid::new_v4(),
                job.id,
                SubJobStatus::Created,
                sub_job_type,
                details,
            )
            .await
            .map_err(|_| internal_server_error("Failed to create sub job"))?;

        debug!("Sub job created successfully: {:?}", sub_job);

        sub_jobs.push(sub_job);
    }

    tx.commit()
        .await
        .map_err(|_| internal_server_error("Failed to create job"))?;

    debug!(
        "Job with sub jobs created successfully: {}, sub_jobs: {:?}",
        job_id, sub_jobs
    );

    Ok(CreateJobResponse { job, sub_jobs })
}

/// Get a random range of 100MB from the file using HEAD request
async fn get_file_range_for_file(url: &str, size_mb: &i64) -> Result<(i64, i64), ApiResponse<()>> {
    let response = Client::new()
        .head(url)
        .send()
        .await
        .map_err(|e| bad_request(format!("Failed to execute HEAD request {e}")))?;

    debug!("Response: {:?}", response);

    // For some freak reason response.content_length() is returning 0
    let content_length = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .ok_or_else(|| bad_request("Content-Length header is missing in the response"))?
        .to_str()
        .map_err(|e| bad_request(format!("Failed to parse Content-Length header: {e}")))?
        .parse::<i64>()
        .map_err(|e| bad_request(format!("Failed to parse Content-Length header: {e}")))?;

    debug!("Content-Length: {:?}", content_length);

    let size = size_mb * 1024 * 1024;

    if content_length < size {
        return Err(bad_request(format!("File size is less than {size_mb} MB")));
    }

    let mut rng = rand::thread_rng();
    let start_range = rng.gen_range(0..content_length - size);
    let end_range = start_range + size;

    debug!("Selected range: {} - {}", start_range, end_range);

    Ok((start_range, end_range))
}

/// Working sub jobs based on the worker count
fn working_sub_job_details(worker_count: i64) -> Vec<SubJobDetails> {
    match worker_count {
        1 => vec![SubJobDetails::partial(100)],
        2 => vec![SubJobDetails::partial(50), SubJobDetails::partial(100)],
        _ => vec![
            SubJobDetails::partial(1),
            SubJobDetails::partial(80),
            SubJobDetails::partial(100),
        ],
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use sqlx::PgPool;

    use super::*;

    fn params(job_id: Option<Uuid>) -> CreateJobParams {
        CreateJobParams {
            url: Url::parse("http://localhost/file").unwrap(),
            routing_key: "all".to_string(),
            worker_count: 10,
            entity: None,
            note: None,
            size_mb: 100,
            log_interval_ms: 1000,
            job_id,
            not_after: Some(Utc::now() + Duration::hours(1)),
        }
    }

    async fn count_sub_jobs(pool: &PgPool, job_id: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM sub_jobs WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn replay_returns_same_job(pool: PgPool) {
        let repo = Repositories::new(pool.clone());
        let job_id = Uuid::new_v4();
        let params = params(Some(job_id));

        let created = create_job_with_sub_jobs(&repo, &params, (0, 10))
            .await
            .unwrap();
        assert_eq!(created.job.id, job_id);
        assert_eq!(created.job.details.not_after, params.not_after);

        let replayed = get_existing_job(&repo, job_id, &params)
            .await
            .unwrap()
            .expect("existing job");
        assert_eq!(replayed.job.id, job_id);
        assert_eq!(
            replayed.sub_jobs.iter().map(|s| s.id).collect::<Vec<_>>(),
            created.sub_jobs.iter().map(|s| s.id).collect::<Vec<_>>(),
        );

        // A replay that reached the insert, with another random range, still returns the first job
        let replayed = create_job_with_sub_jobs(&repo, &params, (5, 15))
            .await
            .unwrap();
        assert_eq!(replayed.job.details.start_range, 0);
        assert_eq!(count_sub_jobs(&pool, job_id).await, 4);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn concurrent_replay_creates_one_job(pool: PgPool) {
        let repo = Repositories::new(pool.clone());
        let job_id = Uuid::new_v4();
        let params = params(Some(job_id));

        let (a, b) = tokio::join!(
            create_job_with_sub_jobs(&repo, &params, (0, 10)),
            create_job_with_sub_jobs(&repo, &params, (5, 15)),
        );

        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.job.id, job_id);
        assert_eq!(b.job.id, job_id);
        assert_eq!(a.job.details.start_range, b.job.details.start_range);
        assert_eq!(count_sub_jobs(&pool, job_id).await, 4);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn conflicting_replay_returns_409(pool: PgPool) {
        let repo = Repositories::new(pool.clone());
        let job_id = Uuid::new_v4();

        create_job_with_sub_jobs(&repo, &params(Some(job_id)), (0, 10))
            .await
            .unwrap();

        let mut other = params(Some(job_id));
        other.url = Url::parse("http://localhost/other").unwrap();

        let precheck = get_existing_job(&repo, job_id, &other).await;
        assert!(matches!(precheck, Err(ApiResponse::Conflict(_))));

        let insert = create_job_with_sub_jobs(&repo, &other, (0, 10)).await;
        assert!(matches!(insert, Err(ApiResponse::Conflict(_))));
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn sub_jobs_keep_creation_order(pool: PgPool) {
        let repo = Repositories::new(pool.clone());

        let created = create_job_with_sub_jobs(&repo, &params(None), (0, 10))
            .await
            .unwrap();

        let first = repo.sub_job.get_first_unfinished_sub_job().await.unwrap();
        assert_eq!(first.id, created.sub_jobs[0].id);
        assert_eq!(first.r#type, SubJobType::Scaling);
    }

    #[test]
    fn rejects_not_after_in_past() {
        let params = params(None);
        let not_after = params.not_after.unwrap();

        assert!(params
            .check_not_after(not_after - Duration::seconds(1))
            .is_ok());
        assert!(matches!(
            params.check_not_after(not_after),
            Err(ApiResponse::BadRequest(_))
        ));
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn replay_after_not_after_returns_same_job(pool: PgPool) {
        let repo = Repositories::new(pool.clone());
        let job_id = Uuid::new_v4();
        let mut params = params(Some(job_id));

        create_job_with_sub_jobs(&repo, &params, (0, 10))
            .await
            .unwrap();

        // Stored as if the job was created earlier and its not_after passed since
        params.not_after = Some(Utc::now() - Duration::seconds(1));
        sqlx::query(
            r#"UPDATE
                    jobs
               SET
                    details = details || JSONB_BUILD_OBJECT('not_after', $2::text)
               WHERE
                    id = $1
            "#,
        )
        .bind(job_id)
        .bind(params.not_after.unwrap().to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();

        let replayed = get_existing_job(&repo, job_id, &params).await.unwrap();
        assert_eq!(replayed.expect("existing job").job.id, job_id);
    }
}
