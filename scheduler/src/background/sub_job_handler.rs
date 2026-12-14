use std::sync::Arc;

use chrono::{DateTime, Utc};
use rabbitmq::Publisher;
use tokio::time::{sleep, Duration};
use tracing::{debug, error, info, warn};

use crate::{
    background::{
        sub_job_combineddhp::process_combined_dhp_type, sub_job_scaling::process_scaling,
    },
    service_scaler::ServiceScalerRegistry,
    sub_job_repository::{SubJobStatus, SubJobType, SubJobWithJob},
    Repositories,
};

const LOOP_DELAY: Duration = Duration::from_secs(5);

pub(super) enum SubJobHandlerError {
    Skip(String),
    FailedJob(String),
}

pub async fn sub_job_handler(
    repo: Arc<Repositories>,
    job_queue: Arc<Publisher>,
    service_scaler_registry: Arc<ServiceScalerRegistry>,
) {
    info!("Starting sub job handler");

    loop {
        sleep(LOOP_DELAY).await;

        debug!("Checking for new sub jobs");

        // TODO: Job picking is blocking, will not go with NON-overlaping jobs
        // TODO: Consider getting sub job with job join and simplify configuration like MAX_WORKERS
        let sub_job = match repo.sub_job.get_first_unfinished_sub_job().await {
            Ok(sub_job) => sub_job,
            Err(sqlx::Error::RowNotFound) => {
                debug!("No unfinished sub jobs found");
                continue;
            }
            Err(e) => {
                error!("get_first_unfinished_sub_job error: {}", e);
                continue;
            }
        };

        debug!("Found sub job: {:?}", sub_job);

        match fail_job_past_not_after(&repo, &sub_job, Utc::now()).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => {
                error!("Failed to fail job past not_after: {}", e);
                continue;
            }
        }

        let _ = match sub_job.r#type {
            SubJobType::CombinedDHP => {
                process_combined_dhp_type(repo.clone(), job_queue.clone(), sub_job).await
            }
            SubJobType::Scaling => {
                process_scaling(repo.clone(), service_scaler_registry.clone(), sub_job).await
            }
        };
    }
}

