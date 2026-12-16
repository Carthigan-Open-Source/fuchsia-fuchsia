// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Custom proof-producing `QF_UFBVLIA` BitVector SMT solver (`tools/bv-smt`).

pub mod ast;
pub mod bigint;
pub mod bitblast;
pub mod bv;
pub mod euf;
pub mod lia;
pub mod limb;
pub mod oracle;
pub mod parser;
pub mod proof;
pub mod sat;
pub mod slice;
pub mod solver;
pub mod spatial;
pub mod verify;
