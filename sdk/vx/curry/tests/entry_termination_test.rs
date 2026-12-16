// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host unit tests verifying `#[curry::component_main(startup)]` exit-code
//! dispatch via the local `Termination` trait across `()`, `Result<(), E>`,
//! aliased `Result` types, and `-> !` under `#![forbid(unsafe_code)]`.
#![forbid(unsafe_code)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use vx_std::MockExit;

fn run_entry(f: fn() -> !) -> i32 {
    let payload = catch_unwind(AssertUnwindSafe(f)).expect_err("entry must call exit");
    payload.downcast_ref::<MockExit>().expect("panic payload must be MockExit").0
}

mod entry_unit {
    #[curry::component_main(startup)]
    fn main() {}
}

mod entry_ok {
    #[curry::component_main(startup)]
    fn main() -> Result<(), i32> {
        Ok(())
    }
}

mod entry_err {
    #[curry::component_main(startup)]
    fn main() -> ::core::result::Result<(), i32> {
        Err(-7)
    }
}

mod entry_alias {
    type MyResult = Result<(), &'static str>;

    #[curry::component_main(startup)]
    fn main() -> MyResult {
        Err("boom")
    }
}

mod entry_never {
    #[curry::component_main(startup)]
    fn main() -> ! {
        vx_std::process::exit(42)
    }
}

#[test]
fn termination_exit_codes() {
    assert_eq!(run_entry(entry_unit::__vx_component_main), 0);
    assert_eq!(run_entry(entry_ok::__vx_component_main), 0);
    assert_eq!(run_entry(entry_err::__vx_component_main), 1);
    assert_eq!(run_entry(entry_alias::__vx_component_main), 1);
    assert_eq!(run_entry(entry_never::__vx_component_main), 42);
}
