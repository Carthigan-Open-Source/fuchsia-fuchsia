// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::fs::File;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::fd::FromRawFd as _;

fn main() {
    // SAFETY: fd 3 is a Zircon stream socket passed by the Fuchsia test harness via numbered_handles.
    let mut stream = unsafe { File::from_raw_fd(3) };
    writeln!(stream, "READY").expect("send READY");
    stream.flush().expect("flush READY");

    let mut reader = BufReader::new(stream.try_clone().expect("clone control stream"));
    let mut line = String::new();
    while reader.read_line(&mut line).expect("read command") > 0 {
        let cmd = line.trim_end_matches(['\r', '\n']);
        let mut parts = cmd.splitn(3, ' ');
        match parts.next() {
            Some("READ") => {
                let path = parts.next().expect("READ path");
                match std::fs::read_to_string(path) {
                    Ok(contents) => writeln!(stream, "OK {}", contents.trim()).expect("write OK"),
                    Err(err) => {
                        writeln!(stream, "ERR {}", err.raw_os_error().unwrap_or(-1))
                            .expect("write ERR");
                    }
                }
            }
            Some("WRITE") => {
                let path = parts.next().expect("WRITE path");
                let value = parts.next().unwrap_or("");
                match std::fs::write(path, value) {
                    Ok(()) => writeln!(stream, "OK").expect("write OK"),
                    Err(err) => {
                        writeln!(stream, "ERR {}", err.raw_os_error().unwrap_or(-1))
                            .expect("write ERR");
                    }
                }
            }
            Some("EXIT") => {
                writeln!(stream, "BYE").expect("write BYE");
                stream.flush().expect("flush BYE");
                break;
            }
            other => panic!("unexpected puppet command: {other:?}"),
        }
        stream.flush().expect("flush reply");
        line.clear();
    }
}
