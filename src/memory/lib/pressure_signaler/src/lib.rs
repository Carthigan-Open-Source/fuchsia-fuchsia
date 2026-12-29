// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Kernel memory pressure observation and `fuchsia.memorypressure.Provider` notification library.
//!
//! This crate watches Zircon kernel memory pressure events on the root job and exposes
//! [`PressureNotifier`] for serving `fuchsia.memorypressure.Provider` and
//! `fuchsia.memory.debug.MemoryPressure` while optionally invoking an in-process [`Level`]
//! callback.

#![forbid(unsafe_code)]

use fidl_fuchsia_feedback as ffeedback;
use futures::FutureExt as _;
use futures::future::LocalBoxFuture;
use log::warn;
use std::rc::Rc;

mod pressure_notifier;
mod pressure_observer;

pub use pressure_notifier::{PressureNotifier, SEND_CRITICAL_PRESSURE_CRASH_REPORTS_PATH};
pub use pressure_observer::Level;

use pressure_observer::PressureObserver;

/// Initializes a [`PressureNotifier`] and kernel pressure observer, latching any initial
/// kernel memory pressure level synchronously before returning.
///
/// Returns the initialized notifier together with a local future that pumps kernel memory
/// pressure level changes (or pends indefinitely if `root_job` is `None` or observer
/// initialization fails).
pub fn start_pressure_signaler(
    root_job: Option<&zx::Job>,
    crash_reporter: Option<ffeedback::CrashReporterProxy>,
    on_level_change: Option<impl Fn(Level) + 'static>,
) -> (Rc<PressureNotifier>, LocalBoxFuture<'static, Result<(), zx::Status>>) {
    let notifier = PressureNotifier::new(crash_reporter, on_level_change);

    let observer_future = match root_job.map(PressureObserver::new) {
        Some(Ok(mut observer)) => {
            if let Some(initial_level) = observer.poll_current_level() {
                notifier.post_level_change(initial_level);
            }
            let notifier_for_observer = Rc::clone(&notifier);
            async move {
                loop {
                    let level = observer.wait_on_level_change().await?;
                    notifier_for_observer.post_level_change(level);
                }
            }
            .boxed_local()
        }
        Some(Err(status)) => {
            warn!(
                "Failed to initialize PressureObserver; kernel memory pressure events will not be observed: {status}"
            );
            std::future::pending().boxed_local()
        }
        None => {
            warn!("Root job unavailable; kernel memory pressure events will not be observed");
            std::future::pending().boxed_local()
        }
    };

    (notifier, observer_future)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_memory_debug as fdebug;
    use fidl_fuchsia_memorypressure as fmp;
    use futures::StreamExt as _;

    #[fuchsia::test]
    async fn start_pressure_signaler_without_root_job_delivers_debug_signals_to_callback() {
        let (level_sender, mut level_receiver) = futures::channel::mpsc::unbounded();
        let (notifier, observer_future) = start_pressure_signaler(
            None,
            None,
            Some(move |level| {
                let _ = level_sender.unbounded_send(level);
            }),
        );

        // Without a root job handle, the observer future stays pending instead of terminating.
        assert!(observer_future.now_or_never().is_none());

        let (debug_proxy, debug_stream) = create_proxy_and_stream::<fdebug::MemoryPressureMarker>();
        notifier.handle_debug_stream(debug_stream);
        debug_proxy.signal(fmp::Level::Warning).expect("signal Warning");
        assert_eq!(level_receiver.next().await, Some(Level::Warning));
    }
}
