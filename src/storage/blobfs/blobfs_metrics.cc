// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// This file contains information for gathering Blobfs metrics.

#include "src/storage/blobfs/blobfs_metrics.h"

#include <lib/inspect/cpp/inspector.h>

#include <cstdint>
#include <utility>

#include "src/storage/blobfs/blob_layout.h"
#include "src/storage/lib/vfs/cpp/ticker.h"

namespace blobfs {

BlobfsMetrics::BlobfsMetrics(inspect::Inspector inspector) : inspector_{std::move(inspector)} {
  // Add a node that allows querying the size of the Inspect VMO at runtime.
  inspector_.CreateStatsNode();
}

void BlobfsMetrics::UpdateAllocation(uint64_t size_data, const fs::Duration& duration) {
  blobs_created_property_.Add(1);
  blobs_created_total_size_property_.Add(size_data);
  total_allocation_time_ticks_property_.Add(duration.get());
}

void BlobfsMetrics::UpdateLookup(uint64_t size) {
  blobs_opened_property_.Add(1);
  blobs_opened_total_size_property_.Add(size);
}

void BlobfsMetrics::UpdateClientWrite(uint64_t data_size, uint64_t merkle_size,
                                      const fs::Duration& enqueue_duration,
                                      const fs::Duration& generate_duration) {
  data_bytes_written_property_.Add(data_size);
  merkle_bytes_written_property_.Add(merkle_size);
  total_write_enqueue_time_ticks_property_.Add(enqueue_duration.get());
  total_merkle_generation_time_ticks_property_.Add(generate_duration.get());
}

void BlobfsMetrics::IncrementBlobLayoutCount(BlobLayoutFormat layout) {
  switch (layout) {
    case BlobLayoutFormat::kDeprecatedPaddedMerkleTreeAtStart:
      padded_layout_blobs_.Add(1);
      break;
    case BlobLayoutFormat::kCompactMerkleTreeAtEnd:
      compact_layout_blobs_.Add(1);
      break;
  }
}

void BlobfsMetrics::DecrementBlobLayoutCount(BlobLayoutFormat layout) {
  switch (layout) {
    case BlobLayoutFormat::kDeprecatedPaddedMerkleTreeAtStart:
      padded_layout_blobs_.Subtract(1);
      break;
    case BlobLayoutFormat::kCompactMerkleTreeAtEnd:
      compact_layout_blobs_.Subtract(1);
      break;
  }
}

}  // namespace blobfs
