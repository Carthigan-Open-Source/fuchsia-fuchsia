// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fastboot_interface::{
    Fastboot, FastbootError, FastbootInterface, RebootEvent, UploadProgress, Variable,
};
use crate::stream::StreamCommand;
use chrono::Duration;
use ffx_futures::BoxFuture;
use std::collections::HashMap;
use tokio::sync::mpsc::Sender;

/// Returns whether a fastboot variable is safe to cache in memory.
///
/// Only immutable variables describing hardware properties, static partition geometry,
/// or fixed version metadata are cached. Mutable variables such as `current-slot`,
/// `unlocked`, slot bootability metadata, or hardware sensors/telemetry are not cached
/// to ensure fresh state is always read from the target.
pub fn is_cacheable_variable(name: &str) -> bool {
    match name {
        "version"
        | "version-bootloader"
        | "version-baseband"
        | "version-gbl"
        | "product"
        | "hw-revision"
        | "variant"
        | "serialno"
        | "max-download-size"
        | "slot-count"
        | "is-userspace"
        | "secure"
        | "erase-block-size"
        | "logical-block-size"
        | "stream-segment-size" => true,
        var if var.starts_with("partition-type:")
            || var.starts_with("partition-size:")
            || var.starts_with("partition-start:")
            || var.starts_with("has-slot:")
            || var.starts_with("is-logical:") =>
        {
            true
        }
        _ => false,
    }
}

/// `CachingFastboot` is a wrapper around any [`FastbootInterface`] that caches
/// immutable fastboot variables (such as hardware revision, product, max download size,
/// and partition layout geometry) in memory.
///
/// Dynamic / mutable variables (such as `current-slot`, `unlocked`, and slot state)
/// are not cached and are always forwarded directly to the underlying interface.
/// When reboot or boot commands are issued, the variable cache is automatically invalidated.
#[derive(Debug)]
pub struct CachingFastboot<T> {
    inner: T,
    var_cache: HashMap<String, Result<String, String>>,
}

impl<T> CachingFastboot<T> {
    /// Creates a new `CachingFastboot` wrapping `inner`.
    pub fn new(inner: T) -> Self {
        Self { inner, var_cache: HashMap::new() }
    }

    /// Clears the in-memory variable cache.
    pub fn clear_cache(&mut self) {
        self.var_cache.clear();
    }
}

impl<T: Fastboot + Send> Fastboot for CachingFastboot<T> {
    fn get_var<'a>(&'a mut self, name: &'a str) -> BoxFuture<'a, Result<String, FastbootError>> {
        Box::pin(async move {
            let should_cache = is_cacheable_variable(name);
            if should_cache && let Some(cached) = self.var_cache.get(name) {
                return cached
                    .as_ref()
                    .map(|val| {
                        log::trace!("Returning cached fastboot var {name}: '{val}'");
                        val.clone()
                    })
                    .map_err(|msg| {
                        log::trace!("Returning cached failure for fastboot var {name}: '{msg}'");
                        FastbootError::GetVariableError {
                            variable: name.to_string(),
                            message: msg.clone(),
                        }
                    });
            }

            match self.inner.get_var(name).await {
                Ok(val) => {
                    if should_cache {
                        log::trace!("Caching successful fastboot var {name}: '{val}'");
                        self.var_cache.insert(name.to_string(), Ok(val.clone()));
                    }
                    Ok(val)
                }
                Err(FastbootError::GetVariableError { ref variable, ref message }) => {
                    if should_cache {
                        log::trace!("Caching failed fastboot var {name}: '{message}'");
                        self.var_cache.insert(variable.clone(), Err(message.clone()));
                    }
                    Err(FastbootError::GetVariableError {
                        variable: variable.clone(),
                        message: message.clone(),
                    })
                }
                Err(e) => Err(e),
            }
        })
    }

