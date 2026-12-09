// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Runtime assertion macros that outline panic formatting and operand capture.
//!
//! Standard [`core::assert!`] and [`core::debug_assert!`] construct [`core::fmt::Arguments`]
//! inline in the caller's stack frame whenever format arguments are present, and standard
//! [`core::assert_eq!`] / [`core::assert_ne!`] / [`core::debug_assert_eq!`] /
//! [`core::debug_assert_ne!`] pass `&left` and `&right` to `core::panicking::assert_failed`. Even
//! though the panic functions themselves are `#[cold]` and `#[inline(never)]`, materializing
//! `fmt::Arguments` and taking addresses of local operands in the caller reserves stack slots
//! (including SafeStack unsafe-stack frames on x86_64) and extra callee-saved registers across the
//! hot path of the enclosing function.
//!
//! [`assert!`] and [`debug_assert!`] move formatted [`core::panic!`] invocations into a `#[cold]`
//! `#[inline(never)]` helper closure that captures values by move/copy, keeping caller stack
//! frames minimal while preserving `const`-context support for unformatted assertions.
//! [`assert_eq!`], [`assert_ne!`], [`debug_assert_eq!`], and [`debug_assert_ne!`] similarly
//! capture `Copy` operands by value (falling back to references for non-`Copy` or `!Sized` types)
//! and outline panic formatting into `#[cold]` `#[inline(never)]` helpers.

/// Comparison operator for [`__assert_eq_failed_inner`].
#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum __AssertKind {
    Eq,
    Ne,
}

/// Wrapper used with autoref specialization so [`assert_eq!`] / [`assert_ne!`] capture `Copy`
/// operands by value (avoiding caller stack / SafeStack address-taking spills) and non-`Copy` or
/// `!Sized` operands by reference.
#[doc(hidden)]
pub struct __AssertArg<'a, T: ?Sized>(pub &'a T);

impl<T: ?Sized> Clone for __AssertArg<'_, T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized> Copy for __AssertArg<'_, T> {}

#[doc(hidden)]
pub trait __AssertCaptureCopy {
    type Captured;
    fn __capture(self) -> Self::Captured;
}

impl<T: Copy> __AssertCaptureCopy for &__AssertArg<'_, T> {
    type Captured = T;
    #[inline(always)]
    fn __capture(self) -> T {
        *self.0
    }
}

#[doc(hidden)]
pub trait __AssertCaptureRef<'a> {
    type Captured: 'a;
    fn __capture(self) -> Self::Captured;
}

impl<'a, T: ?Sized> __AssertCaptureRef<'a> for __AssertArg<'a, T> {
    type Captured = &'a T;
    #[inline(always)]
    fn __capture(self) -> &'a T {
        self.0
    }
}

/// Out-of-line cold entry point for formatted assertion failures.
///
/// The closure `f` has return type `()` (via a trailing `;` after `core::panic!`) rather than `!`
/// so `rustc` does not mark the closure itself `cold`, allowing LLVM to inline `f` directly into
/// this single `#[cold]` `#[inline(never)]` instantiation without an extra trampoline frame.
#[doc(hidden)]
#[cold]
#[inline(never)]
pub fn __assert_failed<F: FnOnce()>(f: F) -> ! {
    f();
    core::unreachable!()
}

/// Non-generic cold panic formatter shared by [`assert_eq!`] and [`assert_ne!`] to avoid
/// duplicating panic format strings across monomorphizations.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[track_caller]
pub fn __assert_eq_failed_inner(
    kind: __AssertKind,
    left: &dyn core::fmt::Debug,
    right: &dyn core::fmt::Debug,
    args: Option<core::fmt::Arguments<'_>>,
) -> ! {
    let op = match kind {
        __AssertKind::Eq => "==",
        __AssertKind::Ne => "!=",
    };
    match args {
        Some(args) => core::panic!(
            "assertion `left {op} right` failed: {args}\n  left: {left:?}\n right: {right:?}"
        ),
        None => {
            core::panic!("assertion `left {op} right` failed\n  left: {left:?}\n right: {right:?}")
        }
    }
}

