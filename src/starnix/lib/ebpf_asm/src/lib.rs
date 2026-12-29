// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Assembler for the textual eBPF program format used by eBPF tests.
//!
//! [`parse_asm`] assembles a list of instructions. [`TestCase::parse`] parses a whole test file,
//! which consists of sections introduced by `-- <name>` lines:
//!
//! - `-- asm`: the program, one instruction per line.
//! - `-- raw`: the program as hexadecimal 64-bit instruction words. If the file also has an
//!   `-- asm` section then both must encode the same program.
//! - `-- mem`: the bytes of the buffer passed to the program, in hexadecimal.
//! - `-- result`: the value that the program is expected to return.
//! - `-- error` / `-- error pattern`: the program is expected to be rejected. The following line
//!   describes the error.
//!
//! Outside error text, `#` starts an end-of-line comment (including inline comments after
//! instructions).

use ebpf_core::api::{
    BPF_ABS, BPF_ADD, BPF_ALU, BPF_ALU64, BPF_AND, BPF_ARSH, BPF_ATOMIC, BPF_B, BPF_CALL,
    BPF_CMPXCHG, BPF_DIV, BPF_DW, BPF_END, BPF_EXIT, BPF_FETCH, BPF_H, BPF_IMM, BPF_IND, BPF_JA,
    BPF_JEQ, BPF_JGE, BPF_JGT, BPF_JLE, BPF_JLT, BPF_JMP, BPF_JMP32, BPF_JNE, BPF_JSET, BPF_JSGE,
    BPF_JSGT, BPF_JSLE, BPF_JSLT, BPF_LD, BPF_LDX, BPF_LSH, BPF_MEM, BPF_MOD, BPF_MOV, BPF_MUL,
    BPF_NEG, BPF_OR, BPF_PSEUDO_MAP_IDX, BPF_PSEUDO_MAP_IDX_VALUE, BPF_RSH, BPF_SRC_IMM,
    BPF_SRC_REG, BPF_ST, BPF_STX, BPF_SUB, BPF_TO_BE, BPF_TO_LE, BPF_W, BPF_XCHG, BPF_XOR,
    EbpfInstruction,
};
use pest::Parser;
use pest::iterators::Pair;
use pest_derive::Parser;
use std::str::FromStr;

#[derive(Parser)]
#[grammar_inline = r##"
rules = { SOI ~
          ( ASM | MEMORY | RAW | ( RESULT | ERROR ) | IGNORED_SECTIONS | EOL )* ~
          EOI }

WHITESPACE = _{ " " }
_COMMENT   = _{ "#" ~ (!NEWLINE ~ ANY)* ~ NEWLINE }
EOL = _{ NEWLINE | _COMMENT }
SECTION_MARKER = _{ "-- " }

HEXPREFIX = _{ "0x" }
HEXSUFFIX = { ASCII_HEX_DIGIT+ }
HEXNUM = _{ HEXPREFIX ~ HEXSUFFIX }
DECNUM = @{ ASCII_DIGIT+ }
NUM = { HEXNUM | DECNUM }
SIGN = { "+" | "-" }
IMM = { SIGN? ~ NUM }
OFFSET = { SIGN ~ NUM }
EXIT = { "exit" }

REG_PREFIX = _{ "%r" }
REG_NUMBER = @{ ASCII_DIGIT{1, 2} }
REG = _{ REG_PREFIX ~ REG_NUMBER }
DEREF = { "[" ~ REG ~ OFFSET? ~ "]" }

BASE_BINARY_OP = @{ "add" | "sub" | "mul" | "div" | "or" | "and" | "lsh" | "rsh" | "mod" |
                    "xor" | "mov" | "arsh" }
BINARY_OP = @{ BASE_BINARY_OP ~ ( "32" )? }
UNARY_OP = @{ ( "neg" ~ ( "32" )? ) | "le16" | "le32" | "le64" | "be16" | "be32" | "be64" }

ALU_INSTRUCTION = { ( UNARY_OP ~ REG ) |
                    ( BINARY_OP  ~ REG ~ "," ~ (REG | IMM) ) }

BASE_ATOMIC_OP = @{ "add" | "and" | "or" | "xor" | "cmpxchg" | "xchg" }
ATOMIC_OP = @{ BASE_ATOMIC_OP ~ ( "32" )? }

