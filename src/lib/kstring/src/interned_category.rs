// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::interned_string::InternedString;
use core::sync::atomic::AtomicU32;

/// A binary-stable, transparent representation of `fxt::InternedCategory`.
///
/// Under the C++ ABI, `fxt::InternedCategory` consists of:
/// 1. A reference to `InternedString`, represented as a `&'static InternedString` (8 bytes).
/// 2. A mutable atomic `u32` representing the category's index (4 bytes).
/// 3. 4 bytes of padding (implied by alignment rules on 64-bit platforms).
#[repr(C)]
pub struct InternedCategory {
    label: &'static InternedString,
    index: AtomicU32,
}

// SAFETY: InternedCategory points to a static InternedString and contains an atomic index.
// It is completely thread-safe to share and access across threads.
unsafe impl Sync for InternedCategory {}
unsafe impl Send for InternedCategory {}

impl InternedCategory {
    /// The index value representing an invalid or unregistered category.
    pub const INVALID_INDEX: u32 = u32::MAX;

    /// Creates a new `InternedCategory` from a reference to an `InternedString`.
    #[inline]
    pub const fn new(label: &'static InternedString) -> Self {
        Self { label, index: AtomicU32::new(Self::INVALID_INDEX) }
    }

    /// Returns a reference to the underlying `InternedString`.
    #[inline]
    pub fn label(&self) -> &'static InternedString {
        self.label
    }

    /// Returns the static category name as a safe C string reference.
    #[inline]
    pub fn string(&self) -> &'static core::ffi::CStr {
        self.label().as_c_str()
    }

    /// Returns the index associated with the category.
    // TODO(https://fxbug.dev/581987928): Remove `#[cfg_attr(feature = "kernel", coverage(off))]`
    // once compiler options can control atomic coverage counter updates.
    #[cfg_attr(feature = "kernel", coverage(off))]
    #[inline]
    pub fn index(&self) -> u32 {
        self.index.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Sets the index for the category if it has the expected previous value. This provides a
    /// simple way to prevent re-initialization if RegisterCategories() is called more than once,
    /// while also providing a way to override the value. This can be removed once the index can be
    /// automatically derived from the section offset when the kernel supports extensible
    /// categories.
    #[inline]
    pub fn set_index(&self, index: u32, expected: u32) {
        let _ = self.index.compare_exchange(
            expected,
            index,
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Acquire,
        );
    }
}

/// Internal sealing trait ensuring `define_interned_category!` and `import_category!` can only
/// reference a genuine [`InternedCategory`] even when `$crate` is passed across `macro_rules!`
/// hygiene boundaries.
///
/// # Safety
///
/// Implementors must ensure this trait is only implemented for [`InternedCategory`] (and
/// uninhabited local compile-time check types emitted by `define_interned_category!` and
/// `import_category!`).
#[doc(hidden)]
pub unsafe trait __SealedInternedCategory: Sized {
    /// Crate-unique associated item preventing auto-traits (e.g., `Send`/`Sync`) from spoofing
    /// this sealing trait.
    const __KSTRING_INTERNED_CATEGORY_SEAL: () = ();
}

// SAFETY: `InternedCategory` is the canonical `#[repr(C)]` FXT category entry type.
unsafe impl __SealedInternedCategory for InternedCategory {}

