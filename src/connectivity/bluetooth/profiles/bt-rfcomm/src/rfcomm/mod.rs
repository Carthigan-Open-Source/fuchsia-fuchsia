// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// A generic diagnostics interface used by the RFCOMM Inspect types.
pub(crate) mod diagnostics;

/// Structures to support inspection.
mod inspect;

/// The RFCOMM server that manages connections.
mod server;

/// The RFCOMM Session that multiplexes connections over a single L2CAP channel.
mod session;

/// A generic packet channel interface used by the RFCOMM implementation.
pub(crate) mod transport;

/// RFCOMM-specific types.
mod types;

/// Common helpers used in unit tests.
#[cfg(test)]
pub(crate) mod test_util;

pub use crate::rfcomm::server::{InboundChannelFn, RfcommServer};
pub use crate::rfcomm::session::OutboundChannelFn;
pub use crate::rfcomm::types::{Error, SecurityRequirements};
