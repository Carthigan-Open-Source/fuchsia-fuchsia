// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::conversion::{
    convert_health_alert, convert_health_check_error, convert_health_check_response,
};
use crate::driver::DriverClient;
use fidl_fuchsia_driver_framework as fidl_fdf;
use fidl_next_fuchsia_driver_framework as fidl_next_fdf;
use fuchsia_async::TimeoutExt;
use futures::channel::mpsc;
use log::warn;

/// The maximum number of health alerts from a driver that can be queued for forwarding to
/// DriverManager. Alerts received while the queue is full are dropped.
pub const HEALTH_ALERT_QUEUE_CAPACITY: usize = 64;

// Per-level deadlines for a driver to answer a HealthCheck. A check that misses its deadline
// fails with TIMEOUT, which usually means the driver's dispatcher is wedged. These three
// constants mirror the deadlines documented on
// `fuchsia.driver.framework/HealthCheckRequest`; keep them in sync.
const PING_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(250);
const FAST_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(2);
const DEEP_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(120);

pub struct DriverEventHandler {
    pub alert_tx: mpsc::Sender<fidl_fdf::HealthAlert>,
    // Number of alerts dropped because the queue was full. Only used to rate-limit the warning.
    pub dropped: u64,
}

impl<T: fidl_next::Transport> fidl_next_fdf::DriverClientHandler<T> for DriverEventHandler {
    async fn on_health_alert(
        &mut self,
        request: fidl_next::Request<fidl_next_fdf::driver::OnHealthAlert, T>,
    ) {
        let Some(alert) = convert_health_alert(request.payload().alert) else {
            return;
        };
        if let Err(e) = self.alert_tx.try_send(alert)
            && e.is_full()
        {
            // Warn at 1, 2, 4, 8, ... drops so an alert flood doesn't become a log flood. This
            // mirrors the SDK's HealthAlertReporter.
            self.dropped += 1;
            if self.dropped.is_power_of_two() {
                warn!("Health alert queue full; dropped {} alerts so far", self.dropped);
            }
        }
    }
}

pub async fn forward_health_check(
    client: DriverClient,
    req_next: fidl_next_fdf::HealthCheckRequest,
) -> Result<fidl_fdf::HealthCheckResponse, fidl_fdf::HealthCheckError> {
    let timeout = match req_next {
        fidl_next_fdf::HealthCheckRequest::Ping => PING_TIMEOUT,
        fidl_next_fdf::HealthCheckRequest::Fast => FAST_TIMEOUT,
        fidl_next_fdf::HealthCheckRequest::Deep => DEEP_TIMEOUT,
    };
    async move {
        match client.health_check(req_next).await {
            Ok(Ok(resp)) => Ok(convert_health_check_response(resp)),
            Ok(Err(err)) => Err(convert_health_check_error(err)),
            // A driver built against an SDK that predates HealthCheck answers the flexible method
            // with UNKNOWN_METHOD. That is expected, not an error.
            Err(fidl_next::Error::Protocol(fidl_next::ProtocolError::FrameworkError(
                fidl_next::FrameworkError::UnknownMethod,
            ))) => Err(fidl_fdf::HealthCheckError::NotSupported),
            Err(e) => {
                log::warn!("Failed to forward HealthCheck to driver: {e:?}");
                Err(fidl_fdf::HealthCheckError::InternalError)
            }
        }
    }
    // On deadline the two-way future is dropped, which cancels the transaction so a late reply is
    // discarded. The check itself keeps running inside the driver until it finishes or the driver
    // stops.
    .on_timeout(fuchsia_async::MonotonicInstant::after(timeout), || {
        Err(fidl_fdf::HealthCheckError::Timeout)
    })
    .await
}
