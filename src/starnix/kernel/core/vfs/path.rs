// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub use starnix_types::string::{FsStr, FsString};

pub const SEPARATOR: u8 = b'/';

// Helper that can be used to build paths backwards, from the tail to head.
pub struct PathBuilder {
    // The path is kept in `data[pos..]`.
    data: FsString,
    pos: usize,
}

impl PathBuilder {
    // Most paths built by this type (e.g. for /proc/<pid>/maps, readlink of /proc/<pid>/fd/* and
    // /proc/<pid>/exe, getcwd, and mountinfo) fit in 128 bytes. Most callers drop the built path
    // right away, so a larger initial buffer avoids repeated reallocations while retaining
    // negligible extra memory.
    const INITIAL_CAPACITY: usize = 128;

    pub fn new() -> Self {
        Self { data: Default::default(), pos: 0 }
    }

    pub fn prepend_element(&mut self, element: &FsStr) {
        self.ensure_capacity(element.len() + 1);
        let old_pos = self.pos;
        self.pos -= element.len() + 1;
        self.data[self.pos + 1..old_pos].copy_from_slice(element);
        self.data[self.pos] = b'/';
    }

    /// Build the absolute path string.
    pub fn build_absolute(mut self) -> FsString {
        if self.pos == self.data.len() {
            return "/".into();
        }
        self.data.drain(..self.pos);
        self.data
    }

    /// Build the relative path string.
    pub fn build_relative(self) -> FsString {
        let mut absolute = self.build_absolute();
        // Remove the prefix slash.
        absolute.remove(0);
        absolute
    }

    fn ensure_capacity(&mut self, capacity_needed: usize) {
        if capacity_needed > self.pos {
            let current_size = self.data.len();
            let len = current_size - self.pos;
            let min_size = len + capacity_needed;
            let mut new_size = std::cmp::max(current_size * 2, Self::INITIAL_CAPACITY);
            while new_size < min_size {
                new_size *= 2;
            }
            self.data.reserve(new_size - current_size);
            self.data.resize(new_size - len, 0);
            self.data.extend_from_within(self.pos..(self.pos + len));
            self.pos = new_size - len;
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[::fuchsia::test]
    fn test_path_builder() {
        let p = PathBuilder::new();
        assert_eq!(p.build_absolute(), "/");

        let p = PathBuilder::new();
        assert_eq!(p.build_relative(), "");

        let mut p = PathBuilder::new();
        p.prepend_element("foo".into());
        assert_eq!(p.build_absolute(), "/foo");

        let mut p = PathBuilder::new();
        p.prepend_element("foo".into());
        assert_eq!(p.build_relative(), "foo");

        let mut p = PathBuilder::new();
        p.prepend_element("foo".into());
        p.prepend_element("bar".into());
        assert_eq!(p.build_absolute(), "/bar/foo");

        let mut p = PathBuilder::new();
        p.prepend_element("foo".into());
        p.prepend_element("1234567890123456789012345678901234567890".into());
        p.prepend_element("bar".into());
        assert_eq!(p.build_absolute(), "/bar/1234567890123456789012345678901234567890/foo");
    }

    /// Prepends elements with the given lengths and returns the builder along with the expected
    /// absolute path.
    fn build(element_lens: &[usize]) -> (PathBuilder, FsString) {
        let mut builder = PathBuilder::new();
        let mut elements = Vec::with_capacity(element_lens.len());
        for (i, &len) in element_lens.iter().enumerate() {
            let element: FsString = vec![b'a' + (i % 26) as u8; len].into();
            builder.prepend_element(element.as_ref());
            elements.push(element);
        }
        let mut expected = FsString::default();
        for element in elements.iter().rev() {
            expected.extend_from_slice(b"/");
            expected.extend_from_slice(element.as_ref());
        }
        (builder, expected)
    }

    #[::fuchsia::test]
    fn test_path_builder_capacity() {
        const C: usize = PathBuilder::INITIAL_CAPACITY;
        // Element lengths in prepend order and the expected buffer size. Each element takes its
        // length plus one byte for its leading slash.
        let cases: &[(&[usize], usize)] = &[
            // Nothing is allocated until the first element is prepended.
            (&[], 0),
            // A single element just below, exactly at, and just above the initial capacity.
            (&[C - 2], C),
            (&[C - 1], C),
            (&[C], 2 * C),
            // Several elements that fill the initial buffer exactly, then one more element that
            // doubles it once.
            (&[C / 2 - 1, C / 2 - 1], C),
            (&[C / 2 - 1, C / 2 - 1, 1], 2 * C),
            // Growth that lands exactly on twice the initial capacity, then grows again.
            (&[C - 1, C - 1], 2 * C),
            (&[C - 1, C - 1, 1], 4 * C),
            // A long element after a short one needs more than one doubling.
            (&[1, 2 * C], 4 * C),
        ];
        for &(element_lens, expected_capacity) in cases {
            let (builder, expected) = build(element_lens);
            assert_eq!(builder.data.len(), expected_capacity, "element lengths {element_lens:?}");
            assert_eq!(
                builder.data.len() - builder.pos,
                expected.len(),
                "element lengths {element_lens:?}"
            );
            let expected = if expected.is_empty() { "/".into() } else { expected };
            assert_eq!(builder.build_absolute(), expected, "element lengths {element_lens:?}");
        }
    }
}
