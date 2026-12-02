// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::sync::atomic::{AtomicI64, Ordering};

use vx_async::{Status, Timer, sleep_until};

static LAST_DEADLINE: AtomicI64 = AtomicI64::new(0);

#[unsafe(no_mangle)]
pub extern "C" fn __vx_sleep_until(deadline: i64) -> i32 {
    LAST_DEADLINE.store(deadline, Ordering::SeqCst);
    if deadline < 0 { Status::CANCELED.into_raw() } else { 0 }
}

#[test]
fn timer_state_machine_and_sleep_hook() {
    let mut t = Timer::default();
    assert!(!t.is_armed());
    assert_eq!(t.deadline(), None);
    assert!(t.wait() == Err(Status::BAD_STATE));
    assert!(t.wait_once() == Err(Status::BAD_STATE));

    t.reset(42_000);
    assert!(t.is_armed());
    assert_eq!(t.deadline(), Some(42_000));
    assert!(t.wait().is_ok());
    assert_eq!(LAST_DEADLINE.load(Ordering::SeqCst), 42_000);
    assert!(t.is_armed());

    assert!(t.wait_once().is_ok());
    assert!(!t.is_armed());
    assert_eq!(t.deadline(), None);

    let armed = Timer::at(-1);
    assert!(armed.wait() == Err(Status::CANCELED));
    assert!(sleep_until(99).is_ok());
    assert_eq!(LAST_DEADLINE.load(Ordering::SeqCst), 99);
}
