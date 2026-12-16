// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <zircon/assert.h>
#include <zircon/compiler.h>

#ifdef ZX_PANIC_LIBCPP_VERBOSE_ABORT_ALIAS
#include <__verbose_abort>  // libc++ internal
#endif

extern "C" __EXPORT __NO_RETURN __PRINTFLIKE(1, 2) void __zx_panic(const char* format, ...) {
#ifdef ZX_PANIC_LIBCPP_VERBOSE_ABORT_ALIAS
  // The libc++ headers generate calls to std::__libcpp_verbose_abort, which
  // has the same signature and semantics as __zx_panic.  Within libc, make it a
  // hidden alias for __zx_panic rather than using a separate definition from
  // libc++.a (which some variants of libc can't use).  It's weak so that a
  // program statically linked with libc can still supply its own definition.
  // The symbolic constraint and %c modifier make the compiler supply each
  // symbol name, so the C++ name mangling isn't hard-coded here.  This emits
  // only assembler directives.
#ifdef __aarch64__
#define SYMBOL_CONSTRAINT "S"
#else
#define SYMBOL_CONSTRAINT "s"
#endif
  __asm__(
      ".weak %c0\n"
      ".hidden %c0\n"
      "%c0 = %c1\n"
      :
      : SYMBOL_CONSTRAINT(&std::__libcpp_verbose_abort), SYMBOL_CONSTRAINT(&__zx_panic));
#undef SYMBOL_CONSTRAINT
#endif

  va_list args;
  va_start(args, format);
  vfprintf(stderr, format, args);
  va_end(args);

  // The format string is not required to have \n on the end in order to avoid a run-on line.  While
  // some implementations below don't need this \n for the output to look correct, some do, so we
  // add the \n here.
  fprintf(stderr, "\n");

  // This fflush(nullptr) will ensure that any data written to stderr above is flushed out of this
  // process (in addition to the usual flushing of stdout and other FILE(s)).  This includes
  // flushing out of this process any data buffered below writev() layer (canonically the syscall
  // layer) but above the process boundary (where buffering can exist since writev() isn't actually
  // the syscall layer).  See also __fflush_unlocked() calling f->write(f, 0, 0), and
  // Debuglog::Writev() noticing the vector entry with buffer nullptr and capacity 0, which will
  // ensure the vfprintf(stderr, ...) above is output (without relying on the \n above, fwiw).
  fflush(nullptr);

  // This typically will trigger a stack crawl (performed by a different process).
  abort();
}
