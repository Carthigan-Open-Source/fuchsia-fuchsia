// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::CapabilityBound;
#[cfg(target_os = "fuchsia")]
use fuchsia_sync::Mutex;
#[cfg(target_os = "fuchsia")]
use std::sync::Arc;

/// A capability that wraps a single Zircon handle.
#[cfg(target_os = "fuchsia")]
#[derive(Debug)]
pub struct Handle(Mutex<Option<zx::NullableHandle>>);

#[cfg(not(target_os = "fuchsia"))]
#[derive(Debug)]
pub struct Handle;

#[cfg(target_os = "fuchsia")]
impl Handle {
    /// Creates a new [Handle] containing a Zircon `handle`.
    pub fn new(handle: zx::NullableHandle) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Some(handle))))
    }

    /// Gets a duplicate of the inner handle. Returns None if the handle has been taken or the
    /// duplicate operation fails.
    pub fn duplicate(&self) -> Option<zx::NullableHandle> {
        self.0.lock().as_ref().and_then(|h| h.duplicate_handle(zx::Rights::SAME_RIGHTS).ok())
    }

    /// Removes the inner handle and returns it.
    pub fn take(&self) -> Option<zx::NullableHandle> {
        self.0.lock().take()
    }
}

impl CapabilityBound for Handle {
    fn debug_typename() -> &'static str {
        "Handle"
    }
}

#[cfg(target_os = "fuchsia")]
impl Handle {
    pub fn try_clone(&self) -> Result<Arc<Self>, ()> {
        self.duplicate().map(Self::new).ok_or(())
    }
}

#[cfg(target_os = "fuchsia")]
#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;

    /// Tests that a Handle can be cloned by duplicating the handle.
    #[fuchsia::test]
    async fn try_clone() {
        let event = zx::Event::create();
        let expected_koid = event.koid().unwrap();

        let handle = Handle::new(event.into_handle());
        let handle = handle.duplicate().unwrap();

        let got_koid = handle.koid().unwrap();
        assert_eq!(got_koid, expected_koid);

        let (ch, _) = zx::Channel::create();
        let handle = Handle::new(ch.into_handle());
        assert_matches!(handle.try_clone(), Err(()));
    }
}
