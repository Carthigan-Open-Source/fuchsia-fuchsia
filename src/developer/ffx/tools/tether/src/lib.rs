// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `ffx tether` - Dual-stack reverse tethering over FDomain.
//!
//! This crate currently provides the L3 frame transport abstraction
//! ([`transport::FrameTransport`]) and its pipelined `fuchsia.net.tun` FDomain
//! implementation ([`transport::TunFidlTransport`]). Subsequent layers build a
//! host-side `netstack3-core` stack, egress policy firewall, DNS/TCP/UDP
//! proxies, and the `ffx` subtool entrypoint on top of this transport.

#![recursion_limit = "512"]

pub mod args;
pub mod egress_policy;
pub mod host_netstack;
pub mod target_setup;
pub mod transport;
