// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl::endpoints::Proxy;
use fidl_fuchsia_hardware_audio::DaiProxy;
use fuchsia_inspect as inspect;
use fuchsia_inspect_derive::AttachError;
use fuchsia_sync::Mutex;
use futures::FutureExt;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

const CONNECTED_LAZY_VALUES_NAME: &str = "connection_status";

#[derive(Default)]
struct DigitalAudioInterfaceInspectInner {
    node: inspect::Node,
    proxy: Option<DaiProxy>,
}

impl DigitalAudioInterfaceInspectInner {
    fn is_connected(&self) -> bool {
        self.proxy.as_ref().is_some_and(|proxy| !proxy.is_closed())
    }
}

/// Inspect state for a [`crate::DigitalAudioInterface`].
///
/// Holds the attached `inspect::Node` and `DaiProxy` behind an `Arc<Mutex<...>>`.
/// The lazy inspect callback only keeps a `Weak` reference so dropping the interface drops its
/// underlying FIDL proxy immediately.
#[derive(Clone, Default)]
pub(crate) struct DigitalAudioInterfaceInspect {
    inner: Arc<Mutex<DigitalAudioInterfaceInspectInner>>,
}

impl fmt::Debug for DigitalAudioInterfaceInspect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let connected = self.inner.lock().is_connected();
        f.debug_struct("DigitalAudioInterfaceInspect").field("connected", &connected).finish()
    }
}

impl DigitalAudioInterfaceInspect {
    /// Updates the proxy queried lazily for the `connected` inspect property.
    pub(crate) fn set_proxy(&self, proxy: DaiProxy) {
        let old = self.inner.lock().proxy.replace(proxy);
        drop(old);
    }

    /// Attaches the DAI driver inspect node (`path` and lazy `connected`) under `parent[name]`.
    pub(crate) fn attach(
        &self,
        path: &Path,
        parent: &inspect::Node,
        name: impl AsRef<str>,
    ) -> Result<(), AttachError> {
        let node = parent.create_child(name.as_ref());
        node.record_string("path", path.to_string_lossy());
        let weak = Arc::downgrade(&self.inner);
        node.record_lazy_values(CONNECTED_LAZY_VALUES_NAME, move || {
            let connected = weak.upgrade().is_some_and(|inner| inner.lock().is_connected());
            async move {
                let inspector = inspect::Inspector::default();
                inspector.root().record_bool("connected", connected);
                Ok(inspector)
            }
            .boxed()
        });
        let old = std::mem::replace(&mut self.inner.lock().node, node);
        drop(old);
        Ok(())
    }
}
