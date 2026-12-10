// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_CLIENT_FILE_MEMORY_REGION_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_CLIENT_FILE_MEMORY_REGION_H_

#include <cstdint>
#include <cstdio>
#include <map>
#include <memory>
#include <optional>
#include <string>
#include <tuple>
#include <vector>

#include "src/developer/debug/ipc/records.h"
#include "src/lib/unwinder/memory.h"

namespace zxdb {

// A sorted list of non-overlapping [start, end) address ranges and their backing readers.
using MemoryRegionList =
    std::vector<std::tuple<uint64_t, uint64_t, std::unique_ptr<unwinder::Memory>>>;

// Cache of opened ELF module file handles keyed by path, shared across processes in a dump to
// avoid exhausting host file descriptors.
//
// NOTE: Sharing FILE* handles relies on single-threaded access because FileMemoryRegion uses
// fseek + fread. Callers should treat this type as opaque so it can later migrate to
// fbl::unique_fd + pread without API changes.
using ModuleFileCache = std::map<std::string, std::shared_ptr<FILE>>;

// Memory region backed by a file, e.g., .text and .rodata of a module.
class FileMemoryRegion : public unwinder::Memory {
 public:
  FileMemoryRegion(uint64_t load_address, const std::string& path);
  unwinder::Error ReadBytes(uint64_t addr, uint64_t size, void* dst) override;

 private:
  friend void AppendReadOnlyModuleRegions(uint64_t base, const std::string& binary_path,
                                          MemoryRegionList* regions, ModuleFileCache* file_cache);

  FileMemoryRegion(uint64_t virtual_base, uint64_t file_offset, std::optional<uint64_t> mapped_size,
                   std::shared_ptr<FILE> file)
      : virtual_base_(virtual_base),
        file_offset_(file_offset),
        mapped_size_(mapped_size),
        file_(std::move(file)) {}

  uint64_t virtual_base_;
  uint64_t file_offset_;
  std::optional<uint64_t> mapped_size_;
  std::shared_ptr<FILE> file_;
};

// Appends the read-only (non-PF_W) PT_LOAD segments of |binary_path| loaded at |base| to
// |regions|. Writable segments are skipped because their bytes in the ELF file may not match the
// process memory at the time of the dump. When |file_cache| is non-null, reuses opened file
// handles by path to avoid exhausting host file descriptors across multi-process archives.
void AppendReadOnlyModuleRegions(uint64_t base, const std::string& binary_path,
                                 MemoryRegionList* regions, ModuleFileCache* file_cache = nullptr);

// Reads [address, address + size) from a sorted, non-overlapping |regions| list. Sub-ranges
// outside any region or where ReadBytes fails are returned as invalid MemoryBlocks.
std::vector<debug_ipc::MemoryBlock> ReadMemoryRegions(const MemoryRegionList& regions,
                                                      uint64_t address, uint64_t size);

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_CLIENT_FILE_MEMORY_REGION_H_