/// Out-of-line cold entry point for unformatted [`assert_eq!`] failures.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[track_caller]
pub fn __assert_eq_failed<L: core::fmt::Debug, R: core::fmt::Debug>(left: L, right: R) -> ! {
    __assert_eq_failed_inner(__AssertKind::Eq, &left, &right, None)
}

/// Out-of-line cold entry point for unformatted [`assert_ne!`] failures.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[track_caller]
pub fn __assert_ne_failed<L: core::fmt::Debug, R: core::fmt::Debug>(left: L, right: R) -> ! {
    __assert_eq_failed_inner(__AssertKind::Ne, &left, &right, None)
}

#[doc(hidden)]
#[macro_export]
macro_rules! __assert_outlined {
    ($cond:expr, $($arg:tt)+) => {
        if {
            let __cond: ::core::primitive::bool = $cond;
            !__cond
        } {
            $crate::__assert_failed(move || {
                ::core::panic!($($arg)+);
            });
        }
    };
}

/// Asserts that a boolean expression is `true` at runtime, outlining formatted panic construction
/// into a `#[cold]` `#[inline(never)]` helper.
///
/// Unformatted assertions (`assert!(cond)` and `assert!(cond, "plain literal")`) delegate to
/// [`core::assert!`] so they remain usable in `const` contexts (`const fn` and `const { ... }`).
/// Formatted assertions (`assert!(cond, "x = {x}")` and `assert!(cond, "x = {}", x)`) outline the
/// [`core::fmt::Arguments`] construction so caller stack frames do not reserve stack slots or
/// callee-saved registers for formatting on the non-panicking path.
#[macro_export]
macro_rules! assert {
    ($cond:expr $(,)?) => {
        ::core::assert!($cond)
    };
    ($cond:expr, $msg:literal $(,)?) => {
        $crate::__assert_literal!(($crate), ($cond), $msg)
    };
    ($cond:expr, $($arg:tt)+) => {
        $crate::__assert_outlined!($cond, $($arg)+)
    };
}

/// Asserts that a boolean expression is `true` at runtime when `cfg(debug_assertions)` is enabled,
/// outlining formatted panic construction into a `#[cold]` `#[inline(never)]` helper.
///
/// Like [`core::debug_assert!`], the condition and format arguments are always type-checked even
/// when `debug_assertions` are disabled.
#[macro_export]
macro_rules! debug_assert {
    ($($arg:tt)*) => {
        if ::core::cfg!(debug_assertions) {
            $crate::assert!($($arg)*);
        }
    };
}

