use std::future::pending;
use std::future::ready;

use tokio::time::Instant;
use tokio::time::advance;

use super::*;

#[tokio::test(start_paused = true)]
async fn deadlines_reject_invalid_durations_and_fire_at_the_configured_interval() {
    for timeout in [Duration::ZERO, Duration::from_nanos(1), Duration::MAX] {
        assert!(
            matches!(Watchdog::new(timeout), Err(error) if error.kind() == ErrorKind::InvalidInput)
        );
    }
    for timeout in [
        Duration::from_millis(1),
        Duration::from_millis(35),
        Duration::from_secs(7200),
    ] {
        let start = Instant::now();
        let mut watchdog = Watchdog::new(timeout).unwrap();
        let mut wait = Box::pin(watchdog.wait(pending::<()>()));
        tokio::select! {
            biased;
            _ = &mut wait => panic!("The deadline fired before the timeout."),
            () = advance(timeout - Duration::from_micros(1)) => {}
        }
        assert!(watchdog.wait(ready(())).await.is_ok());
        advance(Duration::from_micros(1)).await;
        assert_eq!(wait.await.unwrap_err().kind(), ErrorKind::TimedOut);
        assert!((timeout..=timeout + Duration::from_millis(1)).contains(&start.elapsed()));
        assert_eq!(watchdog.progress().unwrap_err().kind(), ErrorKind::TimedOut);
    }
}

#[tokio::test(start_paused = true)]
async fn only_progress_extends_the_deadline_beyond_a_ten_second_probe() {
    let mut watchdog = Watchdog::new(Duration::from_secs(2)).unwrap();
    let start = Instant::now();
    for chunk in 0..12 {
        advance(Duration::from_secs(1)).await;
        assert_eq!(watchdog.wait(ready(chunk)).await.unwrap(), chunk);
        watchdog.progress().unwrap();
    }
    assert_eq!(start.elapsed(), Duration::from_secs(12));
    advance(Duration::from_secs(1)).await;
    watchdog.wait(ready(())).await.unwrap();
    advance(Duration::from_secs(1)).await;
    assert_eq!(
        watchdog.wait(ready(())).await.unwrap_err().kind(),
        ErrorKind::TimedOut
    );
}
