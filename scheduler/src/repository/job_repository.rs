use chrono::{DateTime, Utc};
use color_eyre::Result;
use serde::{Deserialize, Serialize};
use sqlx::{
    prelude::{FromRow, Type},
    types::Json,
    PgConnection, PgPool, Postgres, Transaction,
};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::sub_job_repository::{SubJob, SubJobStatus, SubJobType};

#[derive(Debug, Type, Serialize, Deserialize, ToSchema)]
#[sqlx(type_name = "job_status")]
pub enum JobStatus {
    Created,
    Pending,
    Processing,
    Completed,
    Failed,
    Canceled,
}

impl JobStatus {
    pub fn is_finished(&self) -> bool {
        matches!(
            self,
            JobStatus::Completed | JobStatus::Failed | JobStatus::Canceled
        )
    }
}

#[derive(Clone)]
pub struct JobRepository {
    pool: PgPool,
}

#[derive(Serialize, Debug, FromRow, Type)]
#[allow(dead_code)]
pub struct JobWithData {
    pub id: Uuid,
    pub url: Option<String>,
    pub routing_key: Option<String>,
    pub details: Option<serde_json::Value>,
    pub data: Vec<Json<WorkerData>>,
}

#[derive(Serialize, Deserialize, Debug, FromRow, ToSchema)]
pub struct JobWithSubJobsWithData {
    pub id: Uuid,
    pub url: String,
    pub routing_key: String,
    pub status: JobStatus,
    pub details: JobDetails,
    #[schema(value_type = Vec<SubJobWithData>)]
    pub sub_jobs: Json<Vec<SubJobWithData>>,
}

#[derive(Serialize, Deserialize, FromRow, Debug, Type, ToSchema, Clone)]
pub struct SubJobWithData {
    pub id: Uuid,
    pub job_id: Uuid,
    pub status: SubJobStatus,
    pub r#type: SubJobType,
    pub details: serde_json::Value,
    pub deadline_at: Option<DateTime<Utc>>,
    pub worker_data: Vec<WorkerData>,
}

#[allow(dead_code)]
#[derive(Serialize, Deserialize, FromRow, Debug, Type, ToSchema, Clone)]
pub struct WorkerData {
    pub id: Uuid,
    pub worker_name: String,
    pub is_success: Option<bool>,
    pub download: serde_json::Value,
    pub ping: serde_json::Value,
    pub head: serde_json::Value,
}

#[allow(dead_code)]
#[derive(Serialize, Deserialize, FromRow, Debug, Type)]
pub struct WorkerDataDownload {
    end_time: DateTime<Utc>,
    total_bytes: i64,
    elapsed_secs: f64,
    download_speed: f64,
    job_start_time: DateTime<Utc>,
    download_start_time: DateTime<Utc>,
    time_to_first_byte_ms: f64,
    second_by_second_logs: Option<serde_json::Value>,
}

#[allow(dead_code)]
#[derive(Serialize, Deserialize, FromRow, Debug, Type)]
pub struct WorkerDataError {
    error: String,
}

