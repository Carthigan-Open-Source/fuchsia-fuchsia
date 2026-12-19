// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::task::{CurrentTask, Kernel, register_delayed_release};
use ebpf_api::btf::BtfTypes;
use starnix_lifecycle::{ObjectReleaser, ReleaserAction};
use starnix_types::ownership::{Releasable, ReleaseGuard};
use starnix_uapi::errors::Errno;
use std::sync::{Arc, Weak};

pub type BtfId = u32;

/// A validated BPF Type Format (BTF) object registered in `EbpfState`.
#[derive(Debug)]
pub struct BpfTypeFormat {
    id: BtfId,
    btf: BtfTypes,
    kernel: Weak<Kernel>,
}

impl BpfTypeFormat {
    fn new_with_id(current_task: &CurrentTask, id: BtfId, btf: BtfTypes) -> BpfTypeFormatHandle {
        Arc::new(Self { id, btf, kernel: Arc::downgrade(current_task.kernel()) }.into())
    }

    pub fn new(current_task: &CurrentTask, btf: BtfTypes) -> Result<BpfTypeFormatHandle, Errno> {
        current_task
            .kernel()
            .ebpf_state
            .allocate_and_register_btf(|id| Self::new_with_id(current_task, id, btf))
    }

    #[cfg(test)]
    pub(super) fn new_with_max_id(
        current_task: &CurrentTask,
        max_id: BtfId,
        btf: BtfTypes,
    ) -> Result<BpfTypeFormatHandle, Errno> {
        current_task.kernel().ebpf_state.allocate_and_register_btf_with_max(max_id, |id| {
            Self::new_with_id(current_task, id, btf)
        })
    }

    pub fn id(&self) -> BtfId {
        self.id
    }

    pub fn raw_data(&self) -> &[u8] {
        self.btf.raw_data()
    }
}

impl Releasable for BpfTypeFormat {
    type Context<'a> = &'a CurrentTask;

    fn release<'a>(self, _current_task: &'a CurrentTask) {
        if let Some(kernel) = self.kernel.upgrade() {
            kernel.ebpf_state.unregister_btf(self.id);
        }
    }
}

pub enum BpfTypeFormatReleaserAction {}
impl ReleaserAction<BpfTypeFormat> for BpfTypeFormatReleaserAction {
    fn release(btf: ReleaseGuard<BpfTypeFormat>) {
        register_delayed_release(btf);
    }
}
pub type BpfTypeFormatReleaser = ObjectReleaser<BpfTypeFormat, BpfTypeFormatReleaserAction>;
pub type BpfTypeFormatHandle = Arc<BpfTypeFormatReleaser>;
pub type WeakBpfTypeFormatHandle = Weak<BpfTypeFormatReleaser>;
