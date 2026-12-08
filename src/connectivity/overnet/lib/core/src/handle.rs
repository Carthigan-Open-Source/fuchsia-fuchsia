// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Unified handle abstraction for Overnet.

#[cfg(target_os = "fuchsia")]
pub use fuchsia_async::{Channel as AsyncChannel, OnSignalsRef, Socket as AsyncSocket};
#[cfg(target_os = "fuchsia")]
pub async fn shut_down_handles() {}
#[cfg(target_os = "fuchsia")]
pub use zx::{
    AsHandleRef, Channel, EventPair, Handle, HandleDisposition, HandleInfo, HandleOp, HandleRef,
    Koid, MessageBuf, MessageBufEtc, NullableHandle, ObjectType, Peered, Rights, Signals, Socket,
    SocketOpts, Status,
};

#[cfg(not(target_os = "fuchsia"))]
pub use fdomain_container::emulated_handle::channel::Channel as AsyncChannel;
#[cfg(not(target_os = "fuchsia"))]
pub use fdomain_container::emulated_handle::on_signals::OnSignalsRef;
#[cfg(not(target_os = "fuchsia"))]
pub use fdomain_container::emulated_handle::socket::Socket as AsyncSocket;
#[cfg(not(target_os = "fuchsia"))]
pub use fdomain_container::emulated_handle::{
    AsHandleRef, Channel, EmulatedHandleRef, EventPair, Handle, HandleDisposition, HandleInfo,
    HandleOp, HandleRef, Koid, MessageBuf, MessageBufEtc, NullableHandle, ObjectType, Peered,
    Rights, Signals, Socket, SocketOpts, shut_down_handles,
};
#[cfg(not(target_os = "fuchsia"))]
pub use zx::Status;
