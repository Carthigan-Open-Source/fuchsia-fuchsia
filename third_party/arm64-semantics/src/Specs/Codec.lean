/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Specs.Codec.Codec
public import Specs.Codec.Enc
public import Specs.Codec.Wire
public import Specs.Codec.CmdCli
public import Specs.Codec.Cli
public import Specs.Codec.Adler32
public import Specs.Codec.Inflate
public import Specs.Codec.Zlib

/-!
# Shared Codec Specification Vocabulary (`Specs.Codec`)

Umbrella module re-exporting the shared `Role::Spec` codec, wire-encoding, command-script CLI,
whole-process CLI, and RFC 1950/1951 DEFLATE/zlib specification modules (`Specs.Codec.*`).
-/

set_option autoImplicit false

@[expose] public section

end