/// Fails a job whose next stage is due after its `not_after` time, together with its unfinished sub jobs.
/// A running sub job is left alone until its own deadline passes, so a worker that skipped
/// a late message does not leave the job unfinished.
/// Returns true when the job was failed.
async fn fail_job_past_not_after(
    repo: &Repositories,
    sub_job: &SubJobWithJob,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let Some(not_after) = sub_job.job.details.not_after else {
        return Ok(false);
    };

    let is_due = matches!(sub_job.status, SubJobStatus::Created)
        || sub_job.deadline_at.is_some_and(|deadline| now > deadline);

    if !is_due || now <= not_after {
        return Ok(false);
    }

    let reason = format!(
        "not_after {} passed before the job finished",
        not_after.to_rfc3339()
    );
    warn!("Failing job {}: {}", sub_job.job_id, reason);

    let mut tx = repo.job.begin().await?;
    if !repo
        .job
        .fail_job_with_error(&mut tx, &sub_job.job_id, &reason)
        .await?
    {
        return Ok(false);
    }
    repo.sub_job
        .fail_unfinished_sub_jobs_by_job_id(&mut tx, &sub_job.job_id, &reason)
        .await?;
    tx.commit().await?;

    Ok(true)
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::*;
    use crate::{
        job_repository::{JobDetails, JobStatus},
        sub_job_repository::SubJobDetails,
    };

    async fn create_job(pool: &PgPool, not_after: Option<DateTime<Utc>>) -> Uuid {
        let repo = Repositories::new(pool.clone());
        let mut tx = repo.job.begin().await.unwrap();
        let job_id = Uuid::new_v4();

        repo.job
            .create_job_if_absent(
                &mut tx,
                job_id,
                "http://localhost/file".to_string(),
                &"all".to_string(),
                JobStatus::Pending,
                JobDetails {
                    not_after,
                    ..JobDetails::new(0, 10, 10, None, None, 1000, 100)
                },
            )
            .await
            .unwrap();

        let sub_jobs = [
            (SubJobType::Scaling, SubJobDetails::topic("all".to_string())),
            (SubJobType::CombinedDHP, SubJobDetails::partial(1)),
        ];
        for (sub_job_type, details) in sub_jobs {
            repo.sub_job
                .create_sub_job(
                    &mut tx,
                    Uuid::new_v4(),
                    job_id,
                    SubJobStatus::Created,
                    sub_job_type,
                    details,
                )
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();

        job_id
    }

    async fn statuses(pool: &PgPool, job_id: Uuid) -> (String, Vec<String>) {
        let job_status: String = sqlx::query_scalar("SELECT status::text FROM jobs WHERE id = $1")
            .bind(job_id)
            .fetch_one(pool)
            .await
            .unwrap();
        let sub_job_statuses: Vec<String> = sqlx::query_scalar(
            "SELECT status::text FROM sub_jobs WHERE job_id = $1 ORDER BY created_at",
        )
        .bind(job_id)
        .fetch_all(pool)
        .await
        .unwrap();

        (job_status, sub_job_statuses)
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn fails_queued_job_past_not_after(pool: PgPool) {
        let repo = Repositories::new(pool.clone());
        let not_after = Utc::now() + Duration::minutes(10);
        let job_id = create_job(&pool, Some(not_after)).await;
        let scaling = repo.sub_job.get_first_unfinished_sub_job().await.unwrap();
        repo.sub_job
            .update_sub_job_status(&scaling.id, SubJobStatus::Completed)
            .await
            .unwrap();
        let sub_job = repo.sub_job.get_first_unfinished_sub_job().await.unwrap();

        let failed = fail_job_past_not_after(&repo, &sub_job, not_after + Duration::seconds(1))
            .await
            .unwrap();

        assert!(failed);
        let (job_status, sub_job_statuses) = statuses(&pool, job_id).await;
        assert_eq!(job_status, "Failed");
        assert_eq!(sub_job_statuses, vec!["Completed", "Failed"]);

        let job = repo.job.get_job_by_id(&job_id).await.unwrap();
        assert!(job.details.error.unwrap().contains("not_after"));
        assert!(repo.sub_job.get_first_unfinished_sub_job().await.is_err());
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn keeps_job_before_not_after_or_without_it(pool: PgPool) {
        let repo = Repositories::new(pool.clone());
        let not_after = Utc::now() + Duration::minutes(10);
        let job_id = create_job(&pool, Some(not_after)).await;
        create_job(&pool, None).await;

        let sub_job = repo.sub_job.get_first_unfinished_sub_job().await.unwrap();
        let failed = fail_job_past_not_after(&repo, &sub_job, not_after)
            .await
            .unwrap();
        assert!(!failed);
        assert_eq!(statuses(&pool, job_id).await.0, "Pending");

        repo.job
            .update_job_status(&job_id, JobStatus::Canceled)
            .await
            .unwrap();
        repo.sub_job
            .update_sub_jobs_status_by_job_id(&job_id, SubJobStatus::Canceled)
            .await
            .unwrap();
        let sub_job = repo.sub_job.get_first_unfinished_sub_job().await.unwrap();
        let failed = fail_job_past_not_after(&repo, &sub_job, Utc::now() + Duration::days(365))
            .await
            .unwrap();
        assert!(!failed);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn keeps_started_sub_job_past_not_after(pool: PgPool) {
        let repo = Repositories::new(pool.clone());
        let not_after = Utc::now() + Duration::minutes(10);
        let job_id = create_job(&pool, Some(not_after)).await;
        let sub_job = repo.sub_job.get_first_unfinished_sub_job().await.unwrap();
        repo.sub_job
            .update_sub_job_status_and_deadline(
                &sub_job.id,
                SubJobStatus::Processing,
                not_after + Duration::minutes(1),
            )
            .await
            .unwrap();
        let sub_job = repo.sub_job.get_first_unfinished_sub_job().await.unwrap();

        let failed = fail_job_past_not_after(&repo, &sub_job, not_after + Duration::seconds(1))
            .await
            .unwrap();

        assert!(!failed);
        assert_eq!(statuses(&pool, job_id).await.0, "Pending");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn fails_job_when_sub_job_deadline_passed_after_not_after(pool: PgPool) {
        let repo = Repositories::new(pool.clone());
        let not_after = Utc::now() + Duration::minutes(10);
        let job_id = create_job(&pool, Some(not_after)).await;
        let sub_job = repo.sub_job.get_first_unfinished_sub_job().await.unwrap();
        // A worker skipped the message, so the sub job stays Pending until its deadline
        repo.sub_job
            .update_sub_job_status_and_deadline(&sub_job.id, SubJobStatus::Pending, not_after)
            .await
            .unwrap();
        let sub_job = repo.sub_job.get_first_unfinished_sub_job().await.unwrap();

        let failed = fail_job_past_not_after(&repo, &sub_job, not_after + Duration::seconds(1))
            .await
            .unwrap();

        assert!(failed);
        let (job_status, sub_job_statuses) = statuses(&pool, job_id).await;
        assert_eq!(job_status, "Failed");
        assert_eq!(sub_job_statuses, vec!["Failed", "Failed"]);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn keeps_canceled_job_canceled(pool: PgPool) {
        let repo = Repositories::new(pool.clone());
        let not_after = Utc::now() + Duration::minutes(10);
        let job_id = create_job(&pool, Some(not_after)).await;
        // The handler read the sub job just before the job was canceled
        let sub_job = repo.sub_job.get_first_unfinished_sub_job().await.unwrap();
        repo.job
            .update_job_status(&job_id, JobStatus::Canceled)
            .await
            .unwrap();

        let failed = fail_job_past_not_after(&repo, &sub_job, not_after + Duration::seconds(1))
            .await
            .unwrap();

        assert!(!failed);
        let (job_status, sub_job_statuses) = statuses(&pool, job_id).await;
        assert_eq!(job_status, "Canceled");
        assert_eq!(sub_job_statuses, vec!["Created", "Created"]);
    }
}
