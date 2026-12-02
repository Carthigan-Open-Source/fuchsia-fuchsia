// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(any(all(debug_assertions, target_os = "fuchsia", not(doc)), test))]
use crate::log::warn;
#[cfg(any(all(debug_assertions, target_os = "fuchsia", not(doc)), test))]
use fuchsia_sync::Mutex;
#[cfg(any(all(debug_assertions, target_os = "fuchsia", not(doc)), test))]
use std::panic::Location;
#[cfg(any(debug_assertions, test))]
use std::sync::Arc;
#[cfg(any(debug_assertions, test))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(debug_assertions, test))]
use std::task::{Context, Poll, Wake, Waker};
#[cfg(any(debug_assertions, test))]
use std::time::{Duration, Instant};

#[cfg(any(debug_assertions, test))]
pub(crate) const ASSERT_NOT_TOO_LONG_TIMEOUT: Duration = Duration::from_secs(60);

#[cfg(all(debug_assertions, target_os = "fuchsia", not(doc)))]
static BACKTRACE_RATE_LIMITER: BacktraceRateLimiter =
    BacktraceRateLimiter::new(ASSERT_NOT_TOO_LONG_TIMEOUT);

#[cfg(all(debug_assertions, target_os = "fuchsia", not(doc)))]
pub(crate) fn request_backtrace_at(location: &Location<'_>) {
    BACKTRACE_RATE_LIMITER.request_backtrace_with(
        location,
        Instant::now,
        ::debug::backtrace_request_all_threads,
    );
}

#[cfg(all(debug_assertions, target_os = "fuchsia", not(doc)))]
#[track_caller]
pub(crate) fn request_backtrace() {
    request_backtrace_at(Location::caller());
}

#[cfg(any(all(debug_assertions, target_os = "fuchsia", not(doc)), test))]
#[derive(Debug, PartialEq, Eq)]
enum RateLimitState {
    Idle { cooldown_until: Option<Instant>, suppressed_count: u64 },
    InProgress { suppressed_count: u64 },
}

/// Coalesces concurrent backtrace requests and enforces a post-completion cooldown window.
///
/// `::debug::backtrace_request_all_threads()` triggers a software breakpoint exception handled by
/// `crashsvc`, which suspends all threads in the process while reading thread stacks and VMOs. If
/// multiple `debug_assert_not_too_long!` timers expire while the process is stalled or suspended in
/// `crashsvc`, firing backtrace requests for each expired timer back-to-back would repeatedly
/// re-suspend the process. Measuring the cooldown from when the dump completes ensures the process
/// gets at least `cooldown` of uninterrupted execution time before another dump can be triggered.
#[cfg(any(all(debug_assertions, target_os = "fuchsia", not(doc)), test))]
pub(crate) struct BacktraceRateLimiter {
    cooldown: Duration,
    state: Mutex<RateLimitState>,
}

