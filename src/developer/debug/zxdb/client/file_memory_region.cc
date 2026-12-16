// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/file_memory_region.h"

#include <algorithm>
#include <limits>

#include <safemath/checked_math.h>

#include "src/lib/elflib/elflib.h"

namespace zxdb {

namespace {

constexpr uint64_t kMaxBlockSize = std::numeric_limits<uint32_t>::max();

std::shared_ptr<FILE> OpenReadOnlyFile(const std::string& path) {
  FILE* raw = fopen(path.c_str(), "rb");
  if (!raw) {
    return nullptr;
  }
  return std::shared_ptr<FILE>(raw, [](FILE* f) {
    if (f) {
      fclose(f);
    }
  });
}

void AppendInvalidBlocks(std::vector<debug_ipc::MemoryBlock>* out, uint64_t address,
                         uint64_t length) {
  while (length > 0) {
    const uint32_t chunk = static_cast<uint32_t>(std::min(length, kMaxBlockSize));
    auto& block = out->emplace_back();
    block.address = address;
    block.size = chunk;
    block.valid = false;
    address += chunk;
    length -= chunk;
  }
}

}  // namespace

FileMemoryRegion::FileMemoryRegion(uint64_t load_address, const std::string& path)
    : virtual_base_(load_address), file_offset_(0), file_(OpenReadOnlyFile(path)) {}

unwinder::Error FileMemoryRegion::ReadBytes(uint64_t addr, uint64_t size, void* dst) {
  if (!file_ || addr < virtual_base_) {
    return unwinder::Error("out of boundary");
  }
  const uint64_t rel_offset = addr - virtual_base_;
  if (mapped_size_ && (rel_offset > *mapped_size_ || size > *mapped_size_ - rel_offset)) {
    return unwinder::Error("out of boundary");
  }
  uint64_t offset = 0;
  if (!safemath::CheckAdd(file_offset_, rel_offset).AssignIfValid(&offset) ||
      offset > static_cast<uint64_t>(std::numeric_limits<int64_t>::max())) {
    return unwinder::Error("file offset overflow");
  }
  if (fseek(file_.get(), static_cast<int64_t>(offset), SEEK_SET) != 0) {
    return unwinder::Error("fseek failed");
  }
  if (fread(dst, 1, size, file_.get()) != size) {
    return unwinder::Error("short read");
  }
  return unwinder::Success();
}

void AppendReadOnlyModuleRegions(uint64_t base, const std::string& binary_path,
                                 MemoryRegionList* regions, ModuleFileCache* file_cache) {
  if (binary_path.empty()) {
    return;
  }
  std::shared_ptr<FILE> file;
  bool from_cache = false;
  if (file_cache) {
    if (auto it = file_cache->find(binary_path); it != file_cache->end()) {
      file = it->second;
      from_cache = true;
    }
  }
  if (!file) {
    file = OpenReadOnlyFile(binary_path);
    if (!file) {
      return;
    }
  }
  auto elf = elflib::ElfLib::Create(file.get(), elflib::ElfLib::Ownership::kDontTakeOwnership);
  if (!elf) {
    return;
  }
  bool added = false;
  for (const auto& segment : elf->GetSegmentHeaders()) {
    // Only PT_LOAD segments are mapped. The rest are informational.
    if (segment.p_type != elflib::PT_LOAD) {
      continue;
    }
    if (segment.p_flags & elflib::PF_W) {
      // Writable segment. Data in the ELF file might not match what was present at the time of
      // the dump.
      continue;
    }
    const uint64_t mapped_size = std::min(segment.p_filesz, segment.p_memsz);
    if (mapped_size == 0) {
      continue;
    }
    uint64_t region_start = 0;
    uint64_t region_end = 0;
    if (!safemath::CheckAdd(base, segment.p_vaddr).AssignIfValid(&region_start) ||
        !safemath::CheckAdd(region_start, mapped_size).AssignIfValid(&region_end)) {
      continue;
    }
    std::unique_ptr<unwinder::Memory> region(
        new FileMemoryRegion(region_start, segment.p_offset, mapped_size, file));
    regions->emplace_back(region_start, region_end, std::move(region));
    added = true;
  }
  if (added && file_cache && !from_cache) {
    file_cache->emplace(binary_path, std::move(file));
  }
}

std::vector<debug_ipc::MemoryBlock> ReadMemoryRegions(const MemoryRegionList& regions,
                                                      uint64_t address, uint64_t size) {
  std::vector<debug_ipc::MemoryBlock> res;
  if (size == 0) {
    return res;
  }
  uint64_t remaining = size;
  for (const auto& [region_start, region_end, region_memory] : regions) {
    if (remaining == 0) {
      break;
    }
    // Space before the first region and between any two regions.
    if (address < region_start) {
      const uint64_t gap = std::min(remaining, region_start - address);
      AppendInvalidBlocks(&res, address, gap);
      address += gap;
      remaining -= gap;
      if (remaining == 0) {
        break;
      }
    }
    // Now we have address >= region_start.
    if (address < region_end) {
      uint64_t span = std::min(remaining, region_end - address);
      if (!region_memory) {
        AppendInvalidBlocks(&res, address, span);
        address += span;
        remaining -= span;
        continue;
      }
      while (span > 0) {
        const uint32_t chunk = static_cast<uint32_t>(std::min(span, kMaxBlockSize));
        auto& block = res.emplace_back();
        block.address = address;
        block.size = chunk;
        block.data.resize(chunk);
        block.valid = region_memory->ReadBytes(address, chunk, block.data.data()).ok();
        if (!block.valid) {
          block.data.clear();
        }
        address += chunk;
        span -= chunk;
        remaining -= chunk;
      }
    }
  }
  // Space after the last region.
  if (remaining > 0) {
    AppendInvalidBlocks(&res, address, remaining);
  }
  return res;
}

}  // namespace zxdb
