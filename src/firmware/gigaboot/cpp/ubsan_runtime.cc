// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/ubsan-custom/handlers.h>
#include <stdarg.h>
#include <stdio.h>
#include <zircon/assert.h>

// This (via <lib/ubsan-custom/handlers.h>) defines the custom ubsan runtime
// for the EFI environment.  The ubsan:: functions below handle the details
// specific to the environment: how to print and how to panic.  Unlike in phys,
// there are no boot options here to consult, so a failure is always fatal.

ubsan::Report::Report(const char* check, const ubsan::SourceLocation& loc,  //
                      void* caller, void* frame) {
  if (loc.column == 0) {
    printf(
        "%s:%u: *** "
        "UndefinedBehaviorSanitizer CHECK FAILED *** %s (PC=%p, FP=%p)\n",
        loc.filename, loc.line, check, caller, frame);
  } else {
    printf(
        "%s:%u:%u: *** "
        "UndefinedBehaviorSanitizer CHECK FAILED *** %s (PC=%p, FP=%p)\n",
        loc.filename, loc.line, loc.column, check, caller, frame);
  }
}

// **Note:** //tools/testing/tefmocheck/string_in_log_check.go matches this
// exact fragment in console logs to flag reports that should not be ignored.
// So however this message changes, make sure that this fragment remains
// identical to the precise string tefmocheck matches.
#define SUMMARY_TEXT "SUMMARY: UndefinedBehaviorSanitizer"

ubsan::Report::~Report() { ZX_PANIC("*** " SUMMARY_TEXT " ERRORS! Emergency crash! ***"); }

// This just prefixes each line with *** to look similar to the header and
// footer messages.
void ubsan::VPrintf(const char* fmt, va_list args) {
  printf("*** ");
  vprintf(fmt, args);
}
