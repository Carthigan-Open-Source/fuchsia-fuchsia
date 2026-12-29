// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! IPsec.
//!
//! Netstack3 implements route-based IPsec: packets routed to an IPsec device
//! are protected by IPsec, and packets decapsulated by IPsec are received on an
//! IPsec device.

pub(crate) mod api;
pub(crate) mod sa;