/// Statically declares a new [`InternedCategory`].
///
/// By default, this macro defines a strong exported Rust symbol in
/// `__fxt_interned_category_table` (along with its backing [`InternedString`] in
/// `__fxt_interned_string_table`). This merges with weak C++ COMDAT `operator""_category`
/// definitions, while duplicate Rust definitions for the same literal fail at link time; share a
/// category across Rust modules via `use` or the `, extern` form. `$str_lit` must be an unescaped
/// printable ASCII string literal (`0x20..=0x7e`, excluding `\` and `"`) of length `<=`
/// [`InternedString::MAX_STRING_LENGTH`].
///
/// If the `, extern` parameter is provided, the macro instead references an external symbol (e.g.,
/// C++ template-allocated) with the C++ mangled name for the category, preventing duplicate
/// definitions.
///
/// # Examples
///
/// Local allocation:
/// ```rust,ignore
/// declare_interned_category!(MY_CATEGORY, "kernel:sched");
/// ```
///
/// External reference (references C++ symbol, avoids physical duplicates):
/// ```rust,ignore
/// declare_interned_category!(MY_CATEGORY, "kernel:meta", extern);
/// ```
#[macro_export]
macro_rules! declare_interned_category {
    ($var_name:ident, $str_lit:literal) => {
        #[allow(non_snake_case)]
        mod $var_name {
            $crate::define_interned_category!($crate, $str_lit);
        }

        pub static $var_name: &$crate::interned_category::InternedCategory = &$var_name::CATEGORY;
    };

    ($var_name:ident, $str_lit:literal, extern) => {
        #[allow(non_snake_case)]
        mod $var_name {
            const _: &::core::ffi::CStr =
                $crate::interned_string::InternedString::validate_literal_c_str(
                    $str_lit,
                    ::core::concat!($str_lit, "\0").as_bytes(),
                );

            $crate::import_category!($crate, CATEGORY, $str_lit);
        }

        pub static $var_name: &$crate::interned_category::InternedCategory = {
            // SAFETY: `import_category!` validates that `$str_lit` is an unescaped printable
            // ASCII literal (`0x20..=0x7e`, excluding `\` and `"`, `<= MAX_STRING_LENGTH`),
            // seals `$crate` via `__SealedInternedCategory`, and imports the Itanium-mangled
            // symbol `_ZN3fxt8internal23InternedCategoryStorage...`. Safe Rust cannot forge an
            // arbitrary item under this symbol (`export_name` and `no_mangle` are `unsafe`
            // attributes, and `define_interned_category!` is sealed via
            // `__SealedInternedCategory` and `__SealedInternedString` so it only exports valid
            // `'static` `InternedCategory` statics backed by valid `'static` `InternedString`s).
            // Provided no `unsafe` Rust, assembly, or non-`fxt` foreign object defines a
            // conflicting symbol of this mangled name, link resolution binds `$var_name::CATEGORY`
            // to either `define_interned_category!` or C++ `operator""_category`, both of which
            // statically initialize an aligned `'static` `InternedCategory` (`#[repr(C)]` layout
            // matching `fxt::InternedCategory`, with `AtomicU32` matching
            // `mutable std::atomic<uint32_t>` for sound interior mutability).
            unsafe { &$var_name::CATEGORY }
        };
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ptr;

    declare_interned_category!(TEST_CAT_1, "foo");
    declare_interned_category!(TEST_CAT_2, "bar");

    #[test]
    fn test_label_and_string() {
        assert_eq!(TEST_CAT_1.string(), c"foo");
        assert_eq!(TEST_CAT_2.string(), c"bar");
        assert_eq!(TEST_CAT_1.label().as_c_str(), c"foo");
    }

    #[test]
    fn test_index_management() {
        assert_eq!(TEST_CAT_1.index(), InternedCategory::INVALID_INDEX);

        // Set index from INVALID_INDEX to 42.
        TEST_CAT_1.set_index(42, InternedCategory::INVALID_INDEX);
        assert_eq!(TEST_CAT_1.index(), 42);

        // Trying to set it again with a wrong expected value should fail/do nothing.
        TEST_CAT_1.set_index(100, 0);
        assert_eq!(TEST_CAT_1.index(), 42);
    }

    /// Verifies that `TEST_CAT_1` and `TEST_CAT_2` lie within the ELF linker section bounds.
    ///
    /// Only valid on ELF targets (Fuchsia/Linux) where the linker synthesizes `__start` and
    /// `__stop` symbols for orphan sections.
    #[cfg(any(target_os = "fuchsia", target_os = "linux"))]
    #[test]
    fn test_linker_section_allocation() {
        // SAFETY: On ELF targets, LLD synthesizes `__start___fxt_interned_category_table` and
        // `__stop___fxt_interned_category_table` for the `__fxt_interned_category_table` section
        // populated by `TEST_CAT_1` and `TEST_CAT_2`. Declaring both markers as `[u8; 0]` avoids
        // non-zero size or alignment assumptions at `__stop_` and prevents LLVM from assuming
        // distinct non-ZST globals cannot share an address with offset-0 entries.
        unsafe extern "C" {
            #[link_name = "__start___fxt_interned_category_table"]
            static START: [u8; 0];
            #[link_name = "__stop___fxt_interned_category_table"]
            static STOP: [u8; 0];
        }

        let start_addr = core::hint::black_box((&raw const START).addr());
        let stop_addr = core::hint::black_box((&raw const STOP).addr());

        // Ensure the boundary is valid and holds our entries.
        assert!(start_addr <= stop_addr);
        let diff = (stop_addr - start_addr) / core::mem::size_of::<InternedCategory>();
        assert!(diff >= 2, "Expected at least 2 entries in the table, found {diff}");

        // Verify our static variables reside strictly within the linker bounds.
        let p1 = ptr::from_ref(TEST_CAT_1).addr();
        let p2 = ptr::from_ref(TEST_CAT_2).addr();

        assert!(
            p1 >= start_addr && p1 < stop_addr,
            "TEST_CAT_1 address {p1:#x} is outside bounds [{start_addr:#x}, {stop_addr:#x})"
        );
        assert!(
            p2 >= start_addr && p2 < stop_addr,
            "TEST_CAT_2 address {p2:#x} is outside bounds [{start_addr:#x}, {stop_addr:#x})"
        );
    }

    #[test]
    fn test_symbol_name_matching() {
        // SAFETY: `TEST_CAT_1` exports this exact Itanium C++ ABI symbol with type
        // `InternedCategory` (`#[repr(C)]`) and `'static` storage, and only its address is read.
        unsafe extern "C" {
            #[link_name = concat!(
                "_ZN3fxt8internal23InternedCategoryStorageIJ",
                "Lc102ELc111ELc111EEE17interned_categoryE"
            )]
            static EXPECTED_SYMBOL: InternedCategory;
        }

        let p_expected = (&raw const EXPECTED_SYMBOL).addr();
        let p_actual = ptr::from_ref(TEST_CAT_1).addr();
        assert_eq!(p_actual, p_expected);
    }
}