FETCH = { "fetch" }
ATOMIC_INSTRUCTION = { "lock" ~ FETCH ? ~ ATOMIC_OP ~ DEREF ~ "," ~ REG }

STORE_REG_OP = @{ "stxb" | "stxh" | "stxw" | "stxdw" }
STORE_IMM_OP = @{ "stb" | "sth" | "stw" | "stdw" }
LOAD_OP = @{ "ldxb" | "ldxh" | "ldxw" | "ldxdw" }
LOAD_PACKET_OP = @{ "ldpb" | "ldph" | "ldpw" | "ldpdw" }
LDDW_OP = @{ "lddw" }
MAP_INDEX = { "map" ~ "[" ~ IMM ~ "]" }
MAP_VALUE = { "map_val" ~ "[" ~ IMM ~ "]" ~ OFFSET? }

MEM_INSTRUCTION = { ( STORE_REG_OP ~ DEREF ~ "," ~ REG ) |
                    ( STORE_IMM_OP ~ DEREF ~ "," ~ IMM ) |
                    ( LOAD_OP ~ REG ~ "," ~ DEREF ) |
                    ( LDDW_OP ~ REG ~ "," ~ MAP_VALUE ) |
                    ( LDDW_OP ~ REG ~ "," ~ MAP_INDEX ) |
                    ( LDDW_OP ~ REG ~ "," ~ IMM ) |
                    ( LOAD_PACKET_OP ~ REG? ~ OFFSET? ) }

BASE_JMP_OP = @{ "jeq" | "jgt" | "jge" | "jlt" | "jle" | "jset" | "jne" | "jsgt" |
                 "jsge" | "jslt" | "jsle" }
JMP_OP = @{ BASE_JMP_OP ~ ( "32" )? }

JMP_CONDITIONAL = { JMP_OP ~ REG ~ "," ~ (REG | IMM) ~ "," ~ ( OFFSET | EXIT ) }
JMP = { "ja" ~ OFFSET }
CALL = { "call" ~ IMM }
JMP_INSTRUCTION = { JMP_CONDITIONAL |
                    JMP |
                    CALL |
                    EXIT }

ASM_INSTRUCTION = { (   ALU_INSTRUCTION |
                        MEM_INSTRUCTION |
                        JMP_INSTRUCTION |
                        ATOMIC_INSTRUCTION |
                        ""
                    ) ~ EOL }

ASM_INSTRUCTIONS = { ASM_INSTRUCTION+ }
ASM_PROGRAM = _{ SOI ~ ASM_INSTRUCTIONS ~ EOI }

ASM = _{ "-- asm" ~ EOL ~
         ASM_INSTRUCTIONS }

IGNORED_SECTION_MARKS = _{ "-- c" | "-- no register offset" | "-- no jit" }
IGNORED_SECTIONS = _{ EOL* ~ IGNORED_SECTION_MARKS ~ EOL ~
                      ((!(SECTION_MARKER | NEWLINE) ~ ANY)* ~ EOL)* }

MEMORY_DATA = { ASCII_HEX_DIGIT{2} }
MEMORY = { "-- mem" ~ EOL ~
           (MEMORY_DATA* ~ EOL)* }

RESULT = { "-- result" ~ EOL ~
           IMM ~  EOL }

ERROR_TEXT = @{ (!NEWLINE ~ ANY)* }
ERROR = { ( "-- error pattern" | "-- error" ) ~ EOL ~
          ERROR_TEXT ~ EOL }

RAW_VALUE = { ASCII_HEX_DIGIT{16} }
RAW_LINE = _{ "0x" ~ RAW_VALUE }
RAW = { "-- raw" ~ EOL ~
        (RAW_LINE? ~  EOL)* }
"##]
struct TestGrammar {}

const HEXADECIMAL_BASE: u32 = 16;

enum Value {
    Plus(u64),
    Minus(u64),
}

impl Value {
    fn as_u64(&self) -> u64 {
        match self {
            Self::Plus(v) => *v,
            Self::Minus(v) => {
                assert!(*v <= i64::MIN.unsigned_abs());
                v.wrapping_neg()
            }
        }
    }

    fn as_i32(&self) -> i32 {
        match self {
            Self::Plus(v) => u32::try_from(*v).unwrap() as i32,
            Self::Minus(v) => i32::try_from(-i64::try_from(*v).unwrap()).unwrap(),
        }
    }

