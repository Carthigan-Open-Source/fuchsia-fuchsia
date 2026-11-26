// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Logging, unique-name generation, and diagnostic indentation utilities.

use std::fmt;
use std::panic::Location;
use std::sync::atomic::{AtomicU64, Ordering};

static NAME_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates a unique name by concatenating `prefix` and a monotonically increasing 64-bit number.
pub fn create_unique_name(prefix: &str) -> String {
    let new_value = NAME_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}{new_value}")
}

/// Callback used by functions that would otherwise spam the log in unit tests.
pub type ComplainFn<'a> = &'a mut dyn FnMut(&'static Location<'static>, log::Level, &str);

/// Discards complaints silently (for stress tests where expected failures are counted instead).
#[cfg(test)]
pub fn mute_complain(_location: &'static Location<'static>, _level: log::Level, _message: &str) {}

/// Lightweight `Copy` value tracking diagnostic log indentation level (2 spaces per nesting
/// level). Passing `indent.nested(1)` down recursive calls automatically restores the caller's
/// indentation level without mutable borrows or RAII guards.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct IndentTracker {
    indent_level: usize,
}

impl IndentTracker {
    /// Number of spaces per indentation level.
    pub const INDENT_SPACES: usize = 2;

    /// Creates a new `IndentTracker` at `indent_level`.
    pub const fn new(indent_level: usize) -> Self {
        Self { indent_level }
    }

    /// Returns a child `IndentTracker` nested by `levels` additional indentation levels.
    pub const fn nested(self, levels: usize) -> Self {
        Self { indent_level: self.indent_level + levels }
    }
}

impl fmt::Display for IndentTracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for _ in 0..(Self::INDENT_SPACES * self.indent_level) {
            f.write_str(" ")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn unique_name_is_monotonic() {
        let a = create_unique_name("test-");
        let b = create_unique_name("test-");
        assert_ne!(a, b);
        assert!(a.starts_with("test-"));
        assert!(b.starts_with("test-"));
    }

    #[fuchsia::test]
    fn indent_tracker_spaces() {
        let root = IndentTracker::new(0);
        assert_eq!(format!("{root}"), "");
        let nested = root.nested(2);
        assert_eq!(format!("{nested}"), "    ");
        // Original tracker is unchanged.
        assert_eq!(format!("{root}"), "");
    }
}
