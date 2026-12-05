// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::fs::OpenOptions;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};

const BLOCK_SIZE: usize = 512;
const EXPECTED_DEVICE_SIZE: u64 = 16 * BLOCK_SIZE as u64;
const INITIAL_FILL: u8 = 0xa5;
const WRITTEN_FILL: u8 = 0x5a;
const WRITE_OFFSET: u64 = 2 * BLOCK_SIZE as u64;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    assert_eq!(args.last().map(String::as_str), Some("/device/block"));

    match args.get(1).map(String::as_str) {
        Some("--exit-code") => {
            let code: i32 = args
                .get(2)
                .expect("missing exit code argument")
                .parse()
                .expect("invalid exit code");
            std::process::exit(code);
        }
        Some("--verify-io") => {
            assert_eq!(
                args,
                vec![
                    "/pkg/bin/block_adapter_test_child",
                    "--verify-io",
                    "extra-arg",
                    "/device/block",
                ]
            );

            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/device/block")
                .expect("open /device/block failed");
            assert_eq!(file.metadata().expect("metadata failed").len(), EXPECTED_DEVICE_SIZE);

            let mut read_buf = [0u8; BLOCK_SIZE];
            file.read_exact(&mut read_buf).expect("read_exact failed");
            assert_eq!(read_buf, [INITIAL_FILL; BLOCK_SIZE]);

            file.seek(SeekFrom::Start(WRITE_OFFSET)).expect("seek failed");
            file.write_all(&[WRITTEN_FILL; BLOCK_SIZE]).expect("write_all failed");
            file.sync_all().expect("sync_all failed");

            let unaligned_err = file.write(&[1, 2, 3]).expect_err("unaligned write should fail");
            assert_eq!(unaligned_err.kind(), std::io::ErrorKind::InvalidInput);
        }
        other => panic!("unexpected mode argument: {other:?}, args: {args:?}"),
    }
}