#[derive(Serialize, Deserialize, FromRow, Type, Debug, ToSchema)]
pub struct JobDetails {
    pub start_range: i64,
    pub end_range: i64,
    pub target_worker_count: Option<i64>,
    pub workers_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub log_interval_ms: i64,
    pub size_mb: i64,
    /// The job is failed instead of started when it is still queued after this time
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_after: Option<DateTime<Utc>>,
    /// Reason why the scheduler failed the job
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
impl JobDetails {
    pub fn new(
        start_range: i64,
        end_range: i64,
        target_worker_count: i64,
        entity: Option<String>,
        note: Option<String>,
        log_interval_ms: i64,
        size_mb: i64,
    ) -> Self {
        JobDetails {
            start_range,
            end_range,
            target_worker_count: Some(target_worker_count),
            workers_count: None,
            entity,
            note,
            log_interval_ms,
            size_mb,
            not_after: None,
            error: None,
        }
    }
}
impl JobDetails {
    fn hide_target(&mut self) {
        self.entity = None;
        self.note = None;
    }
}
impl From<serde_json::Value> for JobDetails {
    fn from(value: serde_json::Value) -> Self {
        serde_json::from_value(value).expect("Failed to convert serde_json::Value to JobDetails")
    }
}

#[derive(Debug, FromRow, Serialize, Deserialize, ToSchema)]
#[allow(dead_code)]
pub struct Job {
    pub id: Uuid,
    pub url: String,
    pub routing_key: String,
    pub status: JobStatus,
    pub details: JobDetails,
}

#[derive(Serialize, Deserialize, Debug, FromRow, ToSchema)]
pub struct JobWithSubJobs {
    pub id: Uuid,
    pub url: String,
    pub routing_key: String,
    pub status: JobStatus,
    pub details: JobDetails,
    #[schema(value_type = Vec<SubJob>)]
    pub sub_jobs: Json<Vec<SubJob>>,
}

// Without auth, a job that has not finished must not reveal what it will test:
// a provider could otherwise see its own test queued and prepare for it.
impl JobWithSubJobs {
    pub fn hide_target_if_unfinished(&mut self) {
        if !self.status.is_finished() {
            self.url = String::new();
            self.details.hide_target();
        }
    }
}

impl JobWithSubJobsWithData {
    pub fn hide_target_if_unfinished(&mut self) {
        if !self.status.is_finished() {
            self.url = String::new();
            self.details.hide_target();
            // Worker results of earlier stages carry the target IP and request errors with the URL.
            for sub_job in self.sub_jobs.iter_mut() {
                sub_job.worker_data.clear();
            }
        }
    }
}

impl JobRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn begin(&self) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
        self.pool.begin().await
    }

    /// Inserts the job, or returns `None` when a job with this id already exists.
    /// A concurrent insert of the same id waits for the other transaction to finish.
    pub async fn create_job_if_absent(
        &self,
        conn: &mut PgConnection,
        job_id: Uuid,
        url: String,
        routing_key: &String,
        status: JobStatus,
        details: JobDetails,
    ) -> Result<Option<Job>, sqlx::Error> {
        let job = sqlx::query_as!(
            Job,
            r#"INSERT INTO
                    jobs (id, url, routing_key, status, details)
               VALUES
                    ($1, $2, $3, $4, $5)
               ON CONFLICT (id) DO NOTHING
               RETURNING
                    id,
                    url,
                    routing_key,
                    status AS "status!: JobStatus",
                    details AS "details!: serde_json::Value"
            "#,
            job_id,
            url,
            routing_key,
            status as JobStatus,
            serde_json::to_value(details).unwrap(),
        )
        .fetch_optional(conn)
        .await?;

        Ok(job)
    }

    /// Leaves a finished or canceled job unchanged and returns false for it
    pub async fn fail_job_with_error(
        &self,
        conn: &mut PgConnection,
        job_id: &Uuid,
        error_message: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE
                    jobs
               SET
                    status = $1,
                    details = details || JSONB_BUILD_OBJECT('error', $3::text)
               WHERE
                    id = $2
                    AND status IN ('Created', 'Pending', 'Processing')
            "#,
            JobStatus::Failed as JobStatus,
            job_id,
            error_message,
        )
        .execute(conn)
        .await?;

        Ok(result.rows_affected() > 0)
    }

    #[allow(dead_code)]
    pub async fn get_job_by_id(&self, job_id: &Uuid) -> Result<Job, sqlx::Error> {
        let job = sqlx::query_as!(
            Job,
            r#"
            SELECT id, url, routing_key, status as "status!: JobStatus", details as "details!: serde_json::Value"
            FROM jobs
            WHERE id = $1
            "#,
            job_id
        )
        .fetch_one(&self.pool)
        .await?;

        Ok(job)
    }

    pub async fn update_job_status(
        &self,
        job_id: &Uuid,
        status: JobStatus,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"
            UPDATE jobs
            SET status = $1
            WHERE id = $2
            "#,
            status as JobStatus,
            job_id,
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update_job_workers_count(
        &self,
        job_id: &Uuid,
        expected_workers: usize,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"
            UPDATE jobs
            SET details = details || jsonb_build_object('workers_count', $2::bigint)
            WHERE id = $1
            "#,
            job_id,
            expected_workers as i64,
        )
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn get_job_by_id_with_subjobs_and_data(
        &self,
        job_id: Uuid,
        extended_logs: bool,
    ) -> Result<JobWithSubJobsWithData, sqlx::Error> {
        let job = sqlx::query_as!(
            JobWithSubJobsWithData,
            r#"
            SELECT
                j.id,
                j.url,
                j.routing_key,
                j.status AS "status!: JobStatus",
                j.details AS "details!: serde_json::Value",
                COALESCE(sub_jobs_agg.sub_jobs, '[]'::json) AS "sub_jobs!: Json<Vec<SubJobWithData>>"
            FROM jobs j
            LEFT JOIN LATERAL (
                SELECT JSON_AGG(
                    JSON_BUILD_OBJECT(
                        'id', sj.id,
                        'job_id', sj.job_id,
                        'status', sj.status,
                        'type', sj.type,
                        'details', sj.details,
                        'deadline_at', sj.deadline_at,
                        'worker_data', COALESCE(worker_data_agg.worker_data, '[]'::json)
                    )
                    ORDER BY sj.created_at ASC
                ) AS "sub_jobs"
                FROM sub_jobs sj
                LEFT JOIN LATERAL (
                    SELECT JSON_AGG(
                        JSON_BUILD_OBJECT(
                            'id', d.id,
                            'worker_name', d.worker_name,
                            'is_success', COALESCE(d.is_success, false),
                            'download', CASE WHEN $2 THEN d.download ELSE d.download - 'second_by_second_logs' END,
                            'ping', d.ping,
                            'head', d.head
                        )
                        ORDER BY d.created_at ASC
                    ) AS "worker_data"
                    FROM worker_data d
                    WHERE d.sub_job_id = sj.id
                ) worker_data_agg ON TRUE
                WHERE sj.job_id = j.id
            ) sub_jobs_agg ON TRUE
            WHERE j.id = $1
            "#,
            job_id,
            extended_logs
        )
        .fetch_one(&self.pool)
        .await?;

        Ok(job)
    }

    pub async fn get_jobs_with_subjobs(
        &self,
        page: i64,
        limit: i64,
    ) -> Result<Vec<JobWithSubJobs>, sqlx::Error> {
        let jobs = sqlx::query_as!(
            JobWithSubJobs,
            r#"
            SELECT
                j.id,
                j.url,
                j.routing_key,
                j.status AS "status!: JobStatus",
                j.details AS "details!: serde_json::Value",
                COALESCE(sub_jobs_agg.sub_jobs, '[]'::json) AS "sub_jobs!: Json<Vec<SubJob>>"
            FROM jobs j
            LEFT JOIN LATERAL (
                SELECT JSON_AGG(
                    JSON_BUILD_OBJECT(
                        'id', sj.id,
                        'job_id', sj.job_id,
                        'status', sj.status,
                        'type', sj.type,
                        'details', sj.details,
                        'deadline_at', sj.deadline_at
                    )
                    ORDER BY sj.created_at ASC
                ) AS "sub_jobs"
                FROM sub_jobs sj
                WHERE sj.job_id = j.id
            ) sub_jobs_agg ON TRUE
            ORDER BY created_at DESC
            LIMIT $1 OFFSET $2
            "#,
            limit,
            page * limit
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(jobs)
    }

    pub async fn get_job_by_id_with_subjobs(
        &self,
        job_id: &Uuid,
    ) -> Result<JobWithSubJobs, sqlx::Error> {
        let jobs = sqlx::query_as!(
            JobWithSubJobs,
            r#"
            SELECT
                j.id,
                j.url,
                j.routing_key,
                j.status AS "status!: JobStatus",
                j.details AS "details!: serde_json::Value",
                COALESCE(sub_jobs_agg.sub_jobs, '[]'::json) AS "sub_jobs!: Json<Vec<SubJob>>"
            FROM jobs j
            LEFT JOIN LATERAL (
                SELECT JSON_AGG(
                    JSON_BUILD_OBJECT(
                        'id', sj.id,
                        'job_id', sj.job_id,
                        'status', sj.status,
                        'type', sj.type,
                        'details', sj.details,
                        'deadline_at', sj.deadline_at
                    )
                    ORDER BY sj.created_at ASC
                ) AS "sub_jobs"
                FROM sub_jobs sj
                WHERE sj.job_id = j.id
            ) sub_jobs_agg ON TRUE
            WHERE j.id = $1
            "#,
            job_id
        )
        .fetch_one(&self.pool)
        .await?;

        Ok(jobs)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const URL: &str = "http://sp.example/piece/baga";

    fn details() -> JobDetails {
        JobDetails::new(
            0,
            100,
            10,
            Some("porep-deal:1:run:2:piece:baga".into()),
            Some("note".into()),
            1000,
            100,
        )
    }

    fn job_with_data(status: JobStatus) -> JobWithSubJobsWithData {
        JobWithSubJobsWithData {
            id: Uuid::new_v4(),
            url: URL.into(),
            routing_key: "us_east".into(),
            status,
            details: details(),
            sub_jobs: Json(vec![SubJobWithData {
                id: Uuid::new_v4(),
                job_id: Uuid::new_v4(),
                status: SubJobStatus::Completed,
                r#type: SubJobType::CombinedDHP,
                details: json!({}),
                deadline_at: None,
                worker_data: vec![WorkerData {
                    id: Uuid::new_v4(),
                    worker_name: "worker".into(),
                    is_success: Some(false),
                    download: json!({ "error": format!("RequestError: {URL}") }),
                    ping: json!({ "ip": "1.2.3.4" }),
                    head: json!({}),
                }],
            }]),
        }
    }

    fn job(status: JobStatus) -> JobWithSubJobs {
        JobWithSubJobs {
            id: Uuid::new_v4(),
            url: URL.into(),
            routing_key: "us_east".into(),
            status,
            details: details(),
            sub_jobs: Json(vec![]),
        }
    }

    #[test]
    fn unfinished_job_hides_target() {
        for status in [
            JobStatus::Created,
            JobStatus::Pending,
            JobStatus::Processing,
        ] {
            let mut job = job(status);
            job.hide_target_if_unfinished();
            let body = serde_json::to_value(&job).unwrap();

            assert_eq!(body["url"], "");
            assert!(body["details"].get("entity").is_none());
            assert!(body["details"].get("note").is_none());
            assert_eq!(body["routing_key"], "us_east");
        }
    }

    #[test]
    fn unfinished_job_with_data_hides_target_and_worker_data() {
        let mut job = job_with_data(JobStatus::Processing);
        job.hide_target_if_unfinished();
        let body = serde_json::to_string(&job).unwrap();

        assert!(!body.contains("sp.example"));
        assert!(!body.contains("porep-deal"));
        assert!(!body.contains("1.2.3.4"));
        assert!(job.sub_jobs[0].worker_data.is_empty());
    }

    #[test]
    fn finished_job_keeps_target() {
        for status in [JobStatus::Completed, JobStatus::Failed, JobStatus::Canceled] {
            let mut job = job_with_data(status);
            job.hide_target_if_unfinished();

            assert_eq!(job.url, URL);
            assert!(job.details.entity.is_some());
            assert!(job.details.note.is_some());
            assert_eq!(job.sub_jobs[0].worker_data.len(), 1);
        }
    }
}
