// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::ffi::{CStr, c_char};
use core::mem::{align_of, size_of};
use core::{fmt, ptr};

/// Induces the ELF linker to emit a `__fxt_interned_string_table` output section even when a
/// binary defines zero interned strings, ensuring LLD always synthesizes non-null
/// `__start___fxt_interned_string_table` and `__stop___fxt_interned_string_table` symbols
/// (`start == stop`) without weak symbol relocations or inline assembly.
///
/// Relying on `#[used]` to emit `@llvm.used` (`SHF_GNU_RETAIN` on ELF) is a current `rustc`/LLVM
/// TCB assumption rather than a Rust Reference guarantee; [`InternedString::iter_section`] also
/// passes `&raw const EMPTY_SECTION_ANCHOR` to `core::hint::black_box` so non-`--whole-archive`
/// static archives still pull in this anchor CGU.
// SAFETY: Zero-sized `[InternedString; 0]` contributes 0 bytes and `align_of::<InternedString>()`
// alignment to `__fxt_interned_string_table`, introducing no padding or invalid bytes into the
// section iterated by `InternedString::iter_section()`.
#[cfg_attr(
    any(target_os = "fuchsia", target_os = "linux", target_os = "none"),
    unsafe(link_section = "__fxt_interned_string_table")
)]
#[used]
static EMPTY_SECTION_ANCHOR: [InternedString; 0] = [];

/// Returns `(start_addr, stop_addr)` for the `__fxt_interned_string_table` ELF linker section, or
/// `(0, 0)` on unsupported non-ELF targets.
#[inline]
fn section_bounds() -> (usize, usize) {
    core::cfg_select! {
        any(target_os = "fuchsia", target_os = "linux", target_os = "none") => {
            // SAFETY: On ELF targets (`fuchsia`, `linux`, `none`), LLD synthesizes
            // `__start___fxt_interned_string_table` and `__stop___fxt_interned_string_table` for
            // the orphan `__fxt_interned_string_table` output section (including in the kernel per
            // `zircon/kernel/kernel.ld`), whose presence is anchored by `EMPTY_SECTION_ANCHOR`.
            // Declaring both markers as `[u8; 0]` (size 0, alignment 1) imposes no
            // dereferenceability or alignment assumptions at `__stop_` (one-past-the-end) or when
            // the section is empty, and only their runtime addresses are read via `&raw const`.
            unsafe extern "C" {
                #[link_name = "__start___fxt_interned_string_table"]
                static SECTION_START: [u8; 0];
                #[link_name = "__stop___fxt_interned_string_table"]
                static SECTION_STOP: [u8; 0];
            }
            ((&raw const SECTION_START).addr(), (&raw const SECTION_STOP).addr())
        }
        _ => (0, 0),
    }
}

/// Iterates over `'static` [`InternedString`] entries in the half-open linker section range
/// `[start_addr, stop_addr)`, materializing each entry individually via
/// [`ptr::with_exposed_provenance`] rather than forming a slice across distinct `static` items.
///
/// # Safety
///
/// Whenever `start_addr < stop_addr`, `start_addr != 0`, `start_addr` is aligned to
/// `align_of::<InternedString>()`, and `stop_addr - start_addr` is a multiple of
/// `size_of::<InternedString>()`, the caller must ensure that:
///
/// - Every `size_of::<InternedString>()`-byte slot in `[start_addr, stop_addr)` holds a valid,
///   initialized `InternedString` in `'static` storage without sanitizer redzone or overalignment
///   padding (`-asan-globals=0`, <https://fxbug.dev/542709218>, <https://fxbug.dev/567366633>, and
///   C++ `SPECIAL_SECTION` `no_sanitize("address")`), with address provenance exposed by
///   compiler/linker section placement so [`ptr::with_exposed_provenance`] yields valid read
///   provenance for that item.
/// - For `'static`, no mutable reference or write aliases any entry in `[start_addr, stop_addr)`.
#[inline]
unsafe fn iter_raw_section(
    start_addr: usize,
    stop_addr: usize,
) -> impl ExactSizeIterator<Item = &'static InternedString> + DoubleEndedIterator {
    const { assert!(size_of::<InternedString>() > 0) };
    let count = if stop_addr <= start_addr {
        0
    } else {
        assert!(start_addr != 0, "FXT linker section start address must be non-null");
        assert!(
            start_addr.is_multiple_of(align_of::<InternedString>()),
            "FXT linker section start {start_addr:#x} is misaligned for align {}",
            align_of::<InternedString>(),
        );
        let byte_len = stop_addr - start_addr;
        assert!(
            byte_len.is_multiple_of(size_of::<InternedString>()),
            "FXT linker section byte size {byte_len} is not a multiple of entry size {}",
            size_of::<InternedString>(),
        );
        byte_len / size_of::<InternedString>()
    };
    (0..count).map(move |i| {
        let addr = start_addr + i * size_of::<InternedString>();
        // SAFETY: `i < count` implies `stop_addr > start_addr` and the assertions above validated
        // non-null alignment and stride, so `addr` is non-zero, aligned to
        // `align_of::<InternedString>()`, and within `[start_addr, stop_addr)`. By the caller's
        // `# Safety` contract, `addr` points to a valid, immutable `'static` `InternedString` with
        // exposed provenance.
        unsafe { &*ptr::with_exposed_provenance::<InternedString>(addr) }
    })
}

