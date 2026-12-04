// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// This file contains information for gathering Blobfs metrics.

#ifndef SRC_STORAGE_BLOBFS_BLOBFS_METRICS_H_
#define SRC_STORAGE_BLOBFS_BLOBFS_METRICS_H_

#include <lib/inspect/cpp/inspector.h>
#include <lib/inspect/cpp/vmo/types.h>

#include <cstdint>

#include "src/storage/blobfs/blob_layout.h"
#include "src/storage/blobfs/metrics/read_metrics.h"
#include "src/storage/blobfs/metrics/verification_metrics.h"
#include "src/storage/lib/vfs/cpp/ticker.h"

namespace blobfs {

// Encapsulates Blobfs-specific metrics available via Inspect.
//
// TODO(https://fxbug.dev/42160612): Make this properly thread-safe. paged_read_metrics(),
// unpaged_read_metrics(), and verification_metrics() are not thread safe.
// TODO(https://fxbug.dev/42160612): Make this class encapsulate all Blobfs-specific metrics, and
// have BlobfsInspectTree take ownership of it.
class BlobfsMetrics final {
 public:
  explicit BlobfsMetrics(inspect::Inspector inspector = {});
  ~BlobfsMetrics() = default;

  // Updates aggregate information about the total number of created blobs since mounting.
  void UpdateAllocation(uint64_t size_data, const fs::Duration& duration);

  // Updates aggregate information about the number of blobs opened since mounting.
  void UpdateLookup(uint64_t size);

  // Updates aggregates information about blobs being written back to blobfs since mounting.
  void UpdateClientWrite(uint64_t data_size, uint64_t merkle_size,
                         const fs::Duration& enqueue_duration,
                         const fs::Duration& generate_duration);

  // Add 1 blob for the given layout. Call on blob write completion.
  void IncrementBlobLayoutCount(BlobLayoutFormat layout);

  // Subtract 1 blob for the given layout. Call on blob removal.
  void DecrementBlobLayoutCount(BlobLayoutFormat layout);

  // Accessors for ReadMetrics. The metrics objects returned are NOT thread-safe. The metrics
  // objects are to be used by exactly one thread (main or pager). Used to increment relevant
  // metrics from the blobfs main thread and the user pager thread.
  ReadMetrics& paged_read_metrics() { return paged_read_metrics_; }
  ReadMetrics& unpaged_read_metrics() { return unpaged_read_metrics_; }

  // Accessor for VerificationMetrics. This metrics object is thread-safe. Used to increment
  // relevant metrics from the blobfs main thread and the user pager thread.
  // The |BlobfsMetrics| class is not thread-safe except for this accessor.
  VerificationMetrics& verification_metrics() { return verification_metrics_; }

  // Accessor for BlobFS Inspector. This Inspector serves the BlobFS inspect tree.
  inspect::Inspector* inspector() { return &inspector_; }

 private:
  // Inspect instrumentation data.
  inspect::Inspector inspector_;
  inspect::Node& root_ = inspector_.GetRoot();

  // INSPECT NODES AND PROPERTIES
  inspect::Node allocation_stats_ = root_.CreateChild("allocation_stats");
  inspect::Node writeback_stats_ = root_.CreateChild("writeback_stats");
  inspect::Node lookup_stats_ = root_.CreateChild("lookup_stats");
  inspect::Node paged_read_stats_ = root_.CreateChild("paged_read_stats");
  inspect::Node unpaged_read_stats_ = root_.CreateChild("unpaged_read_stats");
  inspect::Node blob_layout_stats_ = root_.CreateChild("blob_layout_stats");

  // Allocation properties
  inspect::UintProperty blobs_created_property_ = allocation_stats_.CreateUint("blobs_created", 0);
  inspect::UintProperty blobs_created_total_size_property_ =
      allocation_stats_.CreateUint("blobs_created_total_size", 0);
  inspect::IntProperty total_allocation_time_ticks_property_ =
      allocation_stats_.CreateInt("total_allocation_time_ticks", 0);

  // Writeback properties
  inspect::UintProperty data_bytes_written_property_ =
      writeback_stats_.CreateUint("data_bytes_written", 0);
  inspect::UintProperty merkle_bytes_written_property_ =
      writeback_stats_.CreateUint("merkle_bytes_written", 0);
  inspect::IntProperty total_write_enqueue_time_ticks_property_ =
      writeback_stats_.CreateInt("total_write_enqueue_time_ticks", 0);
  inspect::IntProperty total_merkle_generation_time_ticks_property_ =
      writeback_stats_.CreateInt("total_merkle_generation_time_ticks", 0);

  // Lookup properties
  inspect::UintProperty blobs_opened_property_ = lookup_stats_.CreateUint("blobs_opened", 0);
  inspect::UintProperty blobs_opened_total_size_property_ =
      lookup_stats_.CreateUint("blobs_opened_total_size", 0);

  // READ STATS
  ReadMetrics paged_read_metrics_{&paged_read_stats_};
  ReadMetrics unpaged_read_metrics_{&unpaged_read_stats_};

  inspect::UintProperty padded_layout_blobs_ =
      blob_layout_stats_.CreateUint("padded_layout_blobs", 0);
  inspect::UintProperty compact_layout_blobs_ =
      blob_layout_stats_.CreateUint("compact_layout_blobs", 0);

  // VERIFICATION STATS
  VerificationMetrics verification_metrics_;
};

}  // namespace blobfs

#endif  // SRC_STORAGE_BLOBFS_BLOBFS_METRICS_H_
