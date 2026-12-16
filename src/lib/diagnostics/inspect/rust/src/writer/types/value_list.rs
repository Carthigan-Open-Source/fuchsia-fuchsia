// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use derivative::Derivative;
use fuchsia_sync::Mutex;
use smallvec::SmallVec;

/// An enum representing any standard Inspect type that can be recorded in a `ValueList`.
///
/// Types that are 16 bytes or less are stored directly in the enum. Types that are larger than
/// 16 bytes must be boxed in a `Boxed` variant.
#[derive(Debug)]
pub enum RecordedInspectType {
    Node(Node),
    BoolProperty(BoolProperty),
    BytesProperty(BytesProperty),
    DoubleProperty(DoubleProperty),
    IntProperty(IntProperty),
    StringProperty(StringProperty),
    UintProperty(UintProperty),
    DoubleArray(DoubleArrayProperty),
    IntArray(IntArrayProperty),
    StringArray(StringArrayProperty),
    UintArray(UintArrayProperty),
    LazyNode(LazyNode),
    BlobProperty(BlobProperty),
    Boxed(Box<dyn InspectType>),
}

// Ensure that we don't inadvertently increase the size of RecordedInspectType by adding a new
// variant with an unboxed payload larger than 16 bytes.
const _RECORDED_INSPECT_TYPE_SIZE_ASSERTION: () = assert!(
    std::mem::size_of::<RecordedInspectType>() == 24,
    "RecordedInspectType size changed! Expected 24 bytes (1 byte tag + 7 bytes padding + \
     16 bytes max unboxed payload)."
);

type InspectTypeList = SmallVec<[RecordedInspectType; 1]>;

/// Holds a list of inspect types that won't change.
#[derive(Derivative)]
#[derivative(Debug, PartialEq)]
pub struct ValueList {
    #[derivative(PartialEq = "ignore")]
    #[derivative(Debug = "ignore")]
    values: Mutex<InspectTypeList>,
}

// Ensure InspectTypeList adds only one `usize` (capacity/tag) over a single inline
// RecordedInspectType, and ValueList adds only one `usize` (Mutex + alignment padding)
// in non-cycle-detecting builds so parent Arc<InnerRef<InnerNodeType>> stays within
// its existing allocator size class without growing empty nodes.
const _VALUE_LIST_SIZE_ASSERTION: () = {
    const EXPECTED_LIST_SIZE: usize =
        std::mem::size_of::<usize>() + std::mem::size_of::<RecordedInspectType>();
    assert!(
        std::mem::size_of::<InspectTypeList>() == EXPECTED_LIST_SIZE,
        "InspectTypeList size changed! Expected usize + RecordedInspectType."
    );
    if std::mem::size_of::<Mutex<()>>() <= std::mem::size_of::<usize>() {
        const EXPECTED_VALUE_LIST_SIZE: usize = std::mem::size_of::<usize>() + EXPECTED_LIST_SIZE;
        assert!(
            std::mem::size_of::<ValueList>() == EXPECTED_VALUE_LIST_SIZE,
            "ValueList size changed! Expected Mutex (<= usize) + InspectTypeList."
        );
    }
};

impl Default for ValueList {
    fn default() -> Self {
        ValueList::new()
    }
}

impl ValueList {
    /// Creates a new empty value list.
    pub fn new() -> Self {
        Self { values: Mutex::new(SmallVec::new()) }
    }

    /// Stores an inspect type that won't change.
    pub fn record(&self, value: impl InspectType + 'static) {
        let converted_value = value.into_recorded();
        self.values.lock().push(converted_value);
    }

    /// Clears all values from ValueList, rendering it empty.
    /// `InspectType` values contained will be dropped.
    pub fn clear(&self) {
        let values = std::mem::take(&mut *self.values.lock());
        drop(values);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::types::Inspector;
    use diagnostics_assertions::assert_json_diff;

    #[fuchsia::test]
    fn value_list_record() {
        let inspector = Inspector::default();
        let child = inspector.root().create_child("test");
        let value_list = ValueList::new();
        assert!(value_list.values.lock().is_empty());
        assert!(!value_list.values.lock().spilled());
        value_list.record(child);
        assert_eq!(value_list.values.lock().len(), 1);
        assert!(!value_list.values.lock().spilled());
    }

    #[fuchsia::test]
    async fn value_list_drop_recorded() {
        let inspector = Inspector::default();
        let child = inspector.root().create_child("test");
        let value_list = ValueList::new();
        assert!(value_list.values.lock().is_empty());
        value_list.record(child);
        assert_eq!(value_list.values.lock().len(), 1);
        assert!(!value_list.values.lock().spilled());
        assert_json_diff!(inspector, root: {
            test: {},
        });

        value_list.clear();
        assert!(value_list.values.lock().is_empty());
        assert!(!value_list.values.lock().spilled());
        assert_json_diff!(inspector, root: {});
    }

    #[fuchsia::test]
    async fn value_list_spill_and_clear() {
        let inspector = Inspector::default();
        let child1 = inspector.root().create_child("test1");
        let child2 = inspector.root().create_child("test2");
        let value_list = ValueList::new();
        value_list.record(child1);
        assert!(!value_list.values.lock().spilled());
        value_list.record(child2);
        assert_eq!(value_list.values.lock().len(), 2);
        assert_eq!(value_list.values.lock().capacity(), 2);
        assert!(value_list.values.lock().spilled());
        assert_json_diff!(inspector, root: {
            test1: {},
            test2: {},
        });

        value_list.clear();
        assert!(value_list.values.lock().is_empty());
        assert!(!value_list.values.lock().spilled());
        assert_json_diff!(inspector, root: {});

        let child3 = inspector.root().create_child("test3");
        value_list.record(child3);
        assert_eq!(value_list.values.lock().len(), 1);
        assert_eq!(value_list.values.lock().capacity(), 1);
        assert!(!value_list.values.lock().spilled());
        assert_json_diff!(inspector, root: {
            test3: {},
        });
    }
}