    fn as_i16(&self) -> i16 {
        match self {
            Self::Plus(v) => i16::try_from(*v).unwrap(),
            Self::Minus(v) => i16::try_from(-i64::try_from(*v).unwrap()).unwrap(),
        }
    }

    fn as_i32_pair(&self) -> (i32, i32) {
        let v = self.as_u64();
        let (low, high) = (v as i32, (v >> 32) as i32);
        (low, high)
    }
}

struct ConformanceParser {}

impl ConformanceParser {
    fn parse_result(pair: Pair<'_, Rule>) -> u64 {
        assert_eq!(pair.as_rule(), Rule::RESULT);
        Self::parse_value(pair.into_inner().next().unwrap()).as_u64()
    }

    fn parse_asm(pair: Pair<'_, Rule>) -> Vec<EbpfInstruction> {
        assert_eq!(pair.as_rule(), Rule::ASM_INSTRUCTIONS);
        let mut result: Vec<EbpfInstruction> = vec![];
        for entry in pair.into_inner() {
            match entry.as_rule() {
                Rule::ASM_INSTRUCTION => {
                    for instruction in Self::parse_asm_instruction(entry) {
                        result.push(instruction);
                    }
                }
                r @ _ => unreachable!("unexpected rule {r:?}"),
            }
        }
        result
    }

    fn parse_deref(pair: Pair<'_, Rule>) -> (u8, i16) {
        assert_eq!(pair.as_rule(), Rule::DEREF);
        let mut inner = pair.into_inner();
        let reg = Self::parse_reg(inner.next().unwrap());
        let offset =
            if let Some(token) = inner.next() { Self::parse_offset_or_exit(token) } else { 0 };
        (reg, offset)
    }

    fn parse_memory_size(value: &str) -> u8 {
        match value {
            "b" => BPF_B,
            "h" => BPF_H,
            "w" => BPF_W,
            "dw" => BPF_DW,
            r @ _ => unreachable!("unexpected memory size {r:?}"),
        }
    }

    fn parse_mem_instruction(pair: Pair<'_, Rule>) -> Vec<EbpfInstruction> {
        assert_eq!(pair.as_rule(), Rule::MEM_INSTRUCTION);
        let mut inner = pair.into_inner();
        let op = inner.next().unwrap();
        match op.as_rule() {
            Rule::STORE_REG_OP => {
                let (dst_reg, offset) = Self::parse_deref(inner.next().unwrap());
                let src_reg = Self::parse_reg(inner.next().unwrap());
                vec![EbpfInstruction::new(
                    BPF_MEM | BPF_STX | Self::parse_memory_size(&op.as_str()[3..]),
                    dst_reg,
                    src_reg,
                    offset,
                    0,
                )]
            }
            Rule::STORE_IMM_OP => {
                let (dst_reg, offset) = Self::parse_deref(inner.next().unwrap());
                let imm = Self::parse_value(inner.next().unwrap()).as_i32();
                vec![EbpfInstruction::new(
                    BPF_MEM | BPF_ST | Self::parse_memory_size(&op.as_str()[2..]),
                    dst_reg,
                    0,
                    offset,
                    imm,
                )]
            }
            Rule::LOAD_OP => {
                let dst_reg = Self::parse_reg(inner.next().unwrap());
                let (src_reg, offset) = Self::parse_deref(inner.next().unwrap());
                vec![EbpfInstruction::new(
                    BPF_MEM | BPF_LDX | Self::parse_memory_size(&op.as_str()[3..]),
                    dst_reg,
                    src_reg,
                    offset,
                    0,
                )]
            }
            Rule::LDDW_OP => {
                let dst_reg = Self::parse_reg(inner.next().unwrap());
                let next = inner.next().unwrap();
                match next.as_rule() {
                    Rule::MAP_INDEX => {
                        let imm = Self::parse_value(next.into_inner().next().unwrap()).as_i32();
                        let code = BPF_IMM | BPF_LD | BPF_DW;
                        vec![
                            EbpfInstruction::new(code, dst_reg, BPF_PSEUDO_MAP_IDX, 0, imm),
                            EbpfInstruction::new(0, 0, 0, 0, 0),
                        ]
                    }
                    Rule::MAP_VALUE => {
                        let mut map_inner = next.into_inner();
                        let map_idx = Self::parse_value(map_inner.next().unwrap()).as_i32();
                        let offset =
                            map_inner.next().map_or(0, |pair| Self::parse_value(pair).as_i32());
                        let code = BPF_IMM | BPF_LD | BPF_DW;
                        vec![
                            EbpfInstruction::new(
                                code,
                                dst_reg,
                                BPF_PSEUDO_MAP_IDX_VALUE,
                                0,
                                map_idx,
                            ),
                            EbpfInstruction::new(0, 0, 0, 0, offset),
                        ]
                    }
                    Rule::IMM => {
                        let value = Self::parse_value(next);
                        let (low, high) = value.as_i32_pair();
                        let code = BPF_IMM | BPF_LD | BPF_DW;
                        vec![
                            EbpfInstruction::new(code, dst_reg, 0, 0, low),
                            EbpfInstruction::new(0, 0, 0, 0, high),
                        ]
                    }
                    r @ _ => unreachable!("unexpected rule {r:?}"),
                }
            }
            Rule::LOAD_PACKET_OP => {
                let code = BPF_LD | Self::parse_memory_size(&op.as_str()[3..]);
                let mut instruction = EbpfInstruction::new(code, 0, 0, 0, 0);
                let mut is_ind = false;
                while let Some(inner) = inner.next() {
                    match inner.as_rule() {
                        Rule::REG_NUMBER => {
                            instruction.set_src_reg(Self::parse_reg(inner));
                            is_ind = true;
                        }
                        Rule::OFFSET => {
                            instruction.set_imm(Self::parse_value(inner).as_i32());
                        }
                        r @ _ => unreachable!("unexpected rule {r:?}"),
                    }
                }
                if is_ind {
                    instruction.set_code(code | BPF_IND);
                } else {
                    instruction.set_code(code | BPF_ABS);
                }
                vec![instruction]
            }
            r @ _ => unreachable!("unexpected rule {r:?}"),
        }
    }

