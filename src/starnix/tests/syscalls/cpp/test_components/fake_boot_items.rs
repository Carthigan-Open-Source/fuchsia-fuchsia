// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fake `fuchsia.boot.Items` provider serving a precompiled devicetree blob and bootloader files
//! for Starnix syscall tests.

use anyhow::Error;
use fidl_fuchsia_boot as fboot;
use fuchsia_component::server::ServiceFs;
use futures::{StreamExt as _, TryStreamExt as _};

const TEST_DTB_PATH: &str = "/pkg/data/test_devicetree.dtb";

const BOOTLOADER_FILES: &[(&str, &[u8])] = &[
    ("devicetree/chosen/plat", b"product\0stage\0security-secret\0"),
    ("devicetree/chosen/plat/product", &[0x80]),
    ("devicetree/chosen/plat/stage", &[0, 0, 0, 7]),
    ("devicetree/chosen/plat/security-secret", b"hidden"),
];

fn create_vmo(bytes: &[u8]) -> (zx::Vmo, u32) {
    let len = bytes.len() as u32;
    let vmo = zx::Vmo::create(bytes.len() as u64).expect("failed to create VMO");
    vmo.write(bytes, 0).expect("failed to write VMO");
    vmo.set_content_size(&(bytes.len() as u64)).expect("failed to set VMO content size");
    (vmo, len)
}

#[fuchsia::main]
async fn main() -> Result<(), Error> {
    let dtb_bytes = std::fs::read(TEST_DTB_PATH)?;

    let mut service_fs = ServiceFs::new_local();
    service_fs.dir("svc").add_fidl_service(|stream: fboot::ItemsRequestStream| stream);
    service_fs.take_and_serve_directory_handle()?;

    let devicetree_type: u32 = zbi::Type::DEVICETREE.into();
    let dtb_bytes = dtb_bytes.as_slice();
    service_fs
        .for_each_concurrent(None, |stream: fboot::ItemsRequestStream| async move {
            let _ = stream
                .try_for_each(|request| async move {
                    match request {
                        fboot::ItemsRequest::Get { type_, extra: _, responder } => {
                            if type_ == devicetree_type {
                                let (vmo, len) = create_vmo(dtb_bytes);
                                responder.send(Some(vmo), len)?;
                            } else {
                                responder.send(None, 0)?;
                            }
                        }
                        fboot::ItemsRequest::Get2 { type_, extra: _, responder } => {
                            if type_ == devicetree_type {
                                let (vmo, length) = create_vmo(dtb_bytes);
                                responder.send(Ok(vec![fboot::RetrievedItems {
                                    payload: vmo,
                                    length,
                                    extra: 0,
                                }]))?;
                            } else {
                                responder.send(Ok(vec![]))?;
                            }
                        }
                        fboot::ItemsRequest::GetBootloaderFile { filename, responder } => {
                            let vmo = BOOTLOADER_FILES
                                .iter()
                                .find(|(name, _)| *name == filename)
                                .map(|(_, bytes)| create_vmo(bytes).0);
                            responder.send(vmo)?;
                        }
                    }
                    Ok(())
                })
                .await;
        })
        .await;

    Ok(())
}