#[cfg(any(all(debug_assertions, target_os = "fuchsia", not(doc)), test))]
impl BacktraceRateLimiter {
    pub(crate) const fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            state: Mutex::new(RateLimitState::Idle { cooldown_until: None, suppressed_count: 0 }),
        }
    }

    pub(crate) fn request_backtrace_with(
        &self,
        location: &Location<'_>,
        now_fn: impl Fn() -> Instant,
        dump_fn: impl FnOnce(),
    ) -> bool {
        let prior_suppressed = {
            let mut state = self.state.lock();
            let now = now_fn();
            match *state {
                RateLimitState::InProgress { ref mut suppressed_count } => {
                    *suppressed_count += 1;
                    let total_suppressed = *suppressed_count;
                    drop(state);
                    warn!(
                        "debug_assert_not_too_long! timed out at {}:{}; \
                         suppressing backtrace request (dump already in progress, suppressed={})",
                        location.file(),
                        location.line(),
                        total_suppressed,
                    );
                    return false;
                }
                RateLimitState::Idle { cooldown_until: Some(until), ref mut suppressed_count }
                    if now < until =>
                {
                    *suppressed_count += 1;
                    let total_suppressed = *suppressed_count;
                    let remaining = until - now;
                    drop(state);
                    warn!(
                        "debug_assert_not_too_long! timed out at {}:{}; \
                         suppressing backtrace request (cooldown remaining {:?}, suppressed={})",
                        location.file(),
                        location.line(),
                        remaining,
                        total_suppressed,
                    );
                    return false;
                }
                RateLimitState::Idle { suppressed_count, .. } => {
                    *state = RateLimitState::InProgress { suppressed_count: 0 };
                    suppressed_count
                }
            }
        };

        let cooldown = self.cooldown;
        scopeguard::defer! {
            let mut state = self.state.lock();
            let completed_at = now_fn();
            let suppressed_count = match *state {
                RateLimitState::InProgress { suppressed_count } => suppressed_count,
                RateLimitState::Idle { suppressed_count, .. } => suppressed_count,
            };
            *state = RateLimitState::Idle {
                cooldown_until: Some(completed_at + cooldown),
                suppressed_count,
            };
        }

        if prior_suppressed > 0 {
            warn!(
                "debug_assert_not_too_long! timed out at {}:{}; \
                 requesting backtrace (suppressed {} prior requests)",
                location.file(),
                location.line(),
                prior_suppressed,
            );
        } else {
            warn!(
                "debug_assert_not_too_long! timed out at {}:{}; requesting backtrace",
                location.file(),
                location.line(),
            );
        }

        dump_fn();
        true
    }
}

#[cfg(any(debug_assertions, test))]
struct ThreadWaker {
    thread: std::thread::Thread,
    unparked: AtomicBool,
}

#[cfg(any(debug_assertions, test))]
impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.unparked.swap(true, Ordering::Release) {
            self.thread.unpark();
        }
    }
}

/// Polls `fut` to completion by blocking the current thread, invoking `on_timeout` whenever the
/// future has not completed within `timeout`.
///
/// Enforces the same `futures::executor::enter()` re-entrancy guard as
/// `futures::executor::block_on` so debug and release builds have identical nesting rules.
#[cfg(any(debug_assertions, test))]
pub(crate) fn block_on_with_timeout<F: Future>(
    fut: F,
    timeout: Duration,
    mut on_timeout: impl FnMut(),
) -> F::Output {
    let _enter = futures::executor::enter()
        .expect("cannot execute blocking future from within another executor");

    thread_local! {
        static WAKER: Arc<ThreadWaker> = Arc::new(ThreadWaker {
            thread: std::thread::current(),
            unparked: AtomicBool::new(false),
        });
    }

    WAKER.with(|thread_waker| {
        thread_waker.unparked.store(false, Ordering::Relaxed);
        let waker = Waker::from(Arc::clone(thread_waker));
        let mut cx = Context::from_waker(&waker);
        let mut fut = std::pin::pin!(fut);
        let mut deadline: Option<Instant> = None;

        loop {
            if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
                return out;
            }
            while !thread_waker.unparked.swap(false, Ordering::Acquire) {
                let now = Instant::now();
                let current_deadline = *deadline.get_or_insert_with(|| now + timeout);
                match current_deadline.checked_duration_since(now) {
                    Some(remaining) if !remaining.is_zero() => {
                        std::thread::park_timeout(remaining);
                    }
                    _ => {
                        on_timeout();
                        deadline = None;
                        break;
                    }
                }
            }
        }
    })
}

macro_rules! debug_assert_not_too_long {
    ($future:expr $(, $arg:tt)*) => {{
        #[cfg(debug_assertions)]
        {
            use futures::future::FutureExt;
            let future = $future.fuse();
            futures::pin_mut!(future);
            loop {
                futures::select_biased! {
                    result = future => break result,
                    () = fuchsia_async::Timer::new(
                        $crate::debug_assert_not_too_long::ASSERT_NOT_TOO_LONG_TIMEOUT,
                    )
                    .fuse() => {
                        #[cfg(all(target_os = "fuchsia", not(doc)))]
                        $crate::debug_assert_not_too_long::request_backtrace();
                        #[cfg(not(target_os = "fuchsia"))]
                        panic!($($arg),*);
                    }
                }
            }
        }
        #[cfg(not(debug_assertions))]
        $future.await
    }};
}

