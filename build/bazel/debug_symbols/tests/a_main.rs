// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub fn say_hello() -> &'static str {
    "Hello, Rust!"
}

#[track_caller]
fn caller_file() -> &'static str {
    std::panic::Location::caller().file()
}

fn main() {
    println!("{} ({}, {})", say_hello(), file!(), caller_file());
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_hello() {
        assert_eq!("Hello, Rust!", say_hello());
    }
}
