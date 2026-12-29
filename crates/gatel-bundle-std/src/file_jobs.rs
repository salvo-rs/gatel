//! Use the host's blocking budget across all sites and generations.
use std::io;
use std::time::Duration;

use gatel_plugin_runtime::blocking::{Error, Executor};

#[cfg(test)]
tokio::task_local! {
    static RUN_COUNT: std::sync::Arc<std::sync::atomic::AtomicUsize>;
}

#[cfg(test)]
pub(crate) async fn counted<F: std::future::Future>(future: F) -> (F::Output, usize) {
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tracked = counter.clone();
    let output = RUN_COUNT.scope(tracked, future).await;
    (output, counter.load(std::sync::atomic::Ordering::Relaxed))
}

pub(crate) async fn run<T: Send + 'static>(
    executor: &Executor,
    job: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    #[cfg(test)]
    let _ = RUN_COUNT.try_with(|count| {
        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
    executor
        .run_file(Duration::from_millis(100), job)
        .await
        .map_err(|error| match error {
            Error::Saturated => io::Error::new(io::ErrorKind::WouldBlock, error),
            _ => io::Error::other(error),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn aborted_caller_cannot_reuse_a_running_workers_slot() {
        use gatel_plugin_runtime::blocking::{Budget, Limits};
        let owner = Budget::with_file_jobs(
            Limits {
                jobs: 1,
                ..Limits::default()
            },
            1,
        )
        .unwrap();
        let one = owner.executor();
        let worker = one.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            run(&worker, move || {
                started.send(()).unwrap();
                let _ = wait.recv_timeout(Duration::from_secs(5));
            })
            .await
        });
        ready.await.unwrap();
        task.abort();
        let _ = task.await;
        assert_eq!(
            run(&one, || ()).await.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // Neither a different host nor a CPU-bound job is starved.
        let other = Budget::with_file_jobs(Limits::default(), 1).unwrap();
        run(&other.executor(), || ()).await.unwrap();
        one.run(0, || ()).await.unwrap();
        release.send(()).unwrap();
        run(&one, || ()).await.unwrap();
        assert_eq!(one.snapshot().jobs, 0);
        owner.close();
        assert!(matches!(
            one.run_file(Duration::from_secs(1), || ()).await,
            Err(Error::Closed)
        ));
        run(&other.executor(), || ()).await.unwrap();
    }
}
