#!/boot/bin/sh
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

cmd="usb-cli"
for arg in "$@"; do
  rest="$arg"
  quoted=""
  while [ "${rest#*\'}" != "$rest" ]; do
    quoted="${quoted}${rest%%\'*}'\\''"
    rest="${rest#*\'}"
  done
  cmd="${cmd} '${quoted}${rest}'"
done
/boot/bin/component explore /core/usb-policy -c "$cmd"
