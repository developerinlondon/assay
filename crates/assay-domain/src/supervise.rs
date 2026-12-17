//! Restart long-lived background loops that panic.
//!
//! Engines build with `panic = "unwind"`, so a panic in a detached
//! `tokio::spawn` ends only that task. Without supervision a scheduler,
//! heartbeat or sweep would stop silently while the process looks healthy.

use std::any::Any;
use std::future::Future;
use std::time::Duration;

use tokio::task::{AbortHandle, JoinHandle};

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const HEALTHY_RUN: Duration = Duration::from_secs(60);

/// Spawn `make()` and spawn it again, with exponential backoff, each time
/// it panics. A task that returns is not restarted. Aborting the returned
/// handle aborts the running task too.
pub fn spawn_supervised<F, Fut>(name: &'static str, make: F) -> JoinHandle<()>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let make = std::sync::Arc::new(make);
    tokio::spawn(async move {
        let mut backoff = MIN_BACKOFF;
        loop {
            let started = tokio::time::Instant::now();
            // `make` runs inside the child, so a panic while it sets up the
            // loop is restarted like one inside the loop.
            let make = std::sync::Arc::clone(&make);
            let task = tokio::spawn(async move { make().await });
            let guard = AbortOnDrop(task.abort_handle());
            let outcome = task.await;
            drop(guard);
            match outcome {
                Ok(()) => {
                    tracing::warn!(task = name, "background task returned; not restarting");
                    return;
                }
                Err(e) if e.is_panic() => {
                    if started.elapsed() >= HEALTHY_RUN {
                        backoff = MIN_BACKOFF;
                    }
                    tracing::error!(
                        task = name,
                        restart_in_secs = backoff.as_secs(),
                        "background task panicked; restarting"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(_) => return,
            }
        }
    })
}

/// Longest panic message the hook logs. A message can be built from request
/// data, so only its start is kept; the location says where to look.
pub const PANIC_MESSAGE_LOG_CHARS: usize = 80;

/// Replace the default hook, which prints the whole panic message to stderr,
/// with one ERROR event carrying the panic's location and the start of its
/// message.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let message = truncated_message(info.payload());
        // Before tracing is set up (argument parsing, config load) an event
        // would go nowhere, so the panic goes to stderr like the default hook.
        if tracing::dispatcher::has_been_set() {
            tracing::error!(location = %location, message = %message, "panic");
        } else {
            eprintln!("panic at {location}: {message}");
            let backtrace = std::backtrace::Backtrace::capture();
            if backtrace.status() == std::backtrace::BacktraceStatus::Captured {
                eprintln!("{backtrace}");
            }
        }
    }));
}

fn truncated_message(payload: &(dyn Any + Send)) -> String {
    let full = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("non-string panic payload");
    match full.char_indices().nth(PANIC_MESSAGE_LOG_CHARS) {
        Some((cut, _)) => format!("{}…", &full[..cut]),
        None => full.to_string(),
    }
}

/// One handle for `main` and the `children` started alongside it. It
/// finishes when they all have; aborting it aborts every one of them.
pub fn with_children(main: JoinHandle<()>, children: Vec<JoinHandle<()>>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let _guards: Vec<AbortOnDrop> = std::iter::once(&main)
            .chain(&children)
            .map(|h| AbortOnDrop(h.abort_handle()))
            .collect();
        let _ = main.await;
        for child in children {
            let _ = child.await;
        }
    })
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn a_long_panic_message_is_cut_so_request_data_past_the_cut_is_not_logged() {
        let secret = "user-supplied-token-value";
        let msg = format!("{}{secret}", "x".repeat(PANIC_MESSAGE_LOG_CHARS));
        let logged = truncated_message(&msg);
        assert!(!logged.contains(secret), "{logged}");
        assert_eq!(logged.chars().count(), PANIC_MESSAGE_LOG_CHARS + 1);
        assert_eq!(truncated_message(&"short"), "short");
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_loop_is_restarted_until_it_runs() {
        let starts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&starts);
        let handle = spawn_supervised("test-loop", move || {
            let counter = Arc::clone(&counter);
            async move {
                if counter.fetch_add(1, Ordering::SeqCst) < 2 {
                    panic!("transient bug");
                }
            }
        });
        handle.await.unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_while_building_the_loop_is_restarted_too() {
        let builds = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&builds);
        let handle = spawn_supervised("test-loop", move || {
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("setup bug");
            }
            async {}
        });
        handle.await.unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    fn ticking_loop(ticks: &Arc<AtomicUsize>) -> JoinHandle<()> {
        let counter = Arc::clone(ticks);
        spawn_supervised("test-loop", move || {
            let counter = Arc::clone(&counter);
            async move {
                loop {
                    counter.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        })
    }

    async fn abort_and_assert_stopped(handle: JoinHandle<()>, ticks: &[&Arc<AtomicUsize>]) {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        handle.abort();
        let _ = handle.await;
        let seen: Vec<usize> = ticks.iter().map(|t| t.load(Ordering::SeqCst)).collect();
        tokio::time::sleep(Duration::from_secs(10)).await;
        let after: Vec<usize> = ticks.iter().map(|t| t.load(Ordering::SeqCst)).collect();
        assert!(seen.iter().all(|&n| n > 0), "{seen:?}");
        assert_eq!(after, seen);
    }

    #[tokio::test(start_paused = true)]
    async fn aborting_the_supervisor_stops_the_running_task() {
        let ticks = Arc::new(AtomicUsize::new(0));
        abort_and_assert_stopped(ticking_loop(&ticks), &[&ticks]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn aborting_the_owning_handle_stops_main_and_children() {
        let (main, child) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let handle = with_children(ticking_loop(&main), vec![ticking_loop(&child)]);
        abort_and_assert_stopped(handle, &[&main, &child]).await;
    }
}
