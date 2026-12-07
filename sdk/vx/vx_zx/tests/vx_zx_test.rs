// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use vx_zx::{
    ObjectType, Rights, Signals, Status, StreamOptions, StreamWriteOptions, VmarFlags,
    VmarFlagsExtended, VmoChildOptions,
};

#[test]
fn status_and_object_type_roundtrips() {
    assert!(Status::ok(0).is_ok());
    let raw = Status::INVALID_ARGS.into_raw();
    assert!(raw < 0);
    assert!(Status::ok(raw) == Err(Status::INVALID_ARGS));
    assert!(Status::err_from_raw(raw) == Status::INVALID_ARGS);
    assert!(Status::try_from_raw(raw) == Some(Status::INVALID_ARGS));
    assert!(Status::try_from_raw(0).is_none());
    assert!(ObjectType::from_raw(ObjectType::CHANNEL.into_raw()) == ObjectType::CHANNEL);
}

#[test]
fn bitflags_ops_and_truncation() {
    let rw = Rights::READ | Rights::WRITE;
    assert!(rw.contains(Rights::READ));
    assert!(rw.contains(Rights::WRITE));
    assert!(!rw.contains(Rights::EXECUTE));
    assert!(rw.intersects(Rights::READ | Rights::EXECUTE));
    assert!((rw - Rights::WRITE) == Rights::READ);
    assert!((rw & Rights::WRITE) == Rights::WRITE);
    assert!((rw ^ Rights::READ) == Rights::WRITE);
    assert!(Rights::empty().is_empty());

    // Truncation masks unknown high bits; retain preserves them verbatim.
    assert!(!Rights::from_bits_truncate(u32::MAX).contains(Rights::from_bits_retain(1 << 30)));
    assert_eq!(Rights::from_bits_retain(u32::MAX).bits(), u32::MAX);
    assert_eq!(Rights::VMAR_DEFAULT.bits(), 0x0020_8003);

    let sig = Signals::CHANNEL_READABLE | Signals::CHANNEL_PEER_CLOSED;
    assert!(sig.contains(Signals::CHANNEL_READABLE));
    let vm = VmarFlags::PERM_READ
        | VmarFlags::PERM_WRITE
        | VmarFlags::MAP_RANGE
        | VmarFlags::REQUIRE_NON_RESIZABLE
        | VmarFlags::ALLOW_FAULTS
        | VmarFlags::PERM_READ_IF_XOM_UNSUPPORTED
        | VmarFlags::FAULT_BEYOND_STREAM_SIZE;
    assert!(vm.contains(VmarFlags::PERM_READ));
    assert!(vm.contains(VmarFlags::MAP_RANGE));
    assert!(
        !VmarFlags::from_bits_truncate(u32::MAX).intersects(VmarFlags::from_bits_retain(1 << 5))
    );
    assert!(
        VmarFlagsExtended::from_bits_truncate(u32::MAX)
            .contains(VmarFlagsExtended::SPECIFIC_OVERWRITE)
    );
    assert_eq!(StreamOptions::from_bits_truncate(u32::MAX).bits(), 0x7);
    assert_eq!(StreamWriteOptions::from_bits_truncate(u32::MAX).bits(), 0x1);
    let child = VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE;
    assert!(!child.is_empty());
}
