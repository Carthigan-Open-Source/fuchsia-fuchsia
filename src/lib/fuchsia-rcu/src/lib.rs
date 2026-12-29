// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
extern crate self as fuchsia_rcu;

mod atomic_stack;
mod rcu_arc;
mod rcu_box;
mod rcu_byte_slice;
mod rcu_callback;
mod rcu_droppable;
mod rcu_droppable_arc;
mod rcu_option_arc;
mod rcu_option_box;
mod rcu_ptr;
mod rcu_read_scope;
mod rcu_weak;
mod read_counters;
mod state_machine;

pub use fuchsia_rcu_derive::RcuDroppable;
pub use fuchsia_rcu_traits::__private::RcuDroppable;
pub use rcu_arc::RcuArc;
pub use rcu_box::RcuBox;
pub use rcu_byte_slice::RcuByteSlice;
pub use rcu_droppable_arc::RcuDroppableArc;
pub use rcu_option_arc::RcuOptionArc;
pub use rcu_option_box::RcuOptionBox;
pub use rcu_ptr::RcuReadGuard;
pub use rcu_read_scope::RcuReadScope;
pub use rcu_weak::RcuWeak;
pub use state_machine::{
    RcuThreadRegistration, rcu_advancer_wait_for_work, rcu_advancer_wake, rcu_drop,
    rcu_run_callbacks, rcu_synchronize, register_thread, try_current_cpu,
    with_thread_block_counters,
};

pub mod subtle {
    pub use super::rcu_box::rcu_drop_box;
    pub use super::rcu_droppable_arc::{rcu_ptr_to_arc, rcu_ptr_upgrade};
    pub use super::rcu_ptr::{RcuPtr, RcuPtrRef};
}
