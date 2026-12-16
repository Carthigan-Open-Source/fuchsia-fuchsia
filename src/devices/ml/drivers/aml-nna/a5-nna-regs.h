// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_ML_DRIVERS_AML_NNA_A5_NNA_REGS_H_
#define SRC_DEVICES_ML_DRIVERS_AML_NNA_A5_NNA_REGS_H_

#include "aml-nna.h"

static aml_nna::AmlNnaDriver::NnaBlock A5NnaBlock{
    .nna_power_version = kNnaPowerDomain,
    // RESET2_LEVEL
    .nna_domain_id = A5_PDID_NNA,
};

#endif  // SRC_DEVICES_ML_DRIVERS_AML_NNA_A5_NNA_REGS_H_
