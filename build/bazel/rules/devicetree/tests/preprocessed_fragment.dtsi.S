// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <test_dep/dep_header.h>
#include "local_header.h"

/include/ "build/bazel/rules/devicetree/tests/local_fragment.dtsi"
/include/ "subdir_helper.dtsi"

/ {
	preprocessed-fragment-node@4000 {
		reg = <0x4000 DEP_REG_SIZE>;
#ifdef TEST_DEP_DEFINE
		local-addr = <LOCAL_REG_ADDR>;
#endif
	};
};
