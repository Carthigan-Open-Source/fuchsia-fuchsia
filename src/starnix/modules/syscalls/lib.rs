// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "512"]

pub mod access;
pub mod aio;
pub mod dir;
pub mod epoll;
pub mod eventfd;
pub mod fd;
pub mod file;
pub mod io;
pub mod misc;
pub mod mm;
pub mod mount;
pub mod open;
pub mod pidfd;
pub mod poll;
pub mod reboot;
pub mod sched;
pub mod signals;
pub mod splice;
pub mod stat;
pub mod sync;
pub mod task;
pub mod time;
pub mod xattr;
