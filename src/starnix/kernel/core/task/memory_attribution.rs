// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_rcu::RcuDroppable;
use starnix_uapi::pid_t;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, RcuDroppable)]
pub enum MemoryAttributionLifecycleEventType {
    Creation,
    NameChange,
    Destruction,
}

#[derive(Debug, RcuDroppable)]
pub struct MemoryAttributionLifecycleEvent {
    pid: pid_t,
    event_type: MemoryAttributionLifecycleEventType,
}

impl MemoryAttributionLifecycleEvent {
    pub fn creation(pid: pid_t) -> Self {
        MemoryAttributionLifecycleEvent {
            pid,
            event_type: MemoryAttributionLifecycleEventType::Creation,
        }
    }

    pub fn name_change(pid: pid_t) -> Self {
        MemoryAttributionLifecycleEvent {
            pid,
            event_type: MemoryAttributionLifecycleEventType::NameChange,
        }
    }

    pub fn destruction(pid: pid_t) -> Self {
        MemoryAttributionLifecycleEvent {
            pid,
            event_type: MemoryAttributionLifecycleEventType::Destruction,
        }
    }

    pub fn pid(&self) -> pid_t {
        self.pid
    }

    pub fn event_type(&self) -> MemoryAttributionLifecycleEventType {
        self.event_type
    }
}
