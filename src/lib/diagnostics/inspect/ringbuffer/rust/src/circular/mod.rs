// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod circular_slice;
mod circular_slice_mut;

pub use circular_slice::CircularSlice;
#[cfg(test)]
pub(crate) use circular_slice_mut::CircularSliceMut;

/// Advances `offset` by `step` bytes modulo `capacity` using checked arithmetic.
///
/// Returns `(new_offset, wrapped)`, where `wrapped` is `true` if and only if
/// `offset + step >= capacity` (including landing directly on `0` or advancing by `capacity`).
/// This preserves `wraparounds * capacity + offset == total_bytes_written` (modulo
/// `2^32 * capacity` when `wraparounds` wraps at `u32::MAX`) for every `0 <= step <= capacity`.
///
/// Returns `None` if `offset >= capacity` (which also covers `capacity == 0`), `step > capacity`,
/// or checked arithmetic overflows.
#[inline]
pub(crate) fn advance_offset(offset: u32, step: u32, capacity: u32) -> Option<(u32, bool)> {
    if offset >= capacity || step > capacity {
        return None;
    }
    let tail = capacity.checked_sub(offset)?;
    if step < tail {
        Some((offset.checked_add(step)?, false))
    } else {
        Some((step.checked_sub(tail)?, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn advance_offset_without_wraparound() {
        assert_eq!(advance_offset(0, 0, 8), Some((0, false)));
        assert_eq!(advance_offset(7, 0, 8), Some((7, false)));
        assert_eq!(advance_offset(2, 5, 8), Some((7, false)));
    }

    #[fuchsia::test]
    fn advance_offset_wraparound() {
        // Landing strictly on `capacity` wraps to 0 and counts as a wraparound.
        assert_eq!(advance_offset(5, 3, 8), Some((0, true)));
        // Advancing across the end boundary.
        assert_eq!(advance_offset(6, 5, 8), Some((3, true)));
        // Advancing by full capacity wraps back to the same offset.
        assert_eq!(advance_offset(0, 8, 8), Some((0, true)));
        assert_eq!(advance_offset(3, 8, 8), Some((3, true)));
        // Single-byte capacity.
        assert_eq!(advance_offset(0, 1, 1), Some((0, true)));
    }

    #[fuchsia::test]
    fn advance_offset_rejects_invalid_inputs() {
        assert_eq!(advance_offset(0, 0, 0), None);
        assert_eq!(advance_offset(8, 0, 8), None);
        assert_eq!(advance_offset(9, 1, 8), None);
        assert_eq!(advance_offset(0, 9, 8), None);
    }

    #[fuchsia::test]
    fn advance_offset_near_u32_max_no_overflow() {
        // Values near u32::MAX must not overflow (unlike `(offset + step) % capacity`).
        assert_eq!(advance_offset(u32::MAX - 1, 0, u32::MAX), Some((u32::MAX - 1, false)));
        assert_eq!(advance_offset(u32::MAX - 2, 1, u32::MAX), Some((u32::MAX - 1, false)));
        assert_eq!(advance_offset(u32::MAX - 1, 1, u32::MAX), Some((0, true)));
        assert_eq!(advance_offset(u32::MAX - 1, 5, u32::MAX), Some((4, true)));
        assert_eq!(advance_offset(u32::MAX - 1, u32::MAX, u32::MAX), Some((u32::MAX - 1, true)));
        assert_eq!(advance_offset(0, u32::MAX, u32::MAX), Some((0, true)));
    }
}