    fn parse_asm_instruction(pair: Pair<'_, Rule>) -> Vec<EbpfInstruction> {
        assert_eq!(pair.as_rule(), Rule::ASM_INSTRUCTION);
        if let Some(entry) = pair.into_inner().next() {
            match entry.as_rule() {
                Rule::ALU_INSTRUCTION => {
                    vec![Self::parse_alu_instruction(entry)]
                }
                Rule::ATOMIC_INSTRUCTION => {
                    vec![Self::parse_atomic_instruction(entry)]
                }
                Rule::JMP_INSTRUCTION => {
                    vec![Self::parse_jmp_instruction(entry)]
                }
                Rule::MEM_INSTRUCTION => Self::parse_mem_instruction(entry),
                r @ _ => unreachable!("unexpected rule {r:?}"),
            }
        } else {
            vec![]
        }
    }

    fn parse_alu_binary_op(value: &str) -> u8 {
        let mut code: u8 = 0;
        let op = if &value[value.len() - 2..] == "32" {
            code |= BPF_ALU;
            &value[..value.len() - 2]
        } else {
            code |= BPF_ALU64;
            value
        };
        code |= match op {
            "add" => BPF_ADD,
            "sub" => BPF_SUB,
            "mul" => BPF_MUL,
            "div" => BPF_DIV,
            "or" => BPF_OR,
            "and" => BPF_AND,
            "lsh" => BPF_LSH,
            "rsh" => BPF_RSH,
            "mod" => BPF_MOD,
            "xor" => BPF_XOR,
            "mov" => BPF_MOV,
            "arsh" => BPF_ARSH,
            _ => unreachable!("unexpected operation {op}"),
        };
        code
    }

    fn parse_alu_unary_op(value: &str) -> (u8, i32) {
        let (code, imm) = match value {
            "neg" => (BPF_ALU64 | BPF_NEG, 0),
            "neg32" => (BPF_ALU | BPF_NEG, 0),
            "be16" => (BPF_ALU | BPF_END | BPF_TO_BE, 16),
            "be32" => (BPF_ALU | BPF_END | BPF_TO_BE, 32),
            "be64" => (BPF_ALU | BPF_END | BPF_TO_BE, 64),
            "le16" => (BPF_ALU | BPF_END | BPF_TO_LE, 16),
            "le32" => (BPF_ALU | BPF_END | BPF_TO_LE, 32),
            "le64" => (BPF_ALU | BPF_END | BPF_TO_LE, 64),
            _ => unreachable!("unexpected operation {value}"),
        };
        (code, imm)
    }

