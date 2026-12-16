// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use banjo_fuchsia_hardware_nand::NandOp;
use banjo_test_banjo_child::Config;
use banjo_test_banjo_parent::{Item, MAX_ITEMS, Mode};

#[test]
fn parent_and_child_banjo_rust_bindings() {
    let item = Item { id: MAX_ITEMS, mode: Mode::FAST };
    assert_eq!(item.id, 4);
    assert_eq!(item.mode, Mode::FAST);
    assert_ne!(item.mode, Mode::SAFE);

    let cfg = Config { item, timeout: 1_000 };
    assert_eq!(cfg.item, Item { id: 4, mode: Mode::FAST });
    assert_eq!(cfg.timeout, 1_000);
}

#[test]
fn in_tree_nand_banjo_rust_bindings() {
    assert_eq!(NandOp::READ.0, 0x1);
    assert_eq!(NandOp::ERASE.0, 0x3);
}
