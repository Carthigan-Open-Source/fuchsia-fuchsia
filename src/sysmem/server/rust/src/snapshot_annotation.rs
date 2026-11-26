// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Sends annotations to Feedback (`fuchsia.feedback.ComponentDataRegister`) that are attached to
//! system snapshots.

use fidl_fuchsia_feedback as ffeedback;
use fuchsia_async as fasync;

const NAMESPACE: &str = "sysmem";

/// Sends annotations to Feedback that are attached to its snapshots.
///
/// Single-threaded on sysmem's `LocalExecutor` (no cross-thread synchronization needed).
pub struct SnapshotAnnotationRegister {
    num_dma_corruptions: u64,
    client: Option<ffeedback::ComponentDataRegisterProxy>,
    scope: Option<fasync::Scope>,
}

impl Default for SnapshotAnnotationRegister {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotAnnotationRegister {
    /// Creates an unconnected `SnapshotAnnotationRegister`.
    pub fn new() -> Self {
        Self { num_dma_corruptions: 0, client: None, scope: None }
    }

    /// Opportunistically connects to `fuchsia.feedback.ComponentDataRegister` in the component's
    /// incoming namespace and flushes the current annotation state as the initial state.
    ///
    /// May be called repeatedly to replace any previously attached client. Requires an active
    /// `fuchsia_async` executor when a connection succeeds.
    pub fn connect_from_incoming(&mut self) {
        let proxy = fuchsia_component::client::connect_to_protocol::<
            ffeedback::ComponentDataRegisterMarker,
        >()
        .ok();
        self.set_client(proxy);
    }

    /// Attaches or detaches a `ComponentDataRegisterProxy` directly and immediately flushes the
    /// current state as the new client's initial state.
    ///
    /// May be called repeatedly, regardless of whether a client was already attached. If never
    /// called, or if set to `None`, no crash annotations are reported. Requires an active
    /// `fuchsia_async` executor when `client` is `Some`.
    pub fn set_client(&mut self, client: Option<ffeedback::ComponentDataRegisterProxy>) {
        self.client = client;
        self.flush();
    }

    /// Increments the reported number of DMA corruption events detected during the current boot
    /// and flushes the updated count to Feedback.
    ///
    /// Requires an active `fuchsia_async` executor when a client is attached.
    pub fn increment_num_dma_corruptions(&mut self) {
        self.num_dma_corruptions += 1;
        self.flush();
    }

    // Sends the current annotation snapshot to Feedback if a client is attached. Requires an
    // active `fuchsia_async` executor when `self.client` is `Some`.
    fn flush(&mut self) {
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let component_data = ffeedback::ComponentData {
            namespace: Some(NAMESPACE.to_string()),
            annotations: Some(vec![ffeedback::Annotation {
                key: "num-dma-corruptions".to_string(),
                value: self.num_dma_corruptions.to_string(),
            }]),
            ..Default::default()
        };
        // Initiate `client.upsert(...)` synchronously before spawning so the FIDL request is
        // written onto the channel immediately in strict FIFO call order (independent of
        // `LocalExecutor` task poll order). The returned `QueryResponseFut` is `'static`.
        let fut = client.upsert(&component_data);
        let scope =
            self.scope.get_or_insert_with(|| fasync::Scope::new_with_name("snapshot-annotations"));
        scope.spawn_local(async move {
            // Drain and ignore the `Upsert` reply.
            let _ = fut.await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;

    #[fuchsia::test]
    async fn sends_initial_and_incremented_annotations() {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<ffeedback::ComponentDataRegisterMarker>();
        let mut register = SnapshotAnnotationRegister::new();
        register.set_client(Some(proxy));

        let req = stream.next().await.unwrap().unwrap();
        match req {
            ffeedback::ComponentDataRegisterRequest::Upsert { data, responder } => {
                assert_eq!(data.namespace.as_deref(), Some("sysmem"));
                assert_eq!(
                    data.annotations,
                    Some(vec![ffeedback::Annotation {
                        key: "num-dma-corruptions".to_string(),
                        value: "0".to_string(),
                    }])
                );
                responder.send().unwrap();
            }
        }

        register.increment_num_dma_corruptions();
        let req = stream.next().await.unwrap().unwrap();
        match req {
            ffeedback::ComponentDataRegisterRequest::Upsert { data, responder } => {
                assert_eq!(
                    data.annotations,
                    Some(vec![ffeedback::Annotation {
                        key: "num-dma-corruptions".to_string(),
                        value: "1".to_string(),
                    }])
                );
                responder.send().unwrap();
            }
        }
    }
}