/// Asserts that two expressions are equal (`==`) at runtime, capturing `Copy` operands by value
/// and outlining panic formatting into a `#[cold]` `#[inline(never)]` helper.
///
/// Non-`Copy` and `!Sized` operands are borrowed without moving. Differences from
/// [`core::assert_eq!`] due to outlining and autoref specialization:
///
/// - Large `Copy` operands are copied by value into the cold path; compare by reference
///   (`assert_eq!(&a, &b)`) when stack footprint matters.
/// - Formatted invocations evaluate inside a `move ||` closure while `$left`/`$right` borrows are
///   active, so referencing a non-`Copy` operand (or `Drop`-temporary owner like `RefCell`) in
///   both the comparison and format arguments fails borrow-checking, and formatted invocations
///   report the macro site rather than propagating an enclosing `#[track_caller]`.
/// - Autoref specialization checks `Copy` eagerly on unconstrained inference variables (e.g.,
///   `let mut opt = None; assert_eq!(opt, None); opt = Some(non_copy);`); add a type annotation or
///   call [`core::assert_eq!`] in those cases.
#[macro_export]
macro_rules! assert_eq {
    ($left:expr, $right:expr $(,)?) => {{
        match (&$left, &$right) {
            (left_val, right_val) => {
                if !(*left_val == *right_val) {
                    #[allow(unused_imports)]
                    use $crate::{__AssertCaptureCopy as _, __AssertCaptureRef as _};
                    // Reborrow inside the cold branch (matching `core::assert_eq!`) so the borrow
                    // slot stays uninitialized on the fast path in unoptimized builds.
                    let __left = (&$crate::__AssertArg(&*left_val)).__capture();
                    let __right = (&$crate::__AssertArg(&*right_val)).__capture();
                    $crate::__assert_eq_failed(__left, __right);
                }
            }
        }
    }};
    ($left:expr, $right:expr, $($arg:tt)+) => {{
        match (&$left, &$right) {
            (left_val, right_val) => {
                if !(*left_val == *right_val) {
                    #[allow(unused_imports)]
                    use $crate::{__AssertCaptureCopy as _, __AssertCaptureRef as _};
                    let __left = (&$crate::__AssertArg(&*left_val)).__capture();
                    let __right = (&$crate::__AssertArg(&*right_val)).__capture();
                    $crate::__assert_failed(move || {
                        $crate::__assert_eq_failed_inner(
                            $crate::__AssertKind::Eq,
                            &__left,
                            &__right,
                            ::core::option::Option::Some(::core::format_args!($($arg)+)),
                        );
                    });
                }
            }
        }
    }};
}

/// Asserts that two expressions are not equal (`!=`) at runtime, capturing `Copy` operands by
/// value and outlining panic formatting into a `#[cold]` `#[inline(never)]` helper.
///
/// Non-`Copy` and `!Sized` operands are borrowed without moving. See [`assert_eq!`] for the
/// outlining and autoref-specialization caveats compared to [`core::assert_ne!`].
#[macro_export]
macro_rules! assert_ne {
    ($left:expr, $right:expr $(,)?) => {{
        match (&$left, &$right) {
            (left_val, right_val) => {
                if *left_val == *right_val {
                    #[allow(unused_imports)]
                    use $crate::{__AssertCaptureCopy as _, __AssertCaptureRef as _};
                    let __left = (&$crate::__AssertArg(&*left_val)).__capture();
                    let __right = (&$crate::__AssertArg(&*right_val)).__capture();
                    $crate::__assert_ne_failed(__left, __right);
                }
            }
        }
    }};
    ($left:expr, $right:expr, $($arg:tt)+) => {{
        match (&$left, &$right) {
            (left_val, right_val) => {
                if *left_val == *right_val {
                    #[allow(unused_imports)]
                    use $crate::{__AssertCaptureCopy as _, __AssertCaptureRef as _};
                    let __left = (&$crate::__AssertArg(&*left_val)).__capture();
                    let __right = (&$crate::__AssertArg(&*right_val)).__capture();
                    $crate::__assert_failed(move || {
                        $crate::__assert_eq_failed_inner(
                            $crate::__AssertKind::Ne,
                            &__left,
                            &__right,
                            ::core::option::Option::Some(::core::format_args!($($arg)+)),
                        );
                    });
                }
            }
        }
    }};
}

/// Asserts that two expressions are equal (`==`) at runtime when `cfg(debug_assertions)` is
/// enabled, capturing `Copy` operands by value and outlining panic formatting into a `#[cold]`
/// `#[inline(never)]` helper.
///
/// Like [`core::debug_assert_eq!`], the operands and format arguments are always type-checked even
/// when `debug_assertions` are disabled.
#[macro_export]
macro_rules! debug_assert_eq {
    ($($arg:tt)*) => {
        if ::core::cfg!(debug_assertions) {
            $crate::assert_eq!($($arg)*);
        }
    };
}

