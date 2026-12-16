// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verifies that `net_types` identifiers are wired up to the process-global
//! redactor.
//!
//! This lives in its own test binary because installing a global redactor
//! affects every `Redactable` value formatted in the process for the rest of
//! its lifetime.

use net_types::ethernet::Mac;
use net_types::ip::Ipv6Addr;

#[test]
fn display_and_debug_follow_global_redactor() {
    let mac = Mac::new([0x00, 0x1a, 0xaa, 0x12, 0x34, 0x56]);
    let ipv6 = Ipv6Addr::new([0xfe80, 0, 0, 0, 0x021a, 0xaaff, 0xfe12, 0x3456]);

    // Before any redactor is installed the raw addresses are printed.
    assert_eq!(format!("{mac}"), "00:1a:aa:12:34:56");
    assert_eq!(format!("{mac:?}"), "00:1a:aa:12:34:56");
    assert_eq!(format!("{ipv6}"), "fe80::21a:aaff:fe12:3456");
    assert_eq!(format!("{ipv6:?}"), "fe80::21a:aaff:fe12:3456");

    // After redaction is enabled, both `{}` and `{:?}` are redacted (prefixes
    // preserved, remaining octets obscured), rendered in the same shape plus
    // the shared marker.
    redactor::set_masking_redactor();
    assert_eq!(format!("{mac}"), "00:1a:aa:00:00:00*");
    assert_eq!(format!("{mac:?}"), "00:1a:aa:00:00:00*");
    assert_eq!(format!("{ipv6}"), "fe80::*");
    assert_eq!(format!("{ipv6:?}"), "fe80::*");
}
