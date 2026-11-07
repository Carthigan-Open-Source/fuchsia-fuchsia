// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use arbitrary::Arbitrary;
use bstr::BString;
use fidl_fuchsia_ebpf as febpf;
use fuzz::fuzz;
use starnix_core::vfs::socket::iptables_utils::{IpTable, IpTableParseError, IptReplaceContext};
use starnix_uapi::{c_char, ip6t_replace, ipt_replace};
use zerocopy::IntoBytes;

const TABLE_NAMES: [&[u8]; 4] = [b"filter\0", b"nat\0", b"mangle\0", b"raw\0"];

struct FuzzIptReplaceContext {
    allow_ebpf: bool,
}

impl IptReplaceContext for FuzzIptReplaceContext {
    fn resolve_ebpf_socket_filter(
        &mut self,
        path: &BString,
    ) -> Result<febpf::ProgramId, IpTableParseError> {
        if self.allow_ebpf {
            Ok(febpf::ProgramId { id: 1 })
        } else {
            Err(IpTableParseError::InvalidEbpfProgramPath { path: path.clone() })
        }
    }
}

#[derive(Arbitrary, Debug)]
enum FuzzIptablesMode {
    RawV4 {
        allow_ebpf: bool,
        bytes: Vec<u8>,
    },
    RawV6 {
        allow_ebpf: bool,
        bytes: Vec<u8>,
    },
    StructuredV4 {
        allow_ebpf: bool,
        table_idx: u8,
        valid_hooks: u32,
        hook_entry: [u32; 5],
        underflow: [u32; 5],
        num_entries: u32,
        num_counters: u32,
        entries_bytes: Vec<u8>,
    },
    StructuredV6 {
        allow_ebpf: bool,
        table_idx: u8,
        valid_hooks: u32,
        hook_entry: [u32; 5],
        underflow: [u32; 5],
        num_entries: u32,
        num_counters: u32,
        entries_bytes: Vec<u8>,
    },
}

fn fill_table_name(dst: &mut [c_char; 32], idx: u8) {
    let src = TABLE_NAMES[usize::from(idx) % TABLE_NAMES.len()];
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = s as c_char;
    }
}

#[fuzz]
fn fuzz_iptables(input: FuzzIptablesMode) {
    match input {
        FuzzIptablesMode::RawV4 { allow_ebpf, bytes } => {
            if bytes.len() <= 16384 {
                let mut ctx = FuzzIptReplaceContext { allow_ebpf };
                if let Ok(table) = IpTable::from_ipt_replace(&mut ctx, bytes) {
                    for change in table.into_changes() {
                        std::hint::black_box(change);
                    }
                }
            }
        }
        FuzzIptablesMode::RawV6 { allow_ebpf, bytes } => {
            if bytes.len() <= 16384 {
                let mut ctx = FuzzIptReplaceContext { allow_ebpf };
                if let Ok(table) = IpTable::from_ip6t_replace(&mut ctx, bytes) {
                    for change in table.into_changes() {
                        std::hint::black_box(change);
                    }
                }
            }
        }
        FuzzIptablesMode::StructuredV4 {
            allow_ebpf,
            table_idx,
            valid_hooks,
            hook_entry,
            underflow,
            num_entries,
            num_counters,
            entries_bytes,
        } => {
            if entries_bytes.len() > 8192 {
                return;
            }
            let mut header = ipt_replace {
                valid_hooks: valid_hooks & 0x1f,
                num_entries: num_entries % 32,
                size: entries_bytes.len() as u32,
                hook_entry,
                underflow,
                num_counters,
                ..Default::default()
            };
            fill_table_name(&mut header.name, table_idx);
            let mut full =
                Vec::with_capacity(std::mem::size_of::<ipt_replace>() + entries_bytes.len());
            full.extend_from_slice(header.as_bytes());
            full.extend_from_slice(&entries_bytes);
            let mut ctx = FuzzIptReplaceContext { allow_ebpf };
            if let Ok(table) = IpTable::from_ipt_replace(&mut ctx, full) {
                for change in table.into_changes() {
                    std::hint::black_box(change);
                }
            }
        }
        FuzzIptablesMode::StructuredV6 {
            allow_ebpf,
            table_idx,
            valid_hooks,
            hook_entry,
            underflow,
            num_entries,
            num_counters,
            entries_bytes,
        } => {
            if entries_bytes.len() > 8192 {
                return;
            }
            let mut header = ip6t_replace {
                valid_hooks: valid_hooks & 0x1f,
                num_entries: num_entries % 32,
                size: entries_bytes.len() as u32,
                hook_entry,
                underflow,
                num_counters,
                ..Default::default()
            };
            fill_table_name(&mut header.name, table_idx);
            let mut full =
                Vec::with_capacity(std::mem::size_of::<ip6t_replace>() + entries_bytes.len());
            full.extend_from_slice(header.as_bytes());
            full.extend_from_slice(&entries_bytes);
            let mut ctx = FuzzIptReplaceContext { allow_ebpf };
            if let Ok(table) = IpTable::from_ip6t_replace(&mut ctx, full) {
                for change in table.into_changes() {
                    std::hint::black_box(change);
                }
            }
        }
    }
}