/// A binary-stable, transparent representation of `fxt::InternedString` (a single `const char*`
/// pointer to a NUL-terminated `'static` string), typically placed in
/// `__fxt_interned_string_table` via [`crate::intern_string!`] or
/// [`crate::declare_interned_string!`].
#[repr(transparent)]
pub struct InternedString {
    // Safety invariant: `ptr` is non-null and valid for reads of an immutable, NUL-terminated
    // byte sequence up through and including the first NUL byte within a single `'static`
    // allocation, with total byte length (including the NUL terminator) `<= isize::MAX as usize`.
    ptr: *const u8,
}

// SAFETY: `InternedString` holds only a pointer to an immutable `'static` byte array, so sharing
// references across threads cannot cause data races.
unsafe impl Sync for InternedString {}
// SAFETY: `InternedString` holds only a pointer to an immutable `'static` byte array with no
// thread-local state.
unsafe impl Send for InternedString {}

impl fmt::Debug for InternedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("InternedString").field(&self.as_c_str()).finish()
    }
}

impl InternedString {
    /// Invalid string reference ID (matching `fxt::InternedString::kInvalidId`).
    pub const INVALID_ID: u16 = 0;

    /// Maximum valid 15-bit FXT string table ID (`1..=0x7fff`; bit 15 marks inline strings).
    pub const MAX_ID: u16 = 0x7fff;

    /// Maximum byte length of an interned string (matching
    /// `fxt::InternedString::kMaxStringLength`).
    // LINT.IfChange(max_string_length)
    pub const MAX_STRING_LENGTH: usize = 32000;
    // LINT.ThenChange(
    //   //src/performance/lib/fxt/include/lib/fxt/interned_string.h:max_string_length,
    //   //src/lib/kstring/macro/src/lib.rs:max_string_length
    // )
}

// FXT `StringRecord` encodes `string_len` in a 15-bit field (`<= 0x7fff`) and `record_size` in
// 8-byte words (including 1 header word, `1 + len.div_ceil(8) <= 0xfff`, i.e.,
// `len.div_ceil(8) < 0xfff`) in a 12-bit field.
const _: () = assert!(
    InternedString::MAX_STRING_LENGTH <= 0x7fff
        && InternedString::MAX_STRING_LENGTH.div_ceil(8) < 0xfff,
    "MAX_STRING_LENGTH must fit within FXT StringRecord string_len (15-bit) and \
     record_size (12-bit) fields",
);

