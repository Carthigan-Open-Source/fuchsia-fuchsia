// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! USB CDC-NCM 1.0 protocol wire types, control request definitions, and descriptor builders.

mod descriptors;
mod protocol;

pub use self::descriptors::{
    DescriptorBuilder, MAX_ETHERNET_FRAME_SIZE, MIN_ETHERNET_FRAME_SIZE, USB_INTR_MAX_PACKET_SIZE,
    bulk_endpoint_config, int_endpoint_config,
};
pub use self::protocol::{
    CdcRequest, DEFAULT_NTB_MAX_SIZE, MIN_NTB_INPUT_SIZE, NCM_SPEED, NTB_FORMAT_16,
    NcmNtbInputSize, NcmParameters, NetworkConnectionState, USB_TYPE_CLASS_INTERFACE_IN,
    USB_TYPE_CLASS_INTERFACE_OUT, UsbCdcNotification, UsbCdcSpeedChangeNotification,
};