    fn get_all_vars(
        &mut self,
        listener: Sender<Variable>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            let (cached_tx, mut cached_rx) = tokio::sync::mpsc::channel(100);
            let Self { inner, var_cache } = self;
            let (send_res, ()) = futures::join!(inner.get_all_vars(cached_tx), async {
                while let Some(var) = cached_rx.recv().await {
                    if is_cacheable_variable(&var.name) {
                        var_cache.insert(var.name.clone(), Ok(var.value.clone()));
                    }
                    let _ = listener.send(var).await;
                }
            });
            send_res
        })
    }

    fn flash<'a>(
        &'a mut self,
        partition_name: &'a str,
        path: &'a str,
        listener: Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        self.inner.flash(partition_name, path, listener, timeout)
    }

    fn flash_from_reader<'a>(
        &'a mut self,
        partition_name: &'a str,
        size: u32,
        reader: &'a mut (dyn std::io::Read + Send),
        listener: Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        self.inner.flash_from_reader(partition_name, size, reader, listener, timeout)
    }

    fn erase<'a>(
        &'a mut self,
        partition_name: &'a str,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        self.inner.erase(partition_name)
    }

    fn boot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            self.var_cache.clear();
            self.inner.boot().await
        })
    }

    fn reboot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            self.var_cache.clear();
            self.inner.reboot().await
        })
    }

    fn reboot_bootloader(
        &mut self,
        listener: Sender<RebootEvent>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            self.var_cache.clear();
            self.inner.reboot_bootloader(listener).await
        })
    }

    fn reboot_fastboot(
        &mut self,
        listener: Sender<RebootEvent>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            // `is-userspace`, `max-download-size`, and `stream-segment-size` differ
            // between the bootloader and userspace fastboot.
            self.var_cache.clear();
            self.inner.reboot_fastboot(listener).await
        })
    }

    fn continue_boot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        self.inner.continue_boot()
    }

    fn continue_boot_and_wait(
        &mut self,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        self.inner.continue_boot_and_wait(timeout)
    }

    fn get_staged<'a>(&'a mut self, path: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        self.inner.get_staged(path)
    }

    fn stage<'a>(
        &'a mut self,
        path: &'a str,
        listener: Sender<UploadProgress>,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        self.inner.stage(path, listener)
    }

    fn set_active<'a>(&'a mut self, slot: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        self.inner.set_active(slot)
    }

    fn oem<'a>(&'a mut self, command: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        self.inner.oem(command)
    }

    fn oem_with_timeout<'a>(
        &'a mut self,
        command: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        self.inner.oem_with_timeout(command, timeout)
    }

    fn supports_gbl_async_tasks(&self) -> bool {
        self.inner.supports_gbl_async_tasks()
    }

    fn stream<'a>(
        &'a mut self,
        partition_name: &'a str,
        stream_command: StreamCommand,
        listener: &'a Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        self.inner.stream(partition_name, stream_command, listener, timeout)
    }
}

