// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// A platform-agnostic sink for hierarchical diagnostics.
///
/// Diagnostics are organized as nested scopes, each holding named properties and byte streams.
/// A child scope or property stays recorded until the returned value is dropped, while values
/// passed to the `record_*` methods live as long as the scope itself. The default value is a
/// detached scope that records nothing.
// TODO(https://fxbug.dev/594839655): Move Diagnostics into a shared platform-agnostic crate.
pub trait Diagnostics: Default + Send + Sync + 'static {
    type Uint: UintProperty;
    type Str: StringProperty;
    type DataStream: DataStream;

    fn create_child(&self, name: &str) -> Self;
    fn create_uint(&self, name: &str, value: u64) -> Self::Uint;
    fn create_string(&self, name: &str, value: &str) -> Self::Str;
    fn record_uint(&self, name: &str, value: u64);
    fn record_string(&self, name: &str, value: &str);

    /// Creates a started byte stream that tracks throughput and time-series stats.
    fn create_data_stream(&self, name: &str) -> Self::DataStream;

    /// Returns `prefix` followed by a process-unique suffix.
    fn unique_name(prefix: &str) -> String;
}

/// An unsigned integer property owned by a [`Diagnostics`] scope.
pub trait UintProperty: Send + Sync + 'static {
    fn set(&self, value: u64);
}

/// A string property owned by a [`Diagnostics`] scope.
pub trait StringProperty: Send + Sync + 'static {
    fn set(&self, value: &str);
}

/// A stream of transferred bytes owned by a [`Diagnostics`] scope.
pub trait DataStream: Send + 'static {
    fn record_transferred(&mut self, bytes: usize);
}
