// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/ubsan-custom/handlers.h>
#include <stdarg.h>

// This (via <lib/ubsan-custom/handlers.h>) defines the custom ubsan runtime
// for an embedder written in Rust.  The ubsan:: functions below forward to the
// functions that the ubsan_custom::runtime! macro defines in terms of the
// embedder's implementation of the ubsan_custom::Runtime trait: see src/lib.rs.

extern "C" {

// The Rust side's SourceLocation is generated from this one by bindgen.
void ubsan_custom_report_start(const char* check, const ubsan::SourceLocation* loc, void* caller,
                               void* frame);
void ubsan_custom_report_end();
void ubsan_custom_vprintf(const char* fmt, va_list args);

}  // extern "C"

ubsan::Report::Report(const char* check, const ubsan::SourceLocation& loc,  //
                      void* caller, void* frame) {
  ubsan_custom_report_start(check, &loc, caller, frame);
}

ubsan::Report::~Report() { ubsan_custom_report_end(); }

void ubsan::VPrintf(const char* fmt, va_list args) { ubsan_custom_vprintf(fmt, args); }