    fn parse_reg(pair: Pair<'_, Rule>) -> u8 {
        assert_eq!(pair.as_rule(), Rule::REG_NUMBER);
        u8::from_str(&pair.as_str()).expect("parse register")
    }

    fn parse_num(pair: Pair<'_, Rule>) -> u64 {
        assert_eq!(pair.as_rule(), Rule::NUM);
        let num = pair.into_inner().next().unwrap();
        match num.as_rule() {
            Rule::DECNUM => num.as_str().parse().unwrap(),
            Rule::HEXSUFFIX => u64::from_str_radix(num.as_str(), HEXADECIMAL_BASE).unwrap(),
            r @ _ => unreachable!("unexpected rule {r:?}"),
        }
    }

    fn parse_value(pair: Pair<'_, Rule>) -> Value {
        assert!(pair.as_rule() == Rule::IMM || pair.as_rule() == Rule::OFFSET);
        let mut inner = pair.into_inner();
        let mut negative = false;
        let maybe_sign = inner.next().unwrap();
        let num = {
            match maybe_sign.as_rule() {
                Rule::SIGN => {
                    negative = maybe_sign.as_str() == "-";
                    inner.next().unwrap()
                }
                Rule::NUM => maybe_sign,
                r @ _ => unreachable!("unexpected rule {r:?}"),
            }
        };
        let num = Self::parse_num(num);
        if negative { Value::Minus(num) } else { Value::Plus(num) }
    }

    fn parse_src(pair: Pair<'_, Rule>, instruction: &mut EbpfInstruction) {
        match pair.as_rule() {
            Rule::REG_NUMBER => {
                instruction.set_src_reg(Self::parse_reg(pair));
                instruction.set_code(instruction.code() | BPF_SRC_REG);
            }
            Rule::IMM => {
                instruction.set_imm(Self::parse_value(pair).as_i32());
                instruction.set_code(instruction.code() | BPF_SRC_IMM);
            }
            r @ _ => unreachable!("unexpected rule {r:?}"),
        }
    }

    fn parse_alu_instruction(pair: Pair<'_, Rule>) -> EbpfInstruction {
        let mut inner = pair.into_inner();
        let op = inner.next().unwrap();
        match op.as_rule() {
            Rule::BINARY_OP => {
                let code = Self::parse_alu_binary_op(op.as_str());
                let dst_reg = Self::parse_reg(inner.next().unwrap());
                let mut instruction = EbpfInstruction::new(code, dst_reg, 0, 0, 0);
                Self::parse_src(inner.next().unwrap(), &mut instruction);
                instruction
            }
            Rule::UNARY_OP => {
                let (code, imm) = Self::parse_alu_unary_op(op.as_str());
                let dst_reg = Self::parse_reg(inner.next().unwrap());
                EbpfInstruction::new(code, dst_reg, 0, 0, imm)
            }
            r @ _ => unreachable!("unexpected rule {r:?}"),
        }
    }

    fn parse_atomic_instruction(pair: Pair<'_, Rule>) -> EbpfInstruction {
        let mut inner = pair.into_inner();
        let (op, fetch) = {
            let next = inner.next().unwrap();
            let fetch = next.as_rule() == Rule::FETCH;
            if fetch { (inner.next().unwrap(), fetch) } else { (next, false) }
        };
        assert_eq!(op.as_rule(), Rule::ATOMIC_OP);
        let (op, is_32) = {
            let op = op.as_str();
            if op.ends_with("32") { (&op[0..op.len() - 2], true) } else { (&op[..], false) }
        };
        let code = BPF_ATOMIC | BPF_STX | (if is_32 { BPF_W } else { BPF_DW });
        let mut imm = match op {
            "add" => BPF_ADD,
            "and" => BPF_AND,
            "or" => BPF_OR,
            "xor" => BPF_XOR,
            "xchg" => BPF_XCHG,
            "cmpxchg" => BPF_CMPXCHG,
            _ => unreachable!("unexpected operation {op}"),
        };
        if fetch {
            imm |= BPF_FETCH;
        }
        let (dst_reg, offset) = Self::parse_deref(inner.next().unwrap());
        let src_reg = Self::parse_reg(inner.next().unwrap());

        EbpfInstruction::new(code, dst_reg, src_reg, offset, imm as i32)
    }

