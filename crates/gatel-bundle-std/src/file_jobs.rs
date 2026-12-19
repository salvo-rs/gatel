//! Bound direct filesystem submissions independently of the runtime pool.
//! A cancelled HTTP task cannot release a worker's reservation early.
use std::io;
use std::time::Duration;

use tokio::sync::Semaphore;

static JOBS: Semaphore = Semaphore::const_new(64);

pub(crate) async fn run<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> io::Result<T> {
    submit(&JOBS, job).await
}

async fn submit<T: Send + 'static>(
    jobs: &'static Semaphore,
    job: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    let permit = tokio::time::timeout(Duration::from_millis(100), jobs.acquire())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "file worker capacity exhausted"))?
        .map_err(io::Error::other)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        job()
    })
    .await
    .map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn aborted_caller_cannot_reuse_a_running_workers_slot() {
        static ONE: Semaphore = Semaphore::const_new(1);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(submit(&ONE, move || {
            started.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(5));
        }));
        ready.await.unwrap();
        task.abort();
        let _ = task.await;
        assert_eq!(
            submit(&ONE, || ()).await.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), ONE.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
    }
}
