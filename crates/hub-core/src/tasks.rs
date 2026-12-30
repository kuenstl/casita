//! Tasks that run other tasks.

use tokio::task::JoinError;

/// Passes a panic in a finished task on to the caller. Left in the
/// `JoinError`, it would stop one device for good while the hub goes on
/// showing its last state; passed on, it ends the hub, and the service
/// manager starts it again.
pub fn propagate<T>(finished: Result<T, JoinError>) -> Option<T> {
    match finished {
        Ok(value) => Some(value),
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        // Aborted, which somebody asked for.
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_reaches_whoever_waits_for_the_outer_task() {
        let outer = tokio::spawn(async {
            let inner = tokio::spawn(async { panic!("device task broke") });
            propagate::<()>(inner.await);
        });
        let err = outer.await.unwrap_err();
        assert!(err.is_panic());
        assert!(err.to_string().contains("device task broke"), "{err}");
    }

    #[tokio::test]
    async fn results_pass_and_an_abort_is_no_panic() {
        assert_eq!(propagate(tokio::spawn(async { 1 }).await), Some(1));
        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        assert_eq!(propagate(task.await), None);
    }
}
