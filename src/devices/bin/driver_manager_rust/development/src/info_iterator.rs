// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_driver_development as fdd;
use fidl_fuchsia_driver_framework as fdf;
use futures::prelude::*;

pub(crate) struct DeviceInfoIterator {
    infos: std::vec::IntoIter<fdd::NodeInfo>,
}

impl DeviceInfoIterator {
    pub(crate) fn new(list: Vec<fdd::NodeInfo>) -> Self {
        Self { infos: list.into_iter() }
    }

    pub(crate) async fn serve(
        mut self,
        mut stream: fdd::NodeInfoIteratorRequestStream,
    ) -> Result<(), fidl::Error> {
        const MAX_ENTRIES: usize = 7;
        while let Some(request) = stream.try_next().await? {
            match request {
                fdd::NodeInfoIteratorRequest::GetNext { responder } => {
                    let chunk: Vec<fdd::NodeInfo> = self.infos.by_ref().take(MAX_ENTRIES).collect();
                    responder.send(&chunk)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct CompositeInfoIterator {
    infos: std::vec::IntoIter<fdd::CompositeNodeInfo>,
}

impl CompositeInfoIterator {
    pub(crate) fn new(list: Vec<fdd::CompositeNodeInfo>) -> Self {
        Self { infos: list.into_iter() }
    }

    pub(crate) async fn serve(
        mut self,
        mut stream: fdd::CompositeInfoIteratorRequestStream,
    ) -> Result<(), fidl::Error> {
        const MAX_ENTRIES: usize = 7;
        while let Some(request) = stream.try_next().await? {
            match request {
                fdd::CompositeInfoIteratorRequest::GetNext { responder } => {
                    let chunk: Vec<fdd::CompositeNodeInfo> =
                        self.infos.by_ref().take(MAX_ENTRIES).collect();
                    responder.send(&chunk)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct CompositeNodeSpecIterator {
    infos: std::vec::IntoIter<fdf::CompositeInfo>,
}

impl CompositeNodeSpecIterator {
    pub(crate) fn new(list: Vec<fdf::CompositeInfo>) -> Self {
        Self { infos: list.into_iter() }
    }

    pub(crate) async fn serve(
        mut self,
        mut stream: fdd::CompositeNodeSpecIteratorRequestStream,
    ) -> Result<(), fidl::Error> {
        const MAX_ENTRIES: usize = 7;
        while let Some(request) = stream.try_next().await? {
            match request {
                fdd::CompositeNodeSpecIteratorRequest::GetNext { responder } => {
                    let chunk: Vec<fdf::CompositeInfo> =
                        self.infos.by_ref().take(MAX_ENTRIES).collect();
                    responder.send(&chunk)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) struct DriverHostInfoIterator {
    infos: std::vec::IntoIter<fdd::DriverHostInfo>,
}

impl DriverHostInfoIterator {
    pub(crate) fn new(infos: Vec<fdd::DriverHostInfo>) -> Self {
        Self { infos: infos.into_iter() }
    }

    pub(crate) async fn serve(
        mut self,
        mut stream: fdd::DriverHostInfoIteratorRequestStream,
    ) -> Result<(), fidl::Error> {
        const MAX_DRIVER_HOST_ENTRIES: usize = 4;
        while let Some(request) = stream.try_next().await? {
            match request {
                fdd::DriverHostInfoIteratorRequest::GetNext { responder } => {
                    let next_infos: Vec<fdd::DriverHostInfo> =
                        self.infos.by_ref().take(MAX_DRIVER_HOST_ENTRIES).collect();
                    responder.send(&next_infos)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuchsia_async as fasync;

    #[fuchsia::test]
    async fn test_composite_node_spec_iterator_pagination() {
        const NUM_SPECS: usize = 10;
        let specs: Vec<fdf::CompositeInfo> = (0..NUM_SPECS)
            .map(|i| fdf::CompositeInfo {
                spec: Some(fdf::CompositeNodeSpec {
                    name: Some(format!("spec-{}", i)),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect();

        let (proxy, stream) =
            fidl::endpoints::create_proxy_and_stream::<fdd::CompositeNodeSpecIteratorMarker>();
        let iterator = CompositeNodeSpecIterator::new(specs);
        let _server_task = fasync::Task::local(async move {
            iterator.serve(stream).await.unwrap();
        });

        let batch1 = proxy.get_next().await.unwrap();
        assert_eq!(batch1.len(), 7);
        let batch2 = proxy.get_next().await.unwrap();
        assert_eq!(batch2.len(), 3);
        let batch3 = proxy.get_next().await.unwrap();
        assert!(batch3.is_empty());

        assert_eq!(
            batch1
                .into_iter()
                .chain(batch2)
                .filter_map(|info| info.spec.and_then(|s| s.name))
                .count(),
            NUM_SPECS
        );
    }
}