impl<T: FastbootInterface + Send> FastbootInterface for CachingFastboot<T> {}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test::setup;

    #[fuchsia::test]
    async fn test_caching_immutable_variable() {
        let (state, interface) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var("version".to_string(), "0.4".to_string());
        }

        let mut caching = CachingFastboot::new(interface);

        // First read hits underlying interface
        assert_eq!(caching.get_var("version").await.unwrap(), "0.4");
        assert_eq!(state.lock().unwrap().get_var_call_count("version"), (true, 1));

        // Second read hits cache
        assert_eq!(caching.get_var("version").await.unwrap(), "0.4");
        assert_eq!(state.lock().unwrap().get_var_call_count("version"), (true, 1));
    }

    #[fuchsia::test]
    async fn test_uncached_mutable_variable() {
        let (state, interface) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var("current-slot".to_string(), "a".to_string());
        }

        let mut caching = CachingFastboot::new(interface);

        assert_eq!(caching.get_var("current-slot").await.unwrap(), "a");
        assert_eq!(state.lock().unwrap().get_var_call_count("current-slot"), (true, 1));

        // Change value in underlying state
        {
            let mut s = state.lock().unwrap();
            s.set_var("current-slot".to_string(), "b".to_string());
        }

        // Second read bypasses cache and reflects updated value
        assert_eq!(caching.get_var("current-slot").await.unwrap(), "b");
        assert_eq!(state.lock().unwrap().get_var_call_count("current-slot"), (true, 2));
    }

    #[fuchsia::test]
    async fn test_cache_cleared_on_reboot() {
        let (state, interface) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var("version".to_string(), "0.4".to_string());
        }

        let mut caching = CachingFastboot::new(interface);

        assert_eq!(caching.get_var("version").await.unwrap(), "0.4");
        assert_eq!(state.lock().unwrap().get_var_call_count("version"), (true, 1));

        // Reboot clears the cache
        caching.reboot().await.unwrap();

        // Next read queries underlying interface again
        assert_eq!(caching.get_var("version").await.unwrap(), "0.4");
        assert_eq!(state.lock().unwrap().get_var_call_count("version"), (true, 2));
    }

    #[fuchsia::test]
    async fn test_cache_cleared_on_reboot_fastboot() {
        let (state, interface) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var("is-userspace".to_string(), "no".to_string());
            s.set_var("max-download-size".to_string(), "0x1000".to_string());
        }

        let mut caching = CachingFastboot::new(interface);

        assert_eq!(caching.get_var("is-userspace").await.unwrap(), "no");
        assert_eq!(caching.get_var("max-download-size").await.unwrap(), "0x1000");
        assert_eq!(state.lock().unwrap().get_var_call_count("max-download-size"), (true, 1));

        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        caching.reboot_fastboot(tx).await.unwrap();
        assert_eq!(rx.recv().await, Some(RebootEvent::OnReboot));

        // Update cached-eligible var after reboot to confirm the next lookup hits inner.
        state.lock().unwrap().set_var("max-download-size".to_string(), "0x2000".to_string());
        assert_eq!(caching.get_var("is-userspace").await.unwrap(), "yes");
        assert_eq!(caching.get_var("max-download-size").await.unwrap(), "0x2000");
        assert_eq!(state.lock().unwrap().get_var_call_count("max-download-size"), (true, 2));
    }

    #[fuchsia::test]
    async fn test_caching_failure_for_immutable_var() {
        let (state, interface) = setup();
        let mut caching = CachingFastboot::new(interface);

        // Variable does not exist
        assert!(caching.get_var("max-download-size").await.is_err());
        assert_eq!(state.lock().unwrap().get_var_call_count("max-download-size"), (false, 1));

        // Second query returns cached error without calling inner interface
        assert!(caching.get_var("max-download-size").await.is_err());
        assert_eq!(state.lock().unwrap().get_var_call_count("max-download-size"), (false, 1));
    }

    #[fuchsia::test]
    async fn test_get_all_vars_over_100_variables() {
        let (state, interface) = setup();
        let num_partitions = 150;
        {
            let mut s = state.lock().unwrap();
            for i in 0..num_partitions {
                s.set_var(format!("partition-size:part_{i}"), format!("0x{i:x}"));
            }
            s.set_var("current-slot".to_string(), "a".to_string());
        }

        let mut caching = CachingFastboot::new(interface);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);

        let (res, received) = futures::join!(caching.get_all_vars(tx), async {
            let mut vars = Vec::new();
            while let Some(var) = rx.recv().await {
                vars.push(var);
            }
            vars
        });

        res.unwrap();
        assert_eq!(received.len(), num_partitions + 1);

        // Cacheable variables from get_all_vars should be served from cache without calling inner
        for i in 0..num_partitions {
            let name = format!("partition-size:part_{i}");
            assert_eq!(caching.get_var(&name).await.unwrap(), format!("0x{i:x}"));
            assert_eq!(state.lock().unwrap().get_var_call_count(&name), (true, 0));
        }

        // Uncacheable variables should still query the inner interface
        assert_eq!(caching.get_var("current-slot").await.unwrap(), "a");
        assert_eq!(state.lock().unwrap().get_var_call_count("current-slot"), (true, 1));
    }

    #[fuchsia::test]
    async fn test_caching_version_gbl_and_oem_with_timeout() {
        let (state, interface) = setup();
        state.lock().unwrap().set_var("version-gbl".to_string(), "gbl.2026".to_string());

        let mut caching = CachingFastboot::new(interface);
        assert_eq!(caching.get_var("version-gbl").await.unwrap(), "gbl.2026");
        assert_eq!(caching.get_var("version-gbl").await.unwrap(), "gbl.2026");
        assert_eq!(state.lock().unwrap().get_var_call_count("version-gbl"), (true, 1));

        caching.oem_with_timeout("gbl-sync-tasks", Duration::seconds(120)).await.unwrap();
        assert_eq!(
            state.lock().unwrap().oem_timeouts,
            vec![("oem gbl-sync-tasks".to_string(), Duration::seconds(120))]
        );
    }

    #[fuchsia::test]
    async fn test_caching_forwards_continue_boot_and_wait() {
        let (state, interface) = setup();
        let mut caching = CachingFastboot::new(interface);
        caching.continue_boot_and_wait(Duration::seconds(120)).await.unwrap();
        let state = state.lock().unwrap();
        assert_eq!(state.continue_boots, 1);
        assert_eq!(state.continue_boot_timeouts, vec![Duration::seconds(120)]);
    }
}
