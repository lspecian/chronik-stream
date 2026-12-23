//! Threads of their own for queries (#248).
//!
//! DataFusion runs a query as tasks of the tokio runtime it is polled on, and
//! a task computes until its next batch. On the broker's runtime a query over
//! columns parsed out of every message held all of its threads: no produce
//! request was answered for 15 s, and the connection of a client that had
//! given up was not even seen to close. Query requests run here instead, at
//! background priority, and end with the request.

use std::sync::OnceLock;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tracing::{error, info, warn};

/// Threads for queries: `CHRONIK_QUERY_THREADS`, else three quarters of the
/// cores this process may use, at least one. Not all of them: priority decides
/// between threads that want a core, but a container's CPU limit stops every
/// thread once it is used up.
fn thread_count(env: Option<&str>, cores: usize) -> usize {
    env.and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n > 0).unwrap_or((cores * 3 / 4).max(1))
}

/// The queries' runtime, or `None` when it could not be made (queries then
/// run on the caller's, as they used to).
fn runtime() -> Option<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<Option<tokio::runtime::Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
            let threads = thread_count(std::env::var("CHRONIK_QUERY_THREADS").ok().as_deref(), cores);
            let built = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(threads)
                .thread_name("query")
                // Its blocking threads too (Parquet reads, decoding).
                .on_thread_start(chronik_storage::background::lower_current_thread_priority)
                .enable_all()
                .build();
            match built {
                Ok(runtime) => {
                    info!(threads, cores, "Queries run on their own threads (CHRONIK_QUERY_THREADS)");
                    Some(runtime)
                }
                Err(e) => {
                    warn!("No runtime for queries, they share the broker's: {}", e);
                    None
                }
            }
        })
        .as_ref()
}

/// Ends the query's task when the request is dropped before its answer: its
/// client went away. The task's own tasks end with it.
struct EndWithRequest(tokio::task::AbortHandle);

impl Drop for EndWithRequest {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Run `work` on the queries' threads, for as long as this future is held.
/// `None` when it panicked.
async fn run<T: Send + 'static>(work: impl std::future::Future<Output = T> + Send + 'static) -> Option<T> {
    let Some(runtime) = runtime() else { return Some(work.await) };
    let task = runtime.spawn(work);
    let _end = EndWithRequest(task.abort_handle());
    match task.await {
        Ok(output) => Some(output),
        Err(e) => {
            error!("A query's task failed: {}", e);
            None
        }
    }
}

/// Middleware: the request's handler runs on the queries' threads.
pub async fn on_query_threads(request: Request, next: Next) -> Response {
    run(next.run(request)).await.unwrap_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn threads_leave_the_broker_a_quarter_of_the_cores() {
        assert_eq!(thread_count(None, 16), 12);
        assert_eq!(thread_count(None, 1), 1);
        assert_eq!(thread_count(Some("3"), 16), 3);
        assert_eq!(thread_count(Some("0"), 16), 12);
        assert_eq!(thread_count(Some("many"), 4), 3);
    }

    /// A query that computes without pause holds none of the caller's
    /// threads (one here), and a panic in it is contained.
    #[tokio::test(flavor = "current_thread")]
    async fn a_busy_query_does_not_hold_the_callers_runtime() {
        let busy = tokio::spawn(run(async {
            let name = std::thread::current().name().map(str::to_string);
            std::thread::sleep(Duration::from_millis(600));
            name
        }));
        let started = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(started.elapsed() < Duration::from_millis(300), "held for {:?}", started.elapsed());
        assert_eq!(busy.await.unwrap().flatten().as_deref(), Some("query"));
        let failed: Option<()> = run(async { panic!("in a query") }).await;
        assert!(failed.is_none());
    }

    #[tokio::test]
    async fn a_query_ends_when_its_request_is_dropped() {
        struct Ended(Arc<AtomicBool>);
        impl Drop for Ended {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let ended = Arc::new(AtomicBool::new(false));
        let guard = Ended(ended.clone());
        let query = run(async move {
            let _guard = guard;
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        assert!(tokio::time::timeout(Duration::from_millis(50), query).await.is_err());
        for _ in 0..100 {
            if ended.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("still running a second after its request was dropped");
    }
}