impl InternedString {
    /// Validates a macro-expanded `&'static str` literal and its NUL-appended bytes at compile
    /// time.
    #[doc(hidden)]
    pub const fn validate_literal_c_str(
        _str_lit: &'static str,
        bytes_with_nul: &'static [u8],
    ) -> &'static CStr {
        let cstr = match CStr::from_bytes_with_nul(bytes_with_nul) {
            Ok(s) => s,
            Err(_) => panic!("interned string literal must not contain interior NUL bytes"),
        };
        assert!(
            cstr.to_bytes().len() <= Self::MAX_STRING_LENGTH,
            "interned string literal exceeds InternedString::MAX_STRING_LENGTH",
        );
        cstr
    }

    /// Creates a new `InternedString` from a raw pointer.
    ///
    /// Constructing an `InternedString` directly does not register it in
    /// `__fxt_interned_string_table`; see [`Self::id`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that for the entire `'static` lifetime, `ptr` is non-null and valid
    /// for reads of an immutable, NUL-terminated byte sequence up through and including the first
    /// NUL byte within a single `'static` allocation, and that the total byte length (including
    /// the NUL terminator) is `<= isize::MAX as usize`.
    #[inline]
    pub const unsafe fn new_raw(ptr: *const u8) -> Self {
        Self { ptr }
    }

    /// Creates a new `InternedString` from a static C string reference.
    ///
    /// Constructing an `InternedString` directly via `from_c_str` does not place it in
    /// `__fxt_interned_string_table`. Use [`crate::intern_string!`] or
    /// [`crate::declare_interned_string!`] to allocate an entry with a valid table [`Self::id`].
    #[inline]
    pub const fn from_c_str(s: &'static CStr) -> Self {
        // Maintains `InternedString` safety invariant: `s: &'static CStr` guarantees `s.as_ptr()`
        // is non-null and valid for reads of an immutable, NUL-terminated byte sequence within a
        // single `'static` allocation whose total byte length (including NUL) is `<= isize::MAX`.
        Self { ptr: s.as_ptr().cast::<u8>() }
    }

    /// Returns the raw pointer to the NUL-terminated string.
    #[inline]
    pub const fn as_ptr(&self) -> *const u8 {
        self.ptr
    }

    /// Returns the static string as a safe, NUL-terminated C string reference.
    #[inline]
    pub const fn as_c_str(&self) -> &'static CStr {
        // SAFETY: By `InternedString`'s field safety invariant, `self.ptr` is non-null and valid
        // for reads of an immutable, NUL-terminated byte sequence up through and including the
        // first NUL byte within a single `'static` allocation, with total byte length (including
        // the NUL terminator) `<= isize::MAX as usize`.
        unsafe { CStr::from_ptr(self.ptr.cast::<c_char>()) }
    }

    /// Returns the 1-based numeric trace ID (`1..=`[`Self::MAX_ID`]) for this interned string
    /// within `__fxt_interned_string_table`, or [`Self::INVALID_ID`] on unsupported non-ELF
    /// targets.
    ///
    /// `self` must be a static entry allocated in `__fxt_interned_string_table` (via
    /// [`crate::intern_string!`], [`crate::declare_interned_string!`], or C++
    /// `FXT_INTERNED_STRING_SECTION`), and the section must contain at most [`Self::MAX_ID`]
    /// entries. Calling `id()` on an `InternedString` outside `__fxt_interned_string_table` is a
    /// logic error that panics in debug builds.
    #[inline]
    pub fn id(&self) -> u16 {
        core::cfg_select! {
            any(target_os = "fuchsia", target_os = "linux", target_os = "none") => {
                let (start_addr, stop_addr) = section_bounds();
                let self_addr = ptr::from_ref(self).addr();
                debug_assert!(
                    self_addr >= start_addr && self_addr < stop_addr,
                    "InternedString::id() called on entry {self_addr:#x} outside \
                     __fxt_interned_string_table [{start_addr:#x}, {stop_addr:#x})",
                );
                debug_assert!(
                    (self_addr - start_addr).is_multiple_of(size_of::<Self>()),
                    "InternedString {self_addr:#x} offset from section start {start_addr:#x} is \
                     not a multiple of {}",
                    size_of::<Self>(),
                );
                let index = self_addr.wrapping_sub(start_addr) / size_of::<Self>();
                debug_assert!(
                    index < usize::from(Self::MAX_ID),
                    "InternedString table index {} + 1 exceeds MAX_ID ({:#x})",
                    index,
                    Self::MAX_ID,
                );
                (index.wrapping_add(1)) as u16
            }
            _ => {
                let _ = self;
                Self::INVALID_ID
            }
        }
    }

    /// Returns an iterator over all [`InternedString`] entries registered in the
    /// `__fxt_interned_string_table` linker section.
    ///
    /// # Panics
    ///
    /// Panics if the non-empty section start address is null or misaligned, if the section byte
    /// size is not a multiple of `size_of::<InternedString>()`, or if the entry count exceeds
    /// [`Self::MAX_ID`].
    ///
    /// # Safety
    ///
    /// On ELF targets (`fuchsia`, `linux`, `none`), the caller must ensure that:
    ///
    /// - The linked binary resolves `__start___fxt_interned_string_table` and
    ///   `__stop___fxt_interned_string_table` to the half-open `[start, stop)` bounds of
    ///   `__fxt_interned_string_table` via LLD orphan-section synthesis anchored by
    ///   `EMPTY_SECTION_ANCHOR` (including in the kernel per `zircon/kernel/kernel.ld`, or via an
    ///   explicit linker script if one defines those symbols), and all relocations for those
    ///   bounds and the `InternedString` pointers within the section have completed before this
    ///   call.
    /// - Every non-zero-sized object placed in `__fxt_interned_string_table` was emitted as a
    ///   contiguous, initialized, immutable `'static` [`InternedString`] satisfying its field
    ///   invariant under the ELF/LLVM `#[used]` (`SHF_GNU_RETAIN`) linker-section TCB premise, and
    ///   no mutable reference or write aliases any entry in the section for `'static` (via
    ///   [`crate::intern_string!`], [`crate::declare_interned_string!`], or C++
    ///   `FXT_INTERNED_STRING_SECTION`).
    /// - Every Rust crate and C/C++ translation unit contributing entries to
    ///   `__fxt_interned_string_table` was compiled without AddressSanitizer global redzone
    ///   padding or overalignment between entries (see <https://fxbug.dev/542709218> and
    ///   <https://fxbug.dev/567366633>; for example, kernel KASAN passes `-asan-globals=0` in
    ///   `//zircon/kernel/lib/instrumentation/asan:kasan`, C++ `SPECIAL_SECTION` sets
    ///   `no_sanitize("address")`, and standard userspace/host `rustc_test` binaries do not enable
    ///   `-Zsanitizer=address` per `//build/config/sanitizers/BUILD.gn`,
    ///   <https://fxbug.dev/521921032>, and <https://fxbug.dev/543031813>; note that
    ///   `variant("rust-asan")` / `asan-fuzzer` does enable `-Zsanitizer=address` without
    ///   `-asan-globals=0` on Rust libraries linked into C++ fuzzers and does not satisfy this
    ///   precondition).
    #[inline]
    pub unsafe fn iter_section()
    -> impl ExactSizeIterator<Item = &'static Self> + DoubleEndedIterator {
        #[cfg(any(target_os = "fuchsia", target_os = "linux", target_os = "none"))]
        core::hint::black_box(&raw const EMPTY_SECTION_ANCHOR);
        let (start_addr, stop_addr) = section_bounds();
        // Prevent LLVM InstCombine from folding `inttoptr(ptrtoint(@__start_...))` back to the
        // `[u8; 0]` external global on element 0 (which `BasicAA` treats as `NoAlias` with
        // defined section statics) or optimizing away `assert!(start_addr != 0)`.
        let start_addr = core::hint::black_box(start_addr);
        let stop_addr = core::hint::black_box(stop_addr);
        // SAFETY: By this function's `# Safety` contract, `[start_addr, stop_addr)` has completed
        // relocations and every `size_of::<InternedString>()`-byte slot holds a valid,
        // initialized, immutable `'static` `InternedString` without sanitizer redzone or
        // overalignment padding and with exposed section provenance.
        let iter = unsafe { iter_raw_section(start_addr, stop_addr) };
        assert!(
            iter.len() <= usize::from(Self::MAX_ID),
            "FXT interned string table length {} exceeds MAX_ID ({:#x})",
            iter.len(),
            Self::MAX_ID,
        );
        iter
    }
}

