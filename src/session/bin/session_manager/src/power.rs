// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Context;
use fidl_fuchsia_power_system as fsystem;
use rand::RngExt as _;
use rand::distr::Alphanumeric;

const LEASE_NAME_RANDOM_SUFFIX_LEN: usize = 8;

/// A lease on the system's Application Activity power element held on behalf of the session.
///
/// After `session_manager` starts, an Application Activity lease is taken from SAG and retained.
/// The session component may fetch the lease from `session_manager` and decide when to drop it.
///
/// When stopping or restarting the session, the lease will be recreated if it was previously
/// taken, returning `session_manager` to the initial started state.
#[derive(Debug)]
pub struct PowerLease {
    lease: Option<fsystem::LeaseToken>,
}

impl PowerLease {
    /// Takes an Application Activity lease from SAG and signals boot completion.
    ///
    /// Blocks until the lease is satisfied before calling `BootControl.SetBootComplete`.
    ///
    /// # Errors
    ///
    /// Returns an error if a required protocol cannot be reached or SAG does not grant the lease.
    pub async fn new() -> Result<Self, anyhow::Error> {
        let activity_governor =
            fuchsia_component::client::connect_to_protocol::<fsystem::ActivityGovernorMarker>()?;
        let boot_control =
            fuchsia_component::client::connect_to_protocol::<fsystem::BootControlMarker>()?;

        Self::acquire(&activity_governor, &boot_control).await
    }

    async fn acquire(
        activity_governor: &fsystem::ActivityGovernorProxy,
        boot_control: &fsystem::BootControlProxy,
    ) -> Result<Self, anyhow::Error> {
        // TODO(https://fxbug.dev/316023943): also depend on execution_resume_latency after implemented.
        let random_string: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(LEASE_NAME_RANDOM_SUFFIX_LEN)
            .map(char::from)
            .collect();
        // SAG replies once the lease is satisfied.
        let lease = activity_governor
            .take_application_activity_lease(&format!("session-manager-lease-{random_string}"))
            .await
            .context("cannot take an Application Activity lease from SAG")?;

        let () = boot_control.set_boot_complete().await?;

        Ok(Self { lease: Some(lease) })
    }

    pub fn take_lease(&mut self) -> Option<fsystem::LeaseToken> {
        self.lease.take()
    }

    pub fn has_lease(&self) -> bool {
        self.lease.is_some()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use fidl::endpoints::create_proxy_and_stream;
    use fuchsia_async as fasync;
    use futures::StreamExt as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[fuchsia::test]
    async fn acquire_leases_application_activity_before_completing_boot() {
        let (activity_governor, mut activity_governor_stream) =
            create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        let (boot_control, mut boot_control_stream) =
            create_proxy_and_stream::<fsystem::BootControlMarker>();

        let lease_satisfied = Arc::new(AtomicBool::new(false));
        let boot_completed = Arc::new(AtomicBool::new(false));

        let lease_satisfied_clone = Arc::clone(&lease_satisfied);
        let activity_governor_task = fasync::Task::local(async move {
            let Some(Ok(fsystem::ActivityGovernorRequest::TakeApplicationActivityLease {
                name,
                responder,
            })) = activity_governor_stream.next().await
            else {
                panic!("Expected TakeApplicationActivityLease request");
            };
            assert!(name.starts_with("session-manager-lease-"));
            let (client_token, _server_token) = fsystem::LeaseToken::create();
            lease_satisfied_clone.store(true, Ordering::SeqCst);
            let _ = responder.send(client_token);
            // Any other request, such as one for SAG's power elements, is unexpected.
            assert!(activity_governor_stream.next().await.is_none());
        });

        let lease_satisfied_for_boot = Arc::clone(&lease_satisfied);
        let boot_completed_clone = Arc::clone(&boot_completed);
        let _boot_task = fasync::Task::local(async move {
            let Some(Ok(fsystem::BootControlRequest::SetBootComplete { responder })) =
                boot_control_stream.next().await
            else {
                panic!("Expected SetBootComplete request");
            };
            assert!(
                lease_satisfied_for_boot.load(Ordering::SeqCst),
                "SetBootComplete called before TakeApplicationActivityLease completed"
            );
            boot_completed_clone.store(true, Ordering::SeqCst);
            let _ = responder.send();
        });

        let power_lease = PowerLease::acquire(&activity_governor, &boot_control).await.unwrap();
        assert!(boot_completed.load(Ordering::SeqCst));
        assert!(power_lease.has_lease());

        // Close the channel so that the task can check that no other request was made.
        drop(activity_governor);
        activity_governor_task.await;
    }

    #[fuchsia::test]
    async fn take_lease_returns_token_once() {
        let (activity_governor, mut activity_governor_stream) =
            create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        let (boot_control, mut boot_control_stream) =
            create_proxy_and_stream::<fsystem::BootControlMarker>();

        let _activity_governor_task = fasync::Task::local(async move {
            let Some(Ok(fsystem::ActivityGovernorRequest::TakeApplicationActivityLease {
                responder,
                ..
            })) = activity_governor_stream.next().await
            else {
                panic!("Expected TakeApplicationActivityLease request");
            };
            let (client_token, _server_token) = fsystem::LeaseToken::create();
            let _ = responder.send(client_token);
        });

        let _boot_task = fasync::Task::local(async move {
            if let Some(Ok(fsystem::BootControlRequest::SetBootComplete { responder })) =
                boot_control_stream.next().await
            {
                let _ = responder.send();
            }
        });

        let mut power_lease = PowerLease::acquire(&activity_governor, &boot_control).await.unwrap();
        assert!(power_lease.has_lease());
        assert!(power_lease.take_lease().is_some());
        assert!(!power_lease.has_lease());
        assert!(power_lease.take_lease().is_none());
    }

    #[fuchsia::test]
    async fn acquire_returns_error_without_completing_boot_when_lease_fails() {
        let (activity_governor, mut activity_governor_stream) =
            create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        let (boot_control, mut boot_control_stream) =
            create_proxy_and_stream::<fsystem::BootControlMarker>();

        // SAG reports a failure to create the lease by closing the channel without a response.
        let _activity_governor_task = fasync::Task::local(async move {
            let request = activity_governor_stream.next().await;
            assert_matches!(
                request,
                Some(Ok(fsystem::ActivityGovernorRequest::TakeApplicationActivityLease { .. }))
            );
            drop(request);
            drop(activity_governor_stream);
        });

        let err = PowerLease::acquire(&activity_governor, &boot_control)
            .await
            .expect_err("acquire should fail when SAG closes the channel");
        assert!(
            format!("{err:#}").contains("cannot take an Application Activity lease from SAG"),
            "unexpected error: {err:#}"
        );
        drop(boot_control);
        assert!(boot_control_stream.next().await.is_none());
    }
}