    fn parse_offset_or_exit(pair: Pair<'_, Rule>) -> i16 {
        match pair.as_rule() {
            Rule::OFFSET => Self::parse_value(pair).as_i16(),
            // This has no equivalent in ebpf. Ensure the verification fails if it takes
            // branch.
            Rule::EXIT => -1,
            r @ _ => unreachable!("unexpected rule {r:?}"),
        }
    }

    fn parse_jmp_op(value: &str) -> u8 {
        let mut code: u8 = 0;
        // Special case for operation ending by 32 but not being BPF_ALU necessarily
        let op = if &value[value.len() - 2..] == "32" {
            code |= BPF_JMP32;
            &value[..value.len() - 2]
        } else {
            code |= BPF_JMP;
            value
        };
        code |= match op {
            "jeq" => BPF_JEQ,
            "jgt" => BPF_JGT,
            "jge" => BPF_JGE,
            "jlt" => BPF_JLT,
            "jle" => BPF_JLE,
            "jset" => BPF_JSET,
            "jne" => BPF_JNE,
            "jsgt" => BPF_JSGT,
            "jsge" => BPF_JSGE,
            "jslt" => BPF_JSLT,
            "jsle" => BPF_JSLE,
            _ => unreachable!("unexpected operation {op}"),
        };
        code
    }
    fn parse_jmp_instruction(pair: Pair<'_, Rule>) -> EbpfInstruction {
        let mut inner = pair.into_inner();
        let op = inner.next().unwrap();
        match op.as_rule() {
            Rule::JMP_CONDITIONAL => {
                let mut inner = op.into_inner();
                let code = Self::parse_jmp_op(inner.next().unwrap().as_str());
                let dst_reg = Self::parse_reg(inner.next().unwrap());
                let mut instruction = EbpfInstruction::new(code, dst_reg, 0, 0, 0);
                Self::parse_src(inner.next().unwrap(), &mut instruction);
                instruction.set_offset(Self::parse_offset_or_exit(inner.next().unwrap()));
                instruction
            }
            Rule::JMP => {
                let mut inner = op.into_inner();
                let offset = Self::parse_offset_or_exit(inner.next().unwrap());
                EbpfInstruction::new(BPF_JMP | BPF_JA, 0, 0, offset, 0)
            }
            Rule::CALL => {
                let mut inner = op.into_inner();
                let imm = Self::parse_value(inner.next().unwrap()).as_i32();
                EbpfInstruction::new(BPF_JMP | BPF_CALL, 0, 0, 0, imm)
            }
            Rule::EXIT => EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
            r @ _ => unreachable!("unexpected rule {r:?}"),
        }
    }
}

/// The outcome that a test file expects for its program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expected {
    /// The program must load and return this value (`-- result`).
    Result(u64),
    /// The program must be rejected (`-- error` / `-- error pattern`); holds the trimmed line.
    Error(String),
}

/// A parsed test file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestCase {
    /// The program, from the `-- asm` section if there is one and from `-- raw` otherwise.
    pub code: Vec<EbpfInstruction>,
    /// The expected outcome, or `None` if the file has neither `-- result` nor `-- error`. If the
    /// file has both then `-- error` wins.
    pub expected: Option<Expected>,
    /// The contents of the `-- mem` section.
    pub memory: Option<Vec<u8>>,
    /// Whether the file has both `-- asm` and `-- raw` sections, which `parse` has checked to
    /// encode the same program.
    pub has_asm_and_raw: bool,
}