/// Internal sealing trait ensuring `define_interned_string!` and `import_string!` can only
/// reference a genuine [`InternedString`] even when `$crate` is passed across `macro_rules!`
/// hygiene boundaries.
///
/// # Safety
///
/// Implementors must ensure this trait is only implemented for [`InternedString`] (and uninhabited
/// local compile-time check types emitted by `define_interned_string!` and `import_string!`).
#[doc(hidden)]
pub unsafe trait __SealedInternedString: Sized {
    /// Crate-unique associated item preventing auto-traits (e.g., `Send`/`Sync`) from spoofing
    /// this sealing trait.
    const __KSTRING_INTERNED_STRING_SEAL: () = ();
}

// SAFETY: `InternedString` is the canonical `#[repr(transparent)]` FXT string entry type.
unsafe impl __SealedInternedString for InternedString {}

/// Allocates a static [`InternedString`] in `__fxt_interned_string_table` and evaluates to
/// `&'static InternedString`, validating at compile time that `$str_lit` is a `&str` literal with
/// no interior NUL bytes and length `<=` [`InternedString::MAX_STRING_LENGTH`].
///
/// Unlike C++ `operator""_intern` (weak COMDAT), each `intern_string!` invocation emits a distinct
/// `static` entry in `__fxt_interned_string_table` and consumes its own FXT string ID
/// (`1..=`[`InternedString::MAX_ID`]). Callers that need to share a single entry across Rust call
/// sites or merge with a weak C++ COMDAT definition should bind a shared `static` or use
/// [`crate::declare_interned_string!`].
#[macro_export]
macro_rules! intern_string {
    ($str_lit:literal) => {{
        const CSTR: &::core::ffi::CStr =
            $crate::interned_string::InternedString::validate_literal_c_str(
                $str_lit,
                ::core::concat!($str_lit, "\0").as_bytes(),
            );
        // SAFETY: Places an initialized, immutable `'static` `InternedString` in
        // `__fxt_interned_string_table`, matching `InternedString::iter_section()`'s layout
        // contract.
        #[cfg_attr(
            any(target_os = "fuchsia", target_os = "linux", target_os = "none"),
            unsafe(link_section = "__fxt_interned_string_table")
        )]
        #[used]
        static STRING: $crate::interned_string::InternedString =
            $crate::interned_string::InternedString::from_c_str(CSTR);
        &STRING
    }};
}

