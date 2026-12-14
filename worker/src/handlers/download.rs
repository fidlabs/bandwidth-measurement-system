use bytes::Bytes;
use chrono::{DateTime, Duration, Utc};
use color_eyre::{eyre::bail, Result};
use rabbitmq::{
    AccumulatingBytes, DownloadError, DownloadErrorCode, DownloadResult, IntervalBytes, JobMessage,
};
use reqwest::{
    header::{ACCEPT, RANGE, USER_AGENT},
    Client, Response, StatusCode,
};
use tokio::time::{sleep, timeout};
use tracing::{debug, error, info};
use uuid::Uuid;

// Download deadline, job will succeed but won't work/download more than this duration
const MAX_DOWNLOAD_DURATION: Duration = Duration::seconds(60);

/// Prepare the HTTP request
fn prepare_request(url: &str, range_start: i64, range_end: i64) -> reqwest::RequestBuilder {
    const USER_AGENT_STR: &str = "curl/7.68.0";
    const ACCEPT_TYPE: &str = "*/*";

    Client::new()
        .get(url)
        .header(RANGE, format!("bytes={range_start}-{range_end}"))
        .header(USER_AGENT, USER_AGENT_STR)
        .header(ACCEPT, ACCEPT_TYPE)
}

/// Calculates the next interval based on the current time and the specified interval in milliseconds.
fn calculate_next_interval(current: DateTime<Utc>, interval_milis: i64) -> DateTime<Utc> {
    let millis = current.timestamp_millis() % interval_milis;
    let remaining_millis = interval_milis - millis;

    current + Duration::milliseconds(remaining_millis)
}

/// Sleep until the start time of the job
async fn wait_for_start_time(payload: &JobMessage) -> Result<()> {
    let now = Utc::now();

    if payload.download_start_time < now {
        error!(
            "Start time is in the past, download_start_time: {}",
            payload.download_start_time
        );
        bail!(
            "Start time is in the past, now: {}, download_start_time: {}",
            now,
            payload.download_start_time
        );
    }

    let sleep_duration = payload.download_start_time - now;
    debug!("Sleeping for {:?}", sleep_duration);

    sleep(sleep_duration.to_std()?).await;

    debug!("Woke up after sleeping");

    Ok(())
}

fn download_error(error: String, code: DownloadErrorCode) -> DownloadError {
    DownloadError {
        error,
        code: Some(code),
        http_status: None,
    }
}

/// Maps an error from `request.send()`; reqwest 0.12.7 has no `is_dns()`, so DNS failures map to `Connect`
fn send_error(e: &reqwest::Error) -> DownloadError {
    let code = if e.is_timeout() {
        DownloadErrorCode::Timeout
    } else if e.is_connect() {
        DownloadErrorCode::Connect
    } else {
        DownloadErrorCode::RequestOther
    };
    download_error(format!("RequestError: {e}"), code)
}

fn status_error(status: StatusCode) -> DownloadError {
    DownloadError {
        http_status: Some(status.as_u16()),
        ..download_error(
            format!("RequestFailed: {status}"),
            DownloadErrorCode::HttpStatus,
        )
    }
}

fn chunk_error(e: &reqwest::Error) -> DownloadError {
    let code = if e.is_timeout() {
        DownloadErrorCode::Timeout
    } else {
        DownloadErrorCode::Body
    };
    download_error(format!("ChunkError: {e}"), code)
}

async fn download_chunk(response: &mut Response) -> Result<Option<Bytes>, DownloadError> {
    match timeout(MAX_DOWNLOAD_DURATION.to_std().unwrap(), response.chunk()).await {
        Ok(Ok(chunk)) => Ok(chunk),
        Ok(Err(e)) => Err(chunk_error(&e)),
        _ => Ok(None),
    }
}

