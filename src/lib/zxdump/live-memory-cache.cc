// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "live-memory-cache.h"

#include <lib/zx/process.h>
#include <lib/zxdump/buffer.h>
#include <zircon/assert.h>
#include <zircon/syscalls.h>

#include <cinttypes>
#include <limits>
#include <span>

#include "buffer-impl.h"

namespace zxdump {
namespace {

const size_t kPagesize = zx_system_get_page_size();

}  // namespace

std::span<const std::byte> TaskHolder::LiveMemoryCache::Page::contents() const {
  return {contents_.get(), kPagesize};
}

TaskHolder::LiveMemoryCache::Page::~Page() {
  ZX_DEBUG_ASSERT(refs_ == 0);

  // Remove this page from the per-process cache index.
  owner_.cache_index().erase(*this);
}

TaskHolder::LiveMemoryCache::PageRef::~PageRef() {
  ZX_DEBUG_ASSERT(page_.refs_ > 0);
  if (--page_.refs_ == 0) {
    // When a page goes from some refs to no refs, it counts as cached.
    page_.owner_.shared_cache().OnCachedPage();
  }
}

TaskHolder::LiveMemoryCache::PageRefPtr TaskHolder::LiveMemoryCache::NewPage(
    Process::LiveMemory& owner, uint64_t vaddr, PageContentsPtr contents) {
  // Page is only constructed here and held in std::unique_ptr<Page>.
  auto page = std::make_unique<Page>(owner, vaddr, std::move(contents));

  // Insert the raw pointer into the owner's cache index.
  // The Page destructor will remove it from the index.
  owner.cache_index().insert(page.get());

  // The new page starts with one ref, owned by the return value.
  PageRefPtr ref = std::make_unique<PageRef>(*page);

  // Move the ownership to the end of the shared cache list, in MRU position.
  // This will be removed and destroyed only be OnCachedPage, below.
  cache_.push_back(std::move(page));

  return ref;
}

TaskHolder::LiveMemoryCache::PageRefPtr TaskHolder::LiveMemoryCache::Reuse(Page& page) {
  if (!page.has_refs()) {
    // The page is leaving the unreferenced cached set.
    ZX_DEBUG_ASSERT(cache_size_ >= kPagesize);
    cache_size_ -= kPagesize;
  }

  // Simply slice it out of the list and move it to the end (MRU position).
  cache_.push_back(cache_.erase(page));

  // Return a new reference to the now-MRU page.
  return std::make_unique<PageRef>(page);
}

void TaskHolder::LiveMemoryCache::OnCachedPage() {
  // One more page is now cached.
  cache_size_ += kPagesize;

  PruneCache();
}

void TaskHolder::LiveMemoryCache::PruneCache() {
  // Drop LRU cached pages until the unreferenced cached size is within the
  // limit.  Pages with live refs do not count towards cache_size_, so keep
  // them in place in LRU order so they become eligible as soon as their last
  // Buffer is destroyed.
  auto head = cache_.begin();
  while (cache_size_ > cache_limit_) {
    while (head != cache_.end() && head->has_refs()) {
      ++head;
    }
    ZX_ASSERT(head != cache_.end());

    // This returns the std::unique_ptr and so deletes the Page.
    // The Page destructor removes itself from its owner's cache index.
    cache_.erase(head++);
    ZX_DEBUG_ASSERT(cache_size_ >= kPagesize);
    cache_size_ -= kPagesize;
  }
}

fit::result<Error, Buffer<>> Process::LiveMemory::ReadLiveMemory(
    uint64_t vaddr, size_t size, ReadMemorySize size_mode, const LiveHandle& handle,
    TaskHolder::LiveMemoryCache& shared_cache) {
  zx::unowned_process process(handle.get());
  ZX_DEBUG_ASSERT(process->is_valid());

  auto read_one_page = [this, process,
                        &shared_cache](uint64_t page_vaddr) -> fit::result<Error, PageRefPtr> {
    if (auto it = cache_index_.find(page_vaddr); it != cache_index_.end()) {
      // Found a cached page.  Mark it as reused and get a fresh reference.
      return fit::ok(shared_cache.Reuse(*it));
    }

    // This page isn't available in the cache, so read it from the process.
    TaskHolder::LiveMemoryCache::PageContentsPtr contents(new std::byte[kPagesize]);
    size_t bytes_read = 0;
    if (zx_status_t status =
            process->read_memory(page_vaddr, contents.get(), kPagesize, &bytes_read);
        status != ZX_OK) {
      return fit::error{Error{
          .op_ = "zx_process_read_memory",
          .status_ = status,
      }};
    }

    ZX_ASSERT_MSG(bytes_read == kPagesize,
                  "zx_process_read_memory on aligned address %#" PRIx64
                  " returned %#zx bytes vs expected page size %#zx",
                  page_vaddr, bytes_read, kPagesize);

    return fit::ok(shared_cache_.NewPage(*this, page_vaddr, std::move(contents)));
  };

  if (size == 0) {
    return fit::ok(Buffer<>{});
  }

  uint64_t first_page = vaddr & -kPagesize;
  auto read_single_page = [&]() -> fit::result<Error, Buffer<>> {
    auto result = read_one_page(first_page);
    if (result.is_error()) {
      return result.take_error();
    }
    Buffer<> buffer;
    buffer.data_ = (**result)->contents().subspan(vaddr & (kPagesize - 1));
    if (size_mode == ReadMemorySize::kExact && buffer.data_.size_bytes() > size) {
      buffer.data_ = buffer.data_.subspan(0, size);
    }
    buffer.impl_ = *std::move(result);
    return fit::ok(std::move(buffer));
  };

  if (size_mode == ReadMemorySize::kLess) {
    return read_single_page();
  }
  if (size - 1 > std::numeric_limits<uint64_t>::max() - vaddr) {
    return fit::error{Error{
        .op_ = "zx_process_read_memory",
        .status_ = ZX_ERR_NO_MEMORY,
    }};
  }

  uint64_t last_page = (vaddr + size - 1) & -kPagesize;

  // Most reads will fit inside a single page.
  if (first_page == last_page) {
    return read_single_page();
  }

  // The request spans multiple pages, so we'll read separate whole
  // pages and then copy out of them into a plain BufferImplVector.
  const size_t page_count = ((last_page - first_page) / kPagesize) + 1;
  std::vector<PageRefPtr> pages;
  pages.reserve(page_count);
  for (size_t i = 0; i < page_count; ++i) {
    PageRefPtr page;
    if (auto result = read_one_page(first_page + (i * kPagesize)); result.is_ok()) {
      page = *std::move(result);
    } else {
      return result.take_error();
    }
    pages.push_back(std::move(page));
  }

  auto copy = std::make_unique<internal::BufferImplVector>();
  copy->reserve(size);
  for (PageRefPtr& ref : pages) {
    // Take ownership of the page so it can die as soon as its data is copied.
    PageRefPtr page = std::move(ref);

    auto contents = (*page)->contents().subspan(vaddr & (kPagesize - 1));
    if (contents.size_bytes() > size) {
      contents = contents.subspan(0, size);
    }
    copy->insert(copy->end(), contents.begin(), contents.end());

    vaddr &= -kPagesize;
    vaddr += kPagesize;
    size -= contents.size_bytes();
  }

  Buffer<> buffer;
  buffer.data_ = std::span(*copy);
  buffer.impl_ = std::move(copy);
  return fit::ok(std::move(buffer));
}

}  // namespace zxdump