/// Statically declares a `pub static` [`InternedString`] reference in
/// `__fxt_interned_string_table` (or imports an external C++-mangled symbol when `, extern` is
/// specified).
///
/// The defining form emits a **strong** `#[unsafe(export_name = ...)]` symbol under the Itanium
/// C++ ABI name for `fxt::internal::InternedStringStorage<chars...>::interned_string`. It merges
/// cleanly with weak C++ COMDAT `operator""_intern` definitions, whereas defining the same literal
/// twice in Rust (or combining `declare_interned_string!` and `declare_interned_category!` on the
/// same literal) fails at link time with a duplicate symbol error; share a definition across Rust
/// modules via `use` or the `, extern` form.
///
/// `$str_lit` must be a plain double-quoted string literal containing only unescaped printable
/// ASCII characters (`0x20..=0x7e`, excluding `\` and `"`) of length `<=`
/// [`InternedString::MAX_STRING_LENGTH`].
///
/// # Examples
///
/// Local definition:
/// ```rust,ignore
/// declare_interned_string!(MY_STRING, "hello");
/// ```
///
/// External reference (imports a C++ or Rust symbol without emitting a duplicate definition):
/// ```rust,ignore
/// declare_interned_string!(MY_STRING, "hello", extern);
/// ```
#[macro_export]
macro_rules! declare_interned_string {
    ($var_name:ident, $str_lit:literal) => {
        #[allow(non_snake_case)]
        mod $var_name {
            $crate::define_interned_string!($crate, $str_lit);
        }

        pub static $var_name: &$crate::interned_string::InternedString = &$var_name::STRING;
    };

    ($var_name:ident, $str_lit:literal, extern) => {
        #[allow(non_snake_case)]
        mod $var_name {
            const _: &::core::ffi::CStr =
                $crate::interned_string::InternedString::validate_literal_c_str(
                    $str_lit,
                    ::core::concat!($str_lit, "\0").as_bytes(),
                );

            $crate::import_string!($crate, STRING, $str_lit);
        }

        pub static $var_name: &$crate::interned_string::InternedString = {
            // SAFETY: `import_string!` validates that `$str_lit` is an unescaped printable ASCII
            // literal (`0x20..=0x7e`, excluding `\` and `"`, `<= MAX_STRING_LENGTH`), seals
            // `$crate` via `__SealedInternedString`, and imports the Itanium-mangled symbol
            // `_ZN3fxt8internal21InternedStringStorage...`. Safe Rust cannot forge an arbitrary
            // item under this symbol (`export_name` and `no_mangle` are `unsafe` attributes, and
            // `define_interned_string!` is sealed via `__SealedInternedString` so it only exports
            // valid `'static` `InternedString` statics). Provided no `unsafe` Rust, assembly, or
            // non-`fxt` foreign object defines a conflicting symbol of this mangled name, link
            // resolution binds `$var_name::STRING` to either `define_interned_string!` or C++
            // `operator""_intern`, both of which statically constant-initialize an aligned,
            // immutable `'static` `InternedString` satisfying its field invariant.
            unsafe { &$var_name::STRING }
        };
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::size_of_val;

    declare_interned_string!(TEST_STR_1, "hello");
    declare_interned_string!(TEST_STR_2, "world");

    mod sibling_a {
        pub static SHARED_STR: &crate::interned_string::InternedString =
            crate::intern_string!("duplicate.literal");
    }

    mod sibling_b {
        pub static SHARED_STR: &crate::interned_string::InternedString =
            crate::intern_string!("duplicate.literal");
    }

    #[test]
    fn test_constants_and_accessors() {
        assert_eq!(InternedString::INVALID_ID, 0);
        assert_eq!(InternedString::MAX_ID, 0x7fff);
        assert_eq!(InternedString::MAX_STRING_LENGTH, 32000);

        const CONST_STR: InternedString = InternedString::from_c_str(c"const.cstr");
        assert_eq!(CONST_STR.as_c_str(), c"const.cstr");
        assert_eq!(CONST_STR.as_ptr(), c"const.cstr".as_ptr().cast::<u8>());
        assert_eq!(InternedString::from_c_str(c"").as_c_str(), c"");

        // SAFETY: `c"raw.cstr"` is a `'static` NUL-terminated byte array of length `9 <=
        // isize::MAX as usize`, valid for immutable reads for `'static`.
        const RAW_STR: InternedString =
            unsafe { InternedString::new_raw(c"raw.cstr".as_ptr().cast::<u8>()) };
        assert_eq!(RAW_STR.as_c_str(), c"raw.cstr");

        assert!(!TEST_STR_1.as_ptr().is_null());
        assert_eq!(TEST_STR_1.as_c_str(), c"hello");
        assert_eq!(TEST_STR_2.as_c_str(), c"world");
        // SAFETY: `TEST_STR_1` is backed by `"hello\0"`, so offset 5 is the in-bounds NUL
        // terminator byte.
        assert_eq!(unsafe { *TEST_STR_1.as_ptr().add(5) }, 0);
    }

    #[test]
    fn test_validate_literal_c_str_boundaries() {
        static MAX_BYTES_WITH_NUL: [u8; InternedString::MAX_STRING_LENGTH + 1] = {
            let mut buf = [b'a'; InternedString::MAX_STRING_LENGTH + 1];
            buf[InternedString::MAX_STRING_LENGTH] = 0;
            buf
        };

        assert_eq!(InternedString::validate_literal_c_str("", b"\0"), c"");
        assert_eq!(crate::intern_string!("").as_c_str(), c"");

        let max_cstr = InternedString::validate_literal_c_str("", &MAX_BYTES_WITH_NUL);
        assert_eq!(max_cstr.to_bytes().len(), InternedString::MAX_STRING_LENGTH);
    }

    #[cfg(panic = "unwind")]
    #[test]
    #[should_panic(expected = "interior NUL")]
    fn test_validate_literal_c_str_panics_on_interior_nul() {
        let _ = InternedString::validate_literal_c_str("a\0b", b"a\0b\0");
    }

    #[cfg(panic = "unwind")]
    #[test]
    #[should_panic(expected = "MAX_STRING_LENGTH")]
    fn test_validate_literal_c_str_panics_above_max_length() {
        static OVER_MAX_BYTES_WITH_NUL: [u8; InternedString::MAX_STRING_LENGTH + 2] = {
            let mut buf = [b'a'; InternedString::MAX_STRING_LENGTH + 2];
            buf[InternedString::MAX_STRING_LENGTH + 1] = 0;
            buf
        };

        let _ = InternedString::validate_literal_c_str("", &OVER_MAX_BYTES_WITH_NUL);
    }

    #[test]
    fn test_intern_string_and_duplicates() {
        fn call_site() -> &'static InternedString {
            crate::intern_string!("inline.call_site")
        }

        let first = call_site();
        assert!(ptr::eq(first, call_site()));
        assert_eq!(first.as_c_str(), c"inline.call_site");

        let dup_a = crate::intern_string!("inline.duplicate");
        let dup_b = crate::intern_string!("inline.duplicate");
        assert_eq!(dup_a.as_c_str(), c"inline.duplicate");
        assert_eq!(dup_b.as_c_str(), c"inline.duplicate");
        assert!(!ptr::eq(dup_a, dup_b));
        assert!(!ptr::eq(sibling_a::SHARED_STR, sibling_b::SHARED_STR));

        #[cfg(any(target_os = "fuchsia", target_os = "linux"))]
        {
            assert_ne!(sibling_a::SHARED_STR.id(), sibling_b::SHARED_STR.id());
            for target in [first, dup_a, dup_b, sibling_a::SHARED_STR, sibling_b::SHARED_STR] {
                // SAFETY:
                // - This ELF `rustc_test` binary is linked by LLD with `EMPTY_SECTION_ANCHOR` and
                //   all dynamic relocations have completed before `#[test]` execution.
                // - All non-empty `__fxt_interned_string_table` entries in this binary come from
                //   `intern_string!` or `declare_interned_string!`, emitting contiguous,
                //   initialized, immutable `'static` `InternedString`s under the ELF/LLVM
                //   `#[used]` (`SHF_GNU_RETAIN`) linker-section TCB premise with no mutable
                //   aliases.
                // - `rustc_test` binaries do not enable `-Zsanitizer=address`
                //   (`//build/config/sanitizers/BUILD.gn`, https://fxbug.dev/521921032,
                //   https://fxbug.dev/543031813), so no sanitizer global redzone padding
                //   separates entries.
                assert!(
                    unsafe { InternedString::iter_section() }.any(|entry| ptr::eq(entry, target))
                );
            }
        }
    }

    #[cfg(any(target_os = "fuchsia", target_os = "linux"))]
    #[test]
    fn test_linker_section_and_id() {
        // SAFETY:
        // - This ELF `rustc_test` binary is linked by LLD with `EMPTY_SECTION_ANCHOR` and all
        //   dynamic relocations have completed before `#[test]` execution.
        // - All non-empty `__fxt_interned_string_table` entries in this binary come from
        //   `intern_string!` or `declare_interned_string!`, emitting contiguous, initialized,
        //   immutable `'static` `InternedString`s under the ELF/LLVM `#[used]` (`SHF_GNU_RETAIN`)
        //   linker-section TCB premise with no mutable aliases.
        // - `rustc_test` binaries do not enable `-Zsanitizer=address`
        //   (`//build/config/sanitizers/BUILD.gn`, https://fxbug.dev/521921032,
        //   https://fxbug.dev/543031813), so no sanitizer global redzone padding separates
        //   entries.
        let iter = unsafe { InternedString::iter_section() };
        let len = iter.len();
        assert!(len >= 2, "Expected at least 2 entries in the table, found {len}");

        let (mut found_hello, mut found_world) = (false, false);
        for (index, entry) in iter.enumerate() {
            let expected_id = (index + 1) as u16;
            assert!(expected_id >= 1 && expected_id <= InternedString::MAX_ID);
            assert_eq!(entry.id(), expected_id);
            found_hello |= ptr::eq(entry, TEST_STR_1) && entry.as_c_str() == c"hello";
            found_world |= ptr::eq(entry, TEST_STR_2) && entry.as_c_str() == c"world";
        }
        assert!(found_hello && found_world);
        // SAFETY: Same binary-wide `__fxt_interned_string_table` linkage, relocation, immutability,
        // and non-ASan layout guarantees as above.
        assert_eq!(unsafe { InternedString::iter_section() }.rev().count(), len);

        let p1 = ptr::from_ref(TEST_STR_1).addr() as isize;
        let p2 = ptr::from_ref(TEST_STR_2).addr() as isize;
        assert_eq!(
            (TEST_STR_2.id() as isize) - (TEST_STR_1.id() as isize),
            (p2 - p1) / (size_of::<InternedString>() as isize),
        );
    }

    #[cfg(all(
        debug_assertions,
        panic = "unwind",
        any(target_os = "fuchsia", target_os = "linux"),
    ))]
    #[test]
    #[should_panic(expected = "__fxt_interned_string_table")]
    fn test_id_panics_in_debug_for_out_of_section_entry() {
        static OUT_OF_SECTION: InternedString = InternedString::from_c_str(c"not.in.section");
        let _ = OUT_OF_SECTION.id();
    }

    #[test]
    fn test_iter_raw_section_bounds_and_traits() {
        static ENTRIES: [InternedString; 3] = [
            InternedString::from_c_str(c"alpha"),
            InternedString::from_c_str(c"beta"),
            InternedString::from_c_str(c"gamma"),
        ];

        for (start, stop) in [(0, 0), (0x1000, 0x1000), (0x2000, 0x1000)] {
            // SAFETY: `stop <= start`, so `iter_raw_section` returns an empty iterator without
            // dereferencing any memory.
            let mut empty = unsafe { iter_raw_section(start, stop) };
            assert_eq!(empty.len(), 0);
            assert!(empty.next().is_none());
            assert!(empty.next_back().is_none());
        }

        #[cfg(any(target_os = "fuchsia", target_os = "linux"))]
        {
            // SAFETY: Zero-sized `[InternedString; 0]` induces LLD to emit the empty
            // `__fxt_empty_test_section` output section without adding any entries.
            #[unsafe(link_section = "__fxt_empty_test_section")]
            #[used]
            static EMPTY_TEST_SECTION_ANCHOR: [InternedString; 0] = [];
            // SAFETY: Synthesized by LLD for `__fxt_empty_test_section` induced by
            // `EMPTY_TEST_SECTION_ANCHOR` above; `[u8; 0]` claims no dereferenceable bytes or
            // alignment > 1.
            unsafe extern "C" {
                #[link_name = "__start___fxt_empty_test_section"]
                static EMPTY_TEST_START: [u8; 0];
                #[link_name = "__stop___fxt_empty_test_section"]
                static EMPTY_TEST_STOP: [u8; 0];
            }
            core::hint::black_box(&raw const EMPTY_TEST_SECTION_ANCHOR);
            let empty_start = core::hint::black_box((&raw const EMPTY_TEST_START).addr());
            let empty_stop = core::hint::black_box((&raw const EMPTY_TEST_STOP).addr());
            assert_ne!(empty_start, 0);
            assert_eq!(empty_start, empty_stop);
            // SAFETY: `empty_start == empty_stop`, so `iter_raw_section` yields an empty iterator.
            assert_eq!(unsafe { iter_raw_section(empty_start, empty_stop) }.len(), 0);
        }

        let start_addr = ENTRIES.as_ptr().expose_provenance();
        let stop_addr = start_addr + size_of_val(&ENTRIES);
        // SAFETY: `ENTRIES` is an immutable `'static` array of 3 initialized `InternedString`
        // values with exposed provenance across `[start_addr, stop_addr)`.
        let mut iter = unsafe { iter_raw_section(start_addr, stop_addr) };
        assert_eq!(iter.len(), 3);
        assert_eq!(iter.size_hint(), (3, Some(3)));
        assert_eq!(iter.next().map(InternedString::as_c_str), Some(c"alpha"));
        assert_eq!(iter.next_back().map(InternedString::as_c_str), Some(c"gamma"));
        assert_eq!(iter.len(), 1);
        assert_eq!(iter.next().map(InternedString::as_c_str), Some(c"beta"));
        assert!(iter.next().is_none());
        assert!(iter.next_back().is_none());
    }

    #[cfg(panic = "unwind")]
    #[test]
    #[should_panic(expected = "non-null")]
    fn test_iter_raw_section_panics_on_null_start() {
        // SAFETY: `start_addr == 0` falsifies `iter_raw_section`'s `start_addr != 0` precondition
        // guard, so its `# Safety` implication holds vacuously.
        let _ = unsafe { iter_raw_section(0, size_of::<InternedString>()) };
    }

    #[cfg(panic = "unwind")]
    #[test]
    #[should_panic(expected = "misaligned")]
    fn test_iter_raw_section_panics_on_misaligned_start() {
        assert!(align_of::<InternedString>() > 1);
        // SAFETY: `start_addr == 1` is not aligned to `align_of::<InternedString>()`, falsifying
        // `iter_raw_section`'s alignment guard so its `# Safety` implication holds vacuously.
        let _ = unsafe { iter_raw_section(1, 1 + size_of::<InternedString>()) };
    }

    #[cfg(panic = "unwind")]
    #[test]
    #[should_panic(expected = "not a multiple")]
    fn test_iter_raw_section_panics_on_non_multiple_byte_len() {
        let start = align_of::<InternedString>();
        assert!(size_of::<InternedString>() > 1);
        // SAFETY: `stop_addr - start_addr == 1` is not a multiple of `size_of::<InternedString>()`,
        // falsifying `iter_raw_section`'s stride guard so its `# Safety` implication holds
        // vacuously.
        let _ = unsafe { iter_raw_section(start, start + 1) };
    }

    #[test]
    fn test_symbol_name_matching() {
        // SAFETY: `TEST_STR_1` exports this exact Itanium C++ ABI symbol with type
        // `InternedString` (`#[repr(transparent)]` over `*const u8`) and `'static` storage.
        unsafe extern "C" {
            #[link_name = concat!(
                "_ZN3fxt8internal21InternedStringStorageIJ",
                "Lc104ELc101ELc108ELc108ELc111EEE15interned_stringE"
            )]
            static EXPECTED_SYMBOL: InternedString;
        }

        assert_eq!(ptr::from_ref(TEST_STR_1).addr(), (&raw const EXPECTED_SYMBOL).addr());
    }
}