macro_rules! debug_assert_not_too_long_blocking {
    ($future:expr $(, $arg:tt)*) => {{
        #[cfg(debug_assertions)]
        {
            #[cfg(all(target_os = "fuchsia", not(doc)))]
            let location = std::panic::Location::caller();
            $crate::debug_assert_not_too_long::block_on_with_timeout(
                $future,
                $crate::debug_assert_not_too_long::ASSERT_NOT_TOO_LONG_TIMEOUT,
                || {
                    #[cfg(all(target_os = "fuchsia", not(doc)))]
                    $crate::debug_assert_not_too_long::request_backtrace_at(location);
                    #[cfg(not(target_os = "fuchsia"))]
                    panic!($($arg),*);
                },
            )
        }
        #[cfg(not(debug_assertions))]
        futures::executor::block_on($future)
    }};
}

#[cfg(test)]
mod tests {
    use super::{
        ASSERT_NOT_TOO_LONG_TIMEOUT, BacktraceRateLimiter, RateLimitState, block_on_with_timeout,
    };
    use futures::channel::oneshot;
    use std::cell::Cell;
    use std::panic::Location;
    use std::pin::Pin;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn oneshot_with_poll_signal<T>()
    -> (impl Future<Output = T>, mpsc::Receiver<()>, oneshot::Sender<T>) {
        let (tx, mut rx) = oneshot::channel();
        let (polled_tx, polled_rx) = mpsc::channel();
        let mut polled_tx = Some(polled_tx);
        let fut = std::future::poll_fn(move |cx| {
            let res = Pin::new(&mut rx).poll(cx).map(Result::unwrap);
            if let Some(polled_tx) = polled_tx.take() {
                let _ = polled_tx.send(());
            }
            res
        });
        (fut, polled_rx, tx)
    }

    #[fuchsia::test]
    fn test_block_on_with_timeout_ready_immediately() {
        let result = block_on_with_timeout(std::future::ready(42), Duration::from_secs(60), || {
            panic!("immediately-ready future must not time out");
        });
        assert_eq!(result, 42);
    }

    #[fuchsia::test]
    fn test_block_on_with_timeout_cross_thread_wakeup() {
        let (fut, polled_rx, tx) = oneshot_with_poll_signal();
        let result = std::thread::scope(|scope| {
            scope.spawn(move || {
                polled_rx.recv().unwrap();
                tx.send(99).unwrap();
            });
            block_on_with_timeout(fut, Duration::from_secs(60), || {
                panic!("future woken from another thread must not time out");
            })
        });
        assert_eq!(result, 99);
    }

    #[fuchsia::test]
    fn test_block_on_with_timeout_fires_and_continues() {
        let (fut, polled_rx, tx) = oneshot_with_poll_signal();
        let (timed_out_tx, timed_out_rx) = mpsc::channel();
        let mut timeouts = 0u32;
        let result = std::thread::scope(|scope| {
            scope.spawn(move || {
                polled_rx.recv().unwrap();
                timed_out_rx.recv().unwrap();
                tx.send(123).unwrap();
            });
            block_on_with_timeout(fut, Duration::from_millis(20), || {
                timeouts += 1;
                if timeouts == 1 {
                    let _ = timed_out_tx.send(());
                }
            })
        });
        assert_eq!(result, 123);
        assert!(timeouts >= 1);
    }

    #[fuchsia::test]
    #[should_panic(expected = "cannot execute blocking future from within another executor")]
    fn test_block_on_with_timeout_panics_inside_futures_block_on() {
        futures::executor::block_on(async {
            block_on_with_timeout(std::future::ready(()), Duration::from_secs(60), || {});
        });
    }

    #[fuchsia::test]
    #[should_panic(expected = "cannot execute blocking future from within another executor")]
    fn test_block_on_with_timeout_panics_when_nested() {
        block_on_with_timeout(
            async {
                block_on_with_timeout(std::future::ready(()), Duration::from_secs(60), || {});
            },
            Duration::from_secs(60),
            || {},
        );
    }

