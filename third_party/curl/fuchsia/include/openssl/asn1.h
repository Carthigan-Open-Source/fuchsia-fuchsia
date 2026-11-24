// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef THIRD_PARTY_CURL_FUCHSIA_INCLUDE_OPENSSL_ASN1_H_
#define THIRD_PARTY_CURL_FUCHSIA_INCLUDE_OPENSSL_ASN1_H_

#include_next <openssl/asn1.h>

// TODO(https://fxbug.dev/587084669): Remove once curl rolls to >= 8.24.0.
// curl 8.23.0 defines a static ASN1_STRING_get_length helper in
// lib/vtls/openssl.c that collides with BoringSSL's ASN1_STRING_get_length.
#define ASN1_STRING_get_length curl_ASN1_STRING_get_length

#endif  // THIRD_PARTY_CURL_FUCHSIA_INCLUDE_OPENSSL_ASN1_H_
