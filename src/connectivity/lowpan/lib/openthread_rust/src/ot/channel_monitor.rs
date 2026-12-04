// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::prelude_internal::*;

/// Methods from the [OpenThread "Channel Monitor" Module][1].
///
/// [1]: https://openthread.io/reference/group/api-channel-monitor
pub trait ChannelMonitor {
    /// Functional equivalent of
    /// [`otsys::otChannelMonitorSetEnabled`](crate::otsys::otChannelMonitorSetEnabled).
    fn channel_monitor_set_enabled(&self, enabled: bool) -> Result;

    /// Functional equivalent of
    /// [`otsys::otChannelMonitorIsEnabled`](crate::otsys::otChannelMonitorIsEnabled).
    fn channel_monitor_is_enabled(&self) -> bool;
}

impl<T: ChannelMonitor + Boxable> ChannelMonitor for ot::Box<T> {
    fn channel_monitor_set_enabled(&self, enabled: bool) -> Result {
        self.as_ref().channel_monitor_set_enabled(enabled)
    }

    fn channel_monitor_is_enabled(&self) -> bool {
        self.as_ref().channel_monitor_is_enabled()
    }
}

impl ChannelMonitor for Instance {
    fn channel_monitor_set_enabled(&self, enabled: bool) -> Result {
        // SAFETY: `self.as_ot_ptr()` points to the live `otInstance` wrapped by `self`, and
        // `Instance` is `!Sync`, so no other thread calls into OpenThread through it at the same
        // time. `otChannelMonitorSetEnabled` does not retain the pointer.
        Error::from(unsafe { otChannelMonitorSetEnabled(self.as_ot_ptr(), enabled) }).into()
    }

    fn channel_monitor_is_enabled(&self) -> bool {
        // SAFETY: `self.as_ot_ptr()` points to the live `otInstance` wrapped by `self`, and
        // `Instance` is `!Sync`, so no other thread calls into OpenThread through it at the same
        // time. `otChannelMonitorIsEnabled` only reads state and does not retain the pointer.
        unsafe { otChannelMonitorIsEnabled(self.as_ot_ptr()) }
    }
}