impl TestCase {
    /// Parses a test file. Panics if the file is malformed.
    pub fn parse(content: &str) -> Self {
        let mut pairs =
            TestGrammar::parse(Rule::rules, content).expect("Parsing must be successful");
        let mut code: Option<Vec<EbpfInstruction>> = None;
        let mut result: Option<u64> = None;
        let mut error: Option<String> = None;
        let mut memory: Option<Vec<u8>> = None;
        let mut raw: Option<Vec<EbpfInstruction>> = None;
        for entry in pairs.next().unwrap().into_inner() {
            match entry.as_rule() {
                Rule::ASM_INSTRUCTIONS => {
                    assert!(code.is_none());
                    code = Some(ConformanceParser::parse_asm(entry));
                }
                Rule::RESULT => {
                    assert!(result.is_none());
                    result = Some(ConformanceParser::parse_result(entry));
                }
                Rule::ERROR => {
                    assert!(error.is_none());
                    let text = entry.into_inner().next().unwrap();
                    assert_eq!(text.as_rule(), Rule::ERROR_TEXT);
                    error = Some(text.as_str().trim().to_string());
                }
                Rule::MEMORY => {
                    assert!(memory.is_none());
                    let mut bytes = vec![];
                    for byte_pair in entry.into_inner() {
                        assert_eq!(byte_pair.as_rule(), Rule::MEMORY_DATA);
                        bytes.push(
                            u8::from_str_radix(byte_pair.as_str(), HEXADECIMAL_BASE).unwrap(),
                        );
                    }
                    memory = Some(bytes);
                }
                Rule::RAW => {
                    assert!(raw.is_none());
                    let mut instructions = vec![];
                    for byte_str in entry.into_inner() {
                        assert_eq!(byte_str.as_rule(), Rule::RAW_VALUE);
                        let value =
                            u64::from_str_radix(byte_str.as_str(), HEXADECIMAL_BASE).unwrap();
                        instructions.push(EbpfInstruction::from(value));
                    }
                    raw = Some(instructions);
                }
                Rule::EOI => (),
                r @ _ => unreachable!("unexpected rule {r:?}"),
            }
        }
        assert!(raw.is_some() || code.is_some());
        let has_asm_and_raw = raw.is_some() && code.is_some();
        if has_asm_and_raw {
            // Check equality
            let raw = raw.as_ref().unwrap();
            let code = code.as_ref().unwrap();
            assert_eq!(raw.len(), code.len());
            for (raw, code) in raw.iter().zip(code.iter()) {
                assert_eq!(raw, code);
            }
        }
        let code = if let Some(code) = code { code } else { raw.unwrap() };
        let expected = error.map(Expected::Error).or_else(|| result.map(Expected::Result));
        TestCase { code, expected, memory, has_asm_and_raw }
    }
}