/// Asserts that two expressions are not equal (`!=`) at runtime when `cfg(debug_assertions)` is
/// enabled, capturing `Copy` operands by value and outlining panic formatting into a `#[cold]`
/// `#[inline(never)]` helper.
///
/// Like [`core::debug_assert_ne!`], the operands and format arguments are always type-checked even
/// when `debug_assertions` are disabled.
#[macro_export]
macro_rules! debug_assert_ne {
    ($($arg:tt)*) => {
        if ::core::cfg!(debug_assertions) {
            $crate::assert_ne!($($arg)*);
        }
    };
}

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};

    #[derive(Debug, PartialEq, Eq)]
    struct NonCopy(u32);

    const fn const_assertions(val: usize) -> usize {
        assert!(val > 0);
        assert!(val > 1, "plain const message");
        assert!(val > 2, "const message with {{escaped}} braces and \u{1F980}");
        debug_assert!(val > 3);
        debug_assert!(val > 4, "plain const debug message");
        val
    }

    const CONST_CHECK: usize = const_assertions(5);

    #[test]
    fn passing_assertions() {
        assert_eq!(CONST_CHECK, 5);

        let status: Result<(), i32> = Ok(());
        assert!(status.is_ok());
        assert!(status.is_ok(),);
        assert!(status.is_ok(), "plain literal");
        assert!(status.is_ok(), "plain literal trailing comma",);
        assert!(status.is_ok(), "positional {:?}", status);
        assert!(status.is_ok(), "inline {status:?}");
        assert!(status.is_ok(), "named {val:?}", val = status);

        debug_assert!(status.is_ok());
        debug_assert!(status.is_ok(), "debug {:?}", status);
        debug_assert!(status.is_ok(), "debug inline {status:?}");
    }

    #[test]
    fn format_args_not_evaluated_when_passing() {
        let eval_count = Cell::new(0);
        let side_effect = || {
            eval_count.set(eval_count.get() + 1);
            42
        };
        assert!(true, "should not evaluate {}", side_effect());
        debug_assert!(true, "should not evaluate {}", side_effect());
        assert_eq!(eval_count.get(), 0);
    }

    #[test]
    fn non_copy_and_mutable_borrows_remain_usable_after_assert() {
        let item = NonCopy(7);
        assert!(item.0 == 7, "unexpected item {:?}", item);
        debug_assert!(item.0 == 7, "unexpected item {item:?}");
        assert_eq!(item.0, 7);

        let mut value = NonCopy(10);
        let borrow = &mut value;
        assert!(borrow.0 == 10, "unexpected borrow {:?}", borrow);
        borrow.0 = 20;
        assert_eq!(value.0, 20);

        // Temporary borrows created in the condition must drop before the panic closure runs.
        let cell = RefCell::new(3u32);
        assert!(*cell.borrow() == 3, "cell was {}", *cell.borrow());
    }

    #[test]
    #[should_panic(expected = "assertion failed: false")]
    fn assert_no_message_panics() {
        assert!(false);
    }

    #[test]
    #[should_panic(expected = "plain failure with {braces} and 🦀")]
    fn assert_plain_literal_panics() {
        assert!(false, "plain failure with {{braces}} and \u{1F980}");
    }

    #[test]
    #[should_panic(expected = "KernelStack::teardown returned Err(-22)")]
    fn assert_positional_format_panics() {
        let result: Result<(), i32> = Err(-22);
        assert!(result.is_ok(), "KernelStack::teardown returned {:?}", result);
    }

    #[test]
    #[should_panic(expected = "Bad Address 0x0000000000001234")]
    fn assert_inline_capture_format_panics() {
        let addr: u64 = 0x1234;
        assert!(addr == 0, "Bad Address {addr:#018x}");
    }

    #[test]
    #[should_panic(expected = r"raw 0x2a and \0x2a")]
    fn assert_raw_and_escaped_backslash_format_panics() {
        let val: u32 = 0x2a;
        assert!(val == 0, "raw {val:#x} and \\{val:#x}");
    }

    #[test]
    fn passing_eq_and_ne_assertions() {
        let a: u64 = 42;
        let b: u64 = 99;
        assert_eq!(a, 42);
        assert_eq!(a, 42,);
        assert_eq!(a, 42, "plain literal");
        assert_eq!(a, 42, "plain literal trailing comma",);
        assert_eq!(a, 42, "formatted {a:#x}");
        assert_eq!(a, 42, "named {v}", v = a);
        assert_ne!(a, b);
        assert_ne!(a, b,);
        assert_ne!(a, b, "formatted {a} != {b}");

        debug_assert_eq!(a, 42);
        debug_assert_eq!(a, 42, "debug {a}");
        debug_assert_ne!(a, b);
        debug_assert_ne!(a, b, "debug {a} != {b}");

        // Non-Copy values must be borrowed (not moved) and remain usable afterward.
        let left = NonCopy(7);
        let right = NonCopy(7);
        let other = NonCopy(8);
        assert_eq!(left, right);
        assert_eq!(left, right, "extra {a}");
        assert_ne!(left, other);
        assert_ne!(left, other, "extra {b}");
        assert_eq!(left.0, 7);
        assert_eq!(right.0, 7);
        assert_eq!(other.0, 8);

        // Mutable references remain usable afterward.
        let mut val = NonCopy(10);
        let r = &mut val;
        assert_eq!(r, &mut NonCopy(10));
        r.0 = 20;
        assert_eq!(val.0, 20);

        // Unsized place expressions (`*str_ref`) and heterogeneous `PartialEq`.
        let s: &str = "hello";
        assert_eq!(*s, *"hello");
        let slice: &[u8] = &[1, 2];
        assert_eq!(slice, [1u8, 2]);
        let opt: Option<u32> = None;
        assert_eq!(opt, None);
    }

    #[test]
    fn eq_ne_operands_evaluated_once_and_format_args_lazy() {
        let eval_left = Cell::new(0);
        let eval_right = Cell::new(0);
        let eval_msg = Cell::new(0);
        let next = |c: &Cell<u32>| {
            c.set(c.get() + 1);
            c.get()
        };

        assert_eq!(next(&eval_left), next(&eval_right), "msg {}", next(&eval_msg));
        assert_eq!(eval_left.get(), 1);
        assert_eq!(eval_right.get(), 1);
        assert_eq!(eval_msg.get(), 0);

        assert_ne!(next(&eval_left), 99, "msg {}", next(&eval_msg));
        assert_eq!(eval_left.get(), 2);
        assert_eq!(eval_msg.get(), 0);
    }

    #[test]
    fn eq_ne_generic_without_copy_bound() {
        fn check_eq<T: PartialEq + core::fmt::Debug>(x: T, y: T) {
            assert_eq!(x, y);
            assert_eq!(x, y, "generic");
        }
        fn check_ne<T: PartialEq + core::fmt::Debug>(x: T, y: T) {
            assert_ne!(x, y);
            assert_ne!(x, y, "generic");
        }
        check_eq(NonCopy(1), NonCopy(1));
        check_ne(NonCopy(1), NonCopy(2));
        check_eq(5u32, 5u32);
        check_ne(5u32, 6u32);
    }

    #[test]
    #[should_panic(expected = "assertion `left == right` failed\n  left: 1\n right: 2")]
    fn assert_eq_copy_panics() {
        assert_eq!(1u32, 2u32);
    }

    #[test]
    #[should_panic(expected = "assertion `left == right` failed: ctx 0x2a\n\
                    \x20 left: NonCopy(1)\n\
                    \x20right: NonCopy(2)")]
    fn assert_eq_non_copy_formatted_panics() {
        let ctx: u32 = 0x2a;
        assert_eq!(NonCopy(1), NonCopy(2), "ctx {ctx:#x}");
    }

    #[test]
    #[should_panic(expected = "assertion `left != right` failed\n  left: 7\n right: 7")]
    fn assert_ne_copy_panics() {
        assert_ne!(7u32, 7u32);
    }

    #[test]
    #[should_panic(expected = "assertion `left != right` failed: dup 7\n  left: 7\n right: 7")]
    fn assert_ne_formatted_panics() {
        let v = 7u32;
        assert_ne!(v, 7u32, "dup {v}");
    }

    #[test]
    fn autoref_specialization_captures_copy_by_value_and_non_copy_by_ref() {
        use crate::{__AssertArg, __AssertCaptureCopy as _, __AssertCaptureRef as _};

        fn assert_same_type<T>(_: T, _: T) {}

        fn check_generic_copy<T: Copy>(x: T, expected: T) {
            assert_same_type((&__AssertArg(&x)).__capture(), expected);
        }

        fn check_generic_ref<T>(x: &T) {
            assert_same_type((&__AssertArg(x)).__capture(), x);
        }

        let copy_val: u64 = 42;
        assert_same_type((&__AssertArg(&copy_val)).__capture(), 0u64);

        let non_copy = NonCopy(7);
        assert_same_type((&__AssertArg(&non_copy)).__capture(), &non_copy);

        let non_copy_ref: &NonCopy = &non_copy;
        assert_same_type((&__AssertArg(&non_copy_ref)).__capture(), non_copy_ref);

        let mut mut_non_copy = NonCopy(10);
        let mut_ref: &mut NonCopy = &mut mut_non_copy;
        // `&mut T` is not `Copy`, so it is captured as `&&mut T`.
        assert_same_type::<&&mut NonCopy>((&__AssertArg(&mut_ref)).__capture(), &mut_ref);

        let s: &str = "hello";
        assert_same_type::<&str>((&__AssertArg(s)).__capture(), s);

        check_generic_copy(copy_val, 0u64);
        check_generic_ref(&copy_val);
        check_generic_ref(&non_copy);
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn assert_eq_ne_panic_reports_caller_location() {
        use std::boxed::Box;
        use std::string::String;
        use std::sync::{Arc, Mutex};
        use std::{panic, thread};

        let target_thread = thread::current().id();
        let loc: Arc<Mutex<Option<(String, u32)>>> = Arc::new(Mutex::new(None));
        let loc_hook = Arc::clone(&loc);
        let prev = Arc::new(panic::take_hook());
        let prev_for_hook = Arc::clone(&prev);
        let prev_for_guard = Arc::clone(&prev);
        let _restore = crate::defer(move || {
            if !thread::panicking() {
                panic::set_hook(Box::new(move |info| prev_for_guard(info)));
            }
        });
        panic::set_hook(Box::new(move |info| {
            if thread::current().id() == target_thread {
                if let Some(l) = info.location() {
                    *loc_hook.lock().unwrap() = Some((String::from(l.file()), l.line()));
                }
            } else {
                prev_for_hook(info);
            }
        }));

        let capture_panic_line = |f: fn()| -> (String, u32) {
            let res = panic::catch_unwind(f);
            assert!(res.is_err());
            loc.lock().unwrap().take().expect("panic should carry location")
        };

        let expected_eq = line!() + 1;
        let actual_eq = capture_panic_line(|| assert_eq!(1u32, 2u32));

        let expected_eq_fmt = line!() + 1;
        let actual_eq_fmt = capture_panic_line(|| assert_eq!(1u32, 2u32, "msg {}", 3));

        let expected_ne = line!() + 1;
        let actual_ne = capture_panic_line(|| assert_ne!(1u32, 1u32));

        let expected_ne_fmt = line!() + 1;
        let actual_ne_fmt = capture_panic_line(|| assert_ne!(1u32, 1u32, "msg {}", 3));

        drop(_restore);

        for ((file, line), expected_line) in [
            (actual_eq, expected_eq),
            (actual_eq_fmt, expected_eq_fmt),
            (actual_ne, expected_ne),
            (actual_ne_fmt, expected_ne_fmt),
        ] {
            assert!(file.ends_with("assert.rs"));
            assert_eq!(line, expected_line);
        }
    }
}