    #[fuchsia::test]
    fn test_debug_assert_not_too_long_blocking_macro() {
        assert_eq!(debug_assert_not_too_long_blocking!(std::future::ready(1)), 1);
        assert_eq!(
            debug_assert_not_too_long_blocking!(std::future::ready(2), "timed out: {}", 2),
            2
        );
    }

    #[fuchsia::test]
    fn test_rate_limiter_coalesces_in_progress_and_enforces_post_completion_cooldown() {
        let limiter = BacktraceRateLimiter::new(ASSERT_NOT_TOO_LONG_TIMEOUT);
        let base = Instant::now();
        let offset_secs = Cell::new(0u64);
        let now_fn = || base + Duration::from_secs(offset_secs.get());
        let dump_count = Cell::new(0u32);
        let location = Location::caller();

        // First timeout at t=60s triggers a backtrace dump.
        offset_secs.set(60);
        let dumped = limiter.request_backtrace_with(location, &now_fn, || {
            dump_count.set(dump_count.get() + 1);

            // Simulate two other threads timing out while crashsvc is still dumping (t=65s, t=200s).
            offset_secs.set(65);
            assert!(!limiter.request_backtrace_with(location, &now_fn, || {
                panic!("in-progress backtrace must suppress concurrent request");
            }));
            offset_secs.set(200);
            assert!(!limiter.request_backtrace_with(location, &now_fn, || {
                panic!("in-progress backtrace must suppress concurrent request");
            }));

            // Simulate crashsvc taking 300s to read pager-backed VMOs before resuming the process
            // at t=360s.
            offset_secs.set(360);
        });
        assert!(dumped);
        assert_eq!(dump_count.get(), 1);

        // Cooldown must be measured from completion (t=360s -> until t=420s), not start (t=60s).
        // Expired timers polled immediately after process resume at t=360s or at t=419s must be
        // suppressed.
        for t in [360, 390, 419] {
            offset_secs.set(t);
            assert!(!limiter.request_backtrace_with(location, &now_fn, || {
                panic!("request within post-completion cooldown at t={t}s must be suppressed");
            }));
        }
        assert_eq!(
            *limiter.state.lock(),
            RateLimitState::Idle {
                cooldown_until: Some(base + Duration::from_secs(420)),
                suppressed_count: 5,
            }
        );

        // Once 60s have elapsed after completion (t=420s), a new backtrace dump is allowed and
        // resets the suppressed counter.
        offset_secs.set(420);
        assert!(limiter.request_backtrace_with(location, &now_fn, || {
            dump_count.set(dump_count.get() + 1);
        }));
        assert_eq!(dump_count.get(), 2);
        assert_eq!(
            *limiter.state.lock(),
            RateLimitState::Idle {
                cooldown_until: Some(base + Duration::from_secs(480)),
                suppressed_count: 0,
            }
        );
    }

    #[cfg(panic = "unwind")]
    #[fuchsia::test]
    fn test_rate_limiter_recovers_after_unwind() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let limiter = BacktraceRateLimiter::new(ASSERT_NOT_TOO_LONG_TIMEOUT);
        let base = Instant::now();
        let offset_secs = Cell::new(0u64);
        let now_fn = || base + Duration::from_secs(offset_secs.get());
        let location = Location::caller();

        let unwind_result = catch_unwind(AssertUnwindSafe(|| {
            limiter.request_backtrace_with(location, &now_fn, || {
                offset_secs.set(10);
                panic!("simulated unwind during dump");
            });
        }));
        assert!(unwind_result.is_err());

        // State must have transitioned back to Idle with cooldown starting at t=10s (until t=70s).
        offset_secs.set(69);
        assert!(!limiter.request_backtrace_with(location, &now_fn, || {
            panic!("should still be in cooldown at t=69s");
        }));

        offset_secs.set(70);
        let dumped = Cell::new(false);
        assert!(limiter.request_backtrace_with(location, &now_fn, || {
            dumped.set(true);
        }));
        assert!(dumped.get());
    }
}
