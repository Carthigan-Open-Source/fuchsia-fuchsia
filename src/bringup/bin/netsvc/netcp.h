// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_BRINGUP_BIN_NETSVC_NETCP_H_
#define SRC_BRINGUP_BIN_NETSVC_NETCP_H_

#include <stdint.h>
#include <sys/types.h>

int netcp_open(const char* filename, uint32_t arg, size_t* file_size);

ssize_t netcp_read(void* data_out, size_t data_sz);

ssize_t netcp_write(const char* data, size_t len);

int netcp_close();

#endif  // SRC_BRINGUP_BIN_NETSVC_NETCP_H_
