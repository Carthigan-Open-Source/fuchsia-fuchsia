// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_GRAPHICS_DRIVERS_MSD_ARM_MALI_SRC_CONFIG_H_
#define SRC_GRAPHICS_DRIVERS_MSD_ARM_MALI_SRC_CONFIG_H_

// Enable all shader cores, which is faster but emits more heat.
inline constexpr bool kEnableAllCores = true;

// With this flag set the system tries to use cache coherent memory if the
// GPU supports it.
inline constexpr bool kEnableCacheCoherency = true;

// In protected mode, faults don't return as much information so they're much
// harder to debug. To work around that, add a mode where protected atoms are
// executed in non-protected mode and vice-versa.
//
// NOTE: The memory security ranges should also be set (in TrustZone) to the
// opposite of normal, so that non-protected mode accesses can only access
// protected memory and vice versa. Also, growable memory faults won't work in
// this mode, so larger portions of growable memory should precommitted (which
// is not done by default).
inline constexpr bool kEnableProtectedDebugSwapMode = false;

#endif  // SRC_GRAPHICS_DRIVERS_MSD_ARM_MALI_SRC_CONFIG_H_
