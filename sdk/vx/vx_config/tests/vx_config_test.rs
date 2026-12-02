// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use vx_config::{ConfigError, SHA256_CHECKSUM_LEN, decode_from_bytes, encode_config_frame};

#[repr(C, align(8))]
struct Aligned64([u8; 64]);

#[test]
fn config_frame_roundtrip_and_checksum_validation() {
    let checksum = [0xABu8; SHA256_CHECKSUM_LEN];
    let body = [0x2Au8, 0, 0, 0, 0, 0, 0, 0];
    let mut frame = [0u8; 64];
    let frame_len = encode_config_frame(&checksum, &body, &mut frame).ok().unwrap();
    assert_eq!(frame_len, 2 + SHA256_CHECKSUM_LEN + 8 + body.len());

    let mut aligned = Aligned64([0u8; 64]);
    let decoded = decode_from_bytes(&frame[..frame_len], &checksum, &mut aligned.0, |b| {
        (b == body).then_some(b[0])
    });
    assert!(decoded == Ok(0x2A));

    // Flipping any checksum byte must be rejected with ChecksumMismatch.
    let mut bad_cs = checksum;
    bad_cs[31] ^= 1;
    let err = decode_from_bytes(&frame[..frame_len], &bad_cs, &mut aligned.0, |_| Some(()));
    assert!(err == Err(ConfigError::ChecksumMismatch));

    // Shorter or longer checksum length mismatches must also be rejected.
    let err = decode_from_bytes(&frame[..frame_len], &checksum[..16], &mut aligned.0, |_| Some(()));
    assert!(err == Err(ConfigError::ChecksumMismatch));

    // Truncated frame must fail with TooShort.
    let err = decode_from_bytes(&frame[..10], &checksum, &mut aligned.0, |_| Some(()));
    assert!(err == Err(ConfigError::TooShort));

    // Corrupting the RFC-0120 persistence magic byte must fail with InvalidPersistHeader.
    let mut bad_hdr = frame;
    bad_hdr[2 + SHA256_CHECKSUM_LEN + 1] = 0xFF;
    let err = decode_from_bytes(&bad_hdr[..frame_len], &checksum, &mut aligned.0, |_| Some(()));
    assert!(err == Err(ConfigError::InvalidPersistHeader));

    // Unaligned output buffer must fail with UnalignedBuffer.
    let err = decode_from_bytes(&frame[..frame_len], &checksum, &mut aligned.0[1..], |_| Some(()));
    assert!(err == Err(ConfigError::UnalignedBuffer));

    // Decoder returning None maps to DecodeFailed.
    let err = decode_from_bytes::<(), _>(&frame[..frame_len], &checksum, &mut aligned.0, |_| None);
    assert!(err == Err(ConfigError::DecodeFailed));
}
