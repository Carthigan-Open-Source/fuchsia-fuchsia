// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host Controller Interface layer for the Sapphire Bluetooth stack.
//!
//! [`hci::HciResources`] holds the shared state between the host and a Bluetooth controller over
//! a split [`transport::HciTx`] and [`transport::HciRx`] transport. Calling
//! [`hci::HciResources::split`] produces an [`hci::HciRunner`] that drives controller I/O and an
//! [`hci::HciHandle`] carrying an [`hci::CommandClient`] for sending commands and an
//! [`hci::EventClient`] for subscribing to [`events`].
//!
//! Inbound events use shared, read-only [`sapphire_buffer::Buffer`] views, while outbound
//! commands and inbound data frames use exclusive [`sapphire_buffer::BufferMut`] views. Both
//! buffer view types are `!Send` and `!Sync` for single-threaded execution, and the crate is
//! `#![no_std]` with no heap allocation.
//!
//! # Examples
//!
//! Constructing and splitting [`hci::HciResources`]:
//!
//! ```
//! use sapphire_async::broadcast::BroadcastCfg;
//! use sapphire_async::rpc::RpcCfg;
//! use sapphire_collections::storage::ArrayStorage;
//! use sapphire_hci::hci::{HciCfg, HciHandle, HciResources};
//! use sapphire_hci::transport::{HciRx, HciTx, IncomingHciPacket, TransportError};
//! use sapphire_sync::mutex::raw::SingleThreadMutex;
//!
//! struct BcCfg;
//! impl BroadcastCfg for BcCfg {
//!     type Buffer = ArrayStorage<4>;
//!     type SubscriptionStore = ArrayStorage<2>;
//!     type Mtx = SingleThreadMutex;
//! }
//!
//! struct CmdRpcCfg;
//! impl RpcCfg for CmdRpcCfg {
//!     type Mtx = SingleThreadMutex;
//!     type Chan = ArrayStorage<2>;
//! }
//!
//! #[derive(Clone)]
//! struct DummyTx;
//! impl HciTx for DummyTx {
//!     async fn send_packet(&mut self, _packet: impl AsRef<[u8]>) -> Result<(), TransportError> {
//!         Ok(())
//!     }
//! }
//!
//! struct DummyRx;
//! impl<'buf> HciRx<'buf> for DummyRx {
//!     async fn next_packet(&mut self) -> Result<IncomingHciPacket<'buf>, TransportError> {
//!         core::future::pending().await
//!     }
//! }
//!
//! struct Cfg;
//! impl<'buf> HciCfg<'buf> for Cfg {
//!     type EventBroadcastCfg = BcCfg;
//!     type HciTx = DummyTx;
//!     type HciRx = DummyRx;
//!     type CommandRpcCfg = CmdRpcCfg;
//! }
//!
//! let mut resources = HciResources::<Cfg>::new();
//! let (_runner, HciHandle { commands: _commands, events: _events }) = resources.split();
//! ```

#![no_std]
#![allow(unused_crate_dependencies)]

#[cfg(test)]
extern crate std;

pub mod command;
pub mod events;
pub mod hci;
pub mod transport;

#[cfg(test)]
mod testing;
