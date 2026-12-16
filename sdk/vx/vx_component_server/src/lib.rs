// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-4 `#![no_std]` outgoing component directory and service routing crate
//! (`//sdk/vx/vx_component_server`), mirroring
//! `//src/lib/fuchsia-component/server`.
#![cfg_attr(not(test), no_std)]

mod outgoing;
mod service_dir;
mod service_fs;
mod service_fs_core;
mod session;
mod trampolines;

pub use outgoing::{
    DEFAULT_DIR_MSG_BUF_CAP, OutgoingDir, OutgoingOpen, OutgoingOpenEvent, read_outgoing_open_into,
    take_outgoing_dir,
};
pub use service_dir::{
    DEFAULT_SERVICE_RIGHTS, DirectoryCtx, ServiceEntry, accept_channel, install_opened_channel,
    match_service_path,
};
pub use service_fs::{ServiceFs, ServiceReactor};
pub use service_fs_core::{
    MAX_STATEFUL_SERVICES, ServiceFsCore, count_child_slots, register_child_slot,
    register_child_slot_capped,
};
pub use session::{PerConnectionSession, SessionPool, SessionPoolCore, session_slot_ptr};
pub use vx_async::{CHANNEL_WAIT_SIGNALS, Executor, PacketAction, PacketReceiverFn, ReceiverSlot};
pub use vx_zx::Status;