/// Assembles `data`, which contains one instruction per line. Panics if `data` is malformed.
pub fn parse_asm(data: &str) -> Vec<EbpfInstruction> {
    let mut pairs =
        TestGrammar::parse(Rule::ASM_PROGRAM, data).expect("Parsing must be successful");
    ConformanceParser::parse_asm(pairs.next().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_asm() {
        let code = "mov %r0, 1\nexit\n";
        assert_eq!(
            parse_asm(code),
            vec![
                EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_SRC_IMM, 0, 0, 0, 1),
                EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
            ]
        );
    }

    #[test]
    fn test_parse_comments_and_ignored_sections() {
        let test_case = TestCase::parse(
            "# leading comment\n\
             -- c\n\
             int main() { return 0; }\n\
             -- no register offset\n\
             ignored line\n\
             -- no jit\n\
             -- asm\n\
             # full-line comment\n\
             mov %r0, 1 # inline comment\n\
             exit # return\n\
             -- raw\n\
             # full-line comment in raw section\n\
             \n\
             0x00000001000000b7 # inline comment in raw section\n\
             0x0000000000000095\n\
             -- error\n\
             error with # literal\n",
        );
        assert!(test_case.has_asm_and_raw);
        assert_eq!(
            test_case.code,
            vec![
                EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_SRC_IMM, 0, 0, 0, 1),
                EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
            ]
        );
        assert_eq!(test_case.expected, Some(Expected::Error("error with # literal".to_string())));
    }

    #[test]
    fn test_parse_min_i64_result() {
        let test_case = TestCase::parse("-- asm\nexit\n-- result\n-0x8000000000000000\n");
        assert_eq!(test_case.expected, Some(Expected::Result(i64::MIN as u64)));
    }

    #[test]
    #[should_panic]
    fn test_parse_negated_u64_overflow_panics() {
        let _ = TestCase::parse("-- asm\nexit\n-- result\n-0x8000000000000001\n");
    }

    #[test]
    #[should_panic]
    fn test_parse_imm_u32_overflow_panics() {
        let _ = parse_asm("mov %r0, 0x100000000\nexit\n");
    }

    #[test]
    fn test_parse_i16_offset_bounds() {
        assert_eq!(
            parse_asm("ja +32767\nja -32768\n"),
            vec![
                EbpfInstruction::new(BPF_JMP | BPF_JA, 0, 0, i16::MAX, 0),
                EbpfInstruction::new(BPF_JMP | BPF_JA, 0, 0, i16::MIN, 0),
            ]
        );
    }

    #[test]
    #[should_panic]
    fn test_parse_positive_i16_offset_overflow_panics() {
        let _ = parse_asm("ja +32768\n");
    }

    #[test]
    #[should_panic]
    fn test_parse_negative_i16_offset_overflow_panics() {
        let _ = parse_asm("ja -32769\n");
    }

    #[test]
    #[should_panic]
    fn test_parse_asm_malformed_trailing_line_panics() {
        let _ = parse_asm("mov %r0, 1\nnot_an_instruction\n");
    }

    #[test]
    #[should_panic]
    fn test_parse_asm_missing_trailing_newline_panics() {
        let _ = parse_asm("mov %r0, 1\nexit");
    }

    #[test]
    fn test_parse_error_trimming() {
        let test_case = TestCase::parse("-- asm\nexit\n-- error\n   some error message   \n");
        assert_eq!(test_case.expected, Some(Expected::Error("some error message".to_string())));
        assert!(!test_case.has_asm_and_raw);
    }

    #[test]
    fn test_parse_error_pattern() {
        let test_case = TestCase::parse("-- asm\nexit\n-- error pattern\n   some pattern   \n");
        assert_eq!(test_case.expected, Some(Expected::Error("some pattern".to_string())));
    }

    #[test]
    fn test_parse_mem() {
        let test_case = TestCase::parse("-- asm\nexit\n-- mem\n01 02 ab\nff\n");
        assert_eq!(test_case.memory, Some(vec![0x01, 0x02, 0xab, 0xff]));
    }

    #[test]
    #[should_panic]
    fn test_parse_duplicate_mem_panics() {
        let _ = TestCase::parse("-- asm\nexit\n-- mem\n01\n-- mem\n02\n");
    }

    #[test]
    fn test_parse_result_and_error_precedence() {
        let result_then_error =
            TestCase::parse("-- asm\nexit\n-- result\n0x1\n-- error\nrejected\n");
        assert_eq!(result_then_error.expected, Some(Expected::Error("rejected".to_string())));

        let error_then_result =
            TestCase::parse("-- asm\nexit\n-- error\nrejected\n-- result\n0x1\n");
        assert_eq!(error_then_result.expected, Some(Expected::Error("rejected".to_string())));
    }

    #[test]
    fn test_parse_has_asm_and_raw() {
        // `exit` encodes as opcode 0x95 with zero operands.
        let both = TestCase::parse("-- asm\nexit\n-- raw\n0x0000000000000095\n");
        assert!(both.has_asm_and_raw);
        assert_eq!(both.expected, None);
        assert_eq!(both.code, vec![EbpfInstruction::from(0x95u64)]);

        let raw_only = TestCase::parse("-- raw\n0x0000000000000095\n-- result\n0\n");
        assert!(!raw_only.has_asm_and_raw);
        assert_eq!(raw_only.expected, Some(Expected::Result(0)));
    }

    #[test]
    #[should_panic]
    fn test_parse_mismatched_asm_and_raw_panics() {
        let _ = TestCase::parse("-- asm\nexit\n-- raw\n0x0000000000000000\n");
    }

    #[test]
    #[should_panic]
    fn test_parse_missing_code_panics() {
        let _ = TestCase::parse("-- result\n0\n");
    }

    #[test]
    #[should_panic]
    fn test_parse_duplicate_result_panics() {
        let _ = TestCase::parse("-- asm\nexit\n-- result\n0\n-- result\n1\n");
    }

    #[test]
    #[should_panic]
    fn test_parse_duplicate_error_panics() {
        let _ = TestCase::parse("-- asm\nexit\n-- error\nfirst\n-- error\nsecond\n");
    }

    #[test]
    #[should_panic]
    fn test_parse_malformed_input_panics() {
        let _ = TestCase::parse("-- asm\nnot_an_instruction\n");
    }
}
