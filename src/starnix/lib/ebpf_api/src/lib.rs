// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod btf;
#[cfg(test)]
mod conformance;
#[cfg(target_os = "fuchsia")]
mod helpers;
#[cfg(target_os = "fuchsia")]
mod maps;
mod program_type;

#[cfg(target_os = "fuchsia")]
pub use helpers::*;
#[cfg(target_os = "fuchsia")]
pub use maps::*;
pub use program_type::*;

pub use linux_uapi::{
    __sk_buff, BPF_F_CURRENT_NETNS, BPF_TCP_CLOSE, BPF_TCP_ESTABLISHED, BPF_TCP_LISTEN,
    PACKET_BROADCAST, PACKET_FASTROUTE, PACKET_HOST, PACKET_KERNEL, PACKET_LOOPBACK,
    PACKET_MULTICAST, PACKET_OTHERHOST, PACKET_OUTGOING, PACKET_USER, bpf_sock, bpf_sock_tuple,
    uaddr, uid_t,
};
pub const BPF_MAP_TYPE_HASH: u32 = linux_uapi::bpf_map_type_BPF_MAP_TYPE_HASH;
