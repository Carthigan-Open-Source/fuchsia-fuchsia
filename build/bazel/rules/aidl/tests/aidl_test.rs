// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[test]
fn aidl_rust_bindings_work() {
    assert_eq!(test_pkg::aidl::test::pkg::ITestService::VERSION, "2");
    assert_eq!(
        test_pkg::aidl::test::pkg::ITestService::HASH,
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
    );
    assert_eq!(test_pkg::aidl::test::pkg::ITestService::STABILITY, "vintf");
    assert!(test_pkg::aidl::test::pkg::ITestService::STRUCTURED);
    assert_eq!(test_pkg::aidl::test::pkg::ITestService::ITestService_marker(), 42);
    assert_eq!(test_pkg::mangled::ChildParcelable_marker(), 42);
    assert_eq!(custom_rust_crate::aidl::test::pkg::ITestService::ITestService_marker(), 42);
    assert_eq!(test_extuse::aidl::test::extuse::IExtService::VERSION, "1");
    assert_eq!(test_extuse::aidl::test::extuse::IExtService::IExtService_marker(), 42);
}