/// Benchmark the download speed of the given URL
#[tracing::instrument(skip(payload))]
pub async fn process(job_id: Uuid, payload: JobMessage) -> Result<DownloadResult, DownloadError> {
    info!("Processing Download job");

    let request = prepare_request(&payload.url, payload.start_range, payload.end_range);

    let job_start_time = Utc::now();
    let mut bytes: usize = 0;
    let mut total_bytes: usize = 0;
    let mut second_by_second_logs: Vec<(DateTime<Utc>, IntervalBytes, AccumulatingBytes)> =
        Vec::new();

    // Delay the download execution to sync the time on every worker
    wait_for_start_time(&payload).await.map_err(|e| {
        download_error(format!("TimeSyncError: {e}"), DownloadErrorCode::WorkerLate)
    })?;

    // TTFB starts here, after the sync wait, so it does not include the scheduled delay
    let request_start_time = Utc::now();
    let mut response = request.send().await.map_err(|e| send_error(&e))?;
    let time_to_first_byte_ms = (Utc::now() - request_start_time).num_milliseconds() as f64;

    if !response.status().is_success() {
        return Err(status_error(response.status()));
    }

    debug!("Time to first byte: {} ms", time_to_first_byte_ms);

    // It seems that time to first byte can be quite long, so we need to adjust the start time for better download speed calculation
    let download_start_time = Utc::now();
    let mut next_log_time = calculate_next_interval(download_start_time, payload.log_interval_ms);

    debug!(
        "job_start_time: {}, download_start_time: {}, next_log_time: {}, log_interval_ms: {}",
        job_start_time, download_start_time, next_log_time, payload.log_interval_ms
    );

    while let Some(chunk) = download_chunk(&mut response).await? {
        let chunk_size = chunk.len();
        bytes += chunk_size;
        total_bytes += chunk_size;

        let current_time = Utc::now();
        let elapsed_time = current_time - download_start_time;
        if elapsed_time >= MAX_DOWNLOAD_DURATION {
            info!(
                "Reached maximum download duration of {:?}, stopping download",
                MAX_DOWNLOAD_DURATION
            );
            break;
        }
        // Save the data for each interval, close to each even second
        if current_time >= next_log_time {
            // Save the stats for the interval
            second_by_second_logs.push((
                current_time,
                IntervalBytes(bytes),
                AccumulatingBytes(total_bytes),
            ));
            debug!(
                "Time: {:?}, Bytes downloaded: {}",
                current_time, total_bytes
            );

            // Reset the interval byte counter
            bytes = 0;
            // Increment next log time to the next even second
            next_log_time = calculate_next_interval(current_time, payload.log_interval_ms);
            debug!(
                "Duration from current time {:?}",
                (next_log_time - current_time).num_milliseconds()
            );
        }
    }

    if total_bytes == 0 {
        return Err(download_error(
            "Downloaded 0 bytes".to_string(),
            DownloadErrorCode::EmptyBody,
        ));
    }

    let end_time = Utc::now();
    // Logs are written only when a chunk arrives after a tick, so the bytes since the last
    // tick need their own entry, or the logs would stop short of total_bytes
    if bytes > 0 {
        second_by_second_logs.push((
            end_time,
            IntervalBytes(bytes),
            AccumulatingBytes(total_bytes),
        ));
    }
    let elapsed_secs = (end_time - download_start_time).num_milliseconds() as f64 / 1000.0;
    // Convert to bits and then to kilo and mega bits per second
    let download_speed = (total_bytes as f64 * 8.0) / (elapsed_secs * 1024.0 * 1024.0);

    info!(
        "Downloaded {} bytes in {:.2} seconds ({:.2} Mbps, {:.2} MBps)",
        total_bytes,
        elapsed_secs,
        download_speed,
        download_speed / 8.0
    );

    Ok(DownloadResult {
        total_bytes,
        elapsed_secs,
        download_speed,
        job_start_time,
        download_start_time,
        end_time,
        time_to_first_byte_ms,
        second_by_second_logs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    const HEADERS_DELAY_MS: u64 = 300;
    const BODY_DELAY_MS: u64 = 1500;
    const SYNC_WAIT_SECS: i64 = 3;
    // Leaves room for client setup on slow CI runners, so the job does not start late
    const SHORT_SYNC_WAIT_MS: i64 = 500;

    /// Serves one request: headers after `HEADERS_DELAY_MS`, body `BODY_DELAY_MS` later
    async fn spawn_delayed_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            sleep(std::time::Duration::from_millis(HEADERS_DELAY_MS)).await;
            socket
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            socket.flush().await.unwrap();
            sleep(std::time::Duration::from_millis(BODY_DELAY_MS)).await;
            socket.write_all(b"data").await.unwrap();
        });

        format!("http://{addr}/file")
    }

    /// Serves one request with a fixed raw response, then keeps the socket open for `hold`
    async fn spawn_raw_server(response: &'static [u8], hold: std::time::Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            socket.write_all(response).await.unwrap();
            socket.flush().await.unwrap();
            sleep(hold).await;
        });

        format!("http://{addr}/file")
    }

    fn job(url: String, download_start_time: DateTime<Utc>) -> JobMessage {
        JobMessage {
            job_id: Uuid::new_v4(),
            sub_job_id: Uuid::new_v4(),
            url,
            start_time: Utc::now(),
            download_start_time,
            start_range: 0,
            end_range: 3,
            excluded_workers: vec![],
            log_interval_ms: 100,
            not_after: None,
        }
    }

    async fn process_err(url: String) -> DownloadError {
        let payload = job(url, Utc::now() + Duration::milliseconds(SHORT_SYNC_WAIT_MS));
        process(payload.job_id, payload).await.unwrap_err()
    }

    #[tokio::test]
    async fn http_404_maps_to_http_status() {
        let url = spawn_raw_server(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            std::time::Duration::ZERO,
        )
        .await;

        let error = process_err(url).await;

        assert_eq!(error.error, "RequestFailed: 404 Not Found");
        assert_eq!(error.code, Some(DownloadErrorCode::HttpStatus));
        assert_eq!(error.http_status, Some(404));
    }

    #[tokio::test]
    async fn empty_body_maps_to_empty_body() {
        let url = spawn_raw_server(
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            std::time::Duration::ZERO,
        )
        .await;

        let error = process_err(url).await;

        assert_eq!(error.error, "Downloaded 0 bytes");
        assert_eq!(error.code, Some(DownloadErrorCode::EmptyBody));
        assert_eq!(error.http_status, None);
    }

    #[tokio::test]
    async fn logs_end_with_the_total_bytes() {
        let url = spawn_raw_server(
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata",
            std::time::Duration::ZERO,
        )
        .await;
        let payload = job(url, Utc::now() + Duration::milliseconds(SHORT_SYNC_WAIT_MS));

        let result = process(payload.job_id, payload).await.unwrap();

        let (_, _, AccumulatingBytes(last_total)) = result.second_by_second_logs.last().unwrap();
        let interval_sum: usize = result
            .second_by_second_logs
            .iter()
            .map(|(_, IntervalBytes(bytes), _)| bytes)
            .sum();
        assert_eq!(result.total_bytes, 4);
        assert_eq!(*last_total, 4);
        assert_eq!(interval_sum, 4);
    }

    #[tokio::test]
    async fn late_start_maps_to_worker_late() {
        let payload = job(
            "http://127.0.0.1:1/file".to_string(),
            Utc::now() - Duration::seconds(1),
        );

        let error = process(payload.job_id, payload).await.unwrap_err();

        assert!(
            error
                .error
                .starts_with("TimeSyncError: Start time is in the past"),
            "{}",
            error.error
        );
        assert_eq!(error.code, Some(DownloadErrorCode::WorkerLate));
    }

    #[tokio::test]
    async fn refused_connection_maps_to_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let error = process_err(format!("http://{addr}/file")).await;

        assert!(error.error.starts_with("RequestError: "), "{}", error.error);
        assert_eq!(error.code, Some(DownloadErrorCode::Connect));
    }

    #[tokio::test]
    async fn connection_closed_before_response_maps_to_request_other() {
        let url = spawn_raw_server(b"", std::time::Duration::ZERO).await;

        let error = process_err(url).await;

        assert!(error.error.starts_with("RequestError: "), "{}", error.error);
        assert_eq!(error.code, Some(DownloadErrorCode::RequestOther));
    }

    #[tokio::test]
    async fn truncated_body_maps_to_body() {
        let url = spawn_raw_server(
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 10\r\nConnection: close\r\n\r\ndata",
            std::time::Duration::ZERO,
        )
        .await;

        let error = process_err(url).await;

        assert!(error.error.starts_with("ChunkError: "), "{}", error.error);
        assert_eq!(error.code, Some(DownloadErrorCode::Body));
    }

    // process() uses a client without a timeout, so these build one to get real reqwest timeouts
    fn client_with_timeout() -> Client {
        Client::builder()
            .timeout(std::time::Duration::from_millis(200))
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn send_timeout_maps_to_timeout() {
        let url = spawn_raw_server(b"", std::time::Duration::from_secs(5)).await;

        let e = client_with_timeout().get(url).send().await.unwrap_err();
        let error = send_error(&e);

        assert!(error.error.starts_with("RequestError: "), "{}", error.error);
        assert_eq!(error.code, Some(DownloadErrorCode::Timeout));
    }

    #[tokio::test]
    async fn body_timeout_maps_to_timeout() {
        let url = spawn_raw_server(
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 10\r\n\r\n",
            std::time::Duration::from_secs(5),
        )
        .await;

        let mut response = client_with_timeout().get(url).send().await.unwrap();
        let e = response.chunk().await.unwrap_err();
        let error = chunk_error(&e);

        assert!(error.error.starts_with("ChunkError: "), "{}", error.error);
        assert_eq!(error.code, Some(DownloadErrorCode::Timeout));
    }

    #[tokio::test]
    async fn ttfb_excludes_sync_wait_and_reflects_server_delay() {
        let url = spawn_delayed_server().await;
        let now = Utc::now();
        let payload = JobMessage {
            job_id: Uuid::new_v4(),
            sub_job_id: Uuid::new_v4(),
            url,
            start_time: now,
            download_start_time: now + Duration::seconds(SYNC_WAIT_SECS),
            start_range: 0,
            end_range: 3,
            excluded_workers: vec![],
            log_interval_ms: 100,
            not_after: None,
        };

        let result = process(payload.job_id, payload).await.unwrap();

        assert!(
            result.time_to_first_byte_ms >= HEADERS_DELAY_MS as f64,
            "ttfb {} ms is below the headers delay",
            result.time_to_first_byte_ms
        );
        assert!(
            result.time_to_first_byte_ms < 1000.0,
            "ttfb {} ms includes the sync wait or the body delay",
            result.time_to_first_byte_ms
        );
        // job_start_time still marks the job start, before the sync wait
        assert!(
            (result.download_start_time - result.job_start_time).num_milliseconds()
                >= SYNC_WAIT_SECS * 1000 - 100
        );
    }
}
