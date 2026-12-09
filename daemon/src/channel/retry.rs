//! Retrying a connection attempt for as long as the failure it hit is
//! worth waiting out.
//!
//! Some connect failures clear up on their own a moment later: the other
//! computer's Flow is still starting, or (macOS) this app's Local Network
//! access is waiting on the person to answer the system prompt the first
//! attempt raised. Until that prompt is answered every outgoing local
//! connection fails at once, so a single attempt reports a failure the
//! person has just been asked to fix.

use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;

/// Calls `attempt` until it succeeds, pausing `pause` between tries.
/// `window` says, for the latest failure, how long since the first
/// attempt retrying may go on; once the next try would start past it,
/// that failure is returned.
pub async fn retry_while<T, E, F, Fut>(
    mut attempt: F,
    window: impl Fn(&E) -> Duration,
    pause: Duration,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let started = Instant::now();
    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(err) if started.elapsed() + pause >= window(&err) => return Err(err),
            Err(_) => tokio::time::sleep(pause).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const PAUSE: Duration = Duration::from_millis(500);

    #[tokio::test(start_paused = true)]
    async fn succeeds_once_the_failure_clears() {
        let tries = Cell::new(0);
        let result: Result<u32, &str> = retry_while(
            || {
                tries.set(tries.get() + 1);
                let n = tries.get();
                async move {
                    if n < 3 {
                        Err("not yet")
                    } else {
                        Ok(n)
                    }
                }
            },
            |_| Duration::from_secs(5),
            PAUSE,
        )
        .await;
        assert_eq!(result, Ok(3));
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_with_the_last_failure_when_its_window_runs_out() {
        let tries = Cell::new(0);
        let started = Instant::now();
        let result: Result<(), u32> = retry_while(
            || {
                tries.set(tries.get() + 1);
                let n = tries.get();
                async move { Err(n) }
            },
            |_| Duration::from_secs(2),
            PAUSE,
        )
        .await;
        assert_eq!(result, Err(4), "tries at 0, 0.5, 1 and 1.5 s");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_with_no_window_is_returned_at_once() {
        let tries = Cell::new(0);
        let result: Result<(), &str> = retry_while(
            || {
                tries.set(tries.get() + 1);
                async { Err("timed out") }
            },
            |_| Duration::ZERO,
            PAUSE,
        )
        .await;
        assert_eq!(result, Err("timed out"));
        assert_eq!(tries.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn each_failure_brings_its_own_window() {
        // Refused (short window) first, then the slow-clearing kind.
        let tries = Cell::new(0);
        let result: Result<(), &str> = retry_while(
            || {
                tries.set(tries.get() + 1);
                let n = tries.get();
                async move { Err(if n == 1 { "refused" } else { "no route" }) }
            },
            |err| match *err {
                "no route" => Duration::from_secs(10),
                _ => Duration::from_secs(1),
            },
            PAUSE,
        )
        .await;
        assert_eq!(result, Err("no route"));
        assert_eq!(tries.get(), 20, "kept going for the longer window");
    }
}
