// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
mod tests {
    use emboss_runtime::{CheckComplete, CheckOk, InfallibleRead};
    use test_pkt_cmd_emb::{TestCommand, TestCommandWriter};
    use test_pkt_common_emb::TestOpcode;

    #[test]
    fn read_and_write_command() {
        let mut buf = [0u8; 3];
        let _ = TestCommandWriter::new(&mut buf[..])
            .check_complete()
            .unwrap()
            .write_opcode(TestOpcode::RESET)
            .write_length(7);

        let view = TestCommand::new(&buf[..]).check_ok().unwrap();
        assert_eq!(view.opcode().read(), Ok(TestOpcode::RESET));
        assert_eq!(view.length().read(), 7);
    }
}
