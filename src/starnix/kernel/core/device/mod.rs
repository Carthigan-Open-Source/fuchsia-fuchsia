// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod registry;

pub use registry::*;

pub use kobject::DeviceSubsystem;

pub mod kobject;
pub mod kobject_store;
pub mod mem;
// TODO(https://fxbug.dev/595322266): Remove once remaining callers migrate to
// `//src/starnix/kernel/service_watcher`.
#[doc(hidden)]
pub mod service_watcher;
pub mod terminal;
