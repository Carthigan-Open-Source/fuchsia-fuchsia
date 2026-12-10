// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/f2fs/file.h"

#include <zircon/syscalls-next.h>

#include "src/storage/f2fs/bcache.h"
#include "src/storage/f2fs/common.h"
#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/superblock_info.h"
#include "src/storage/lib/vfs/cpp/shared_mutex.h"

namespace f2fs {

File::File(F2fs *fs, ino_t ino, umode_t mode, LockedPage node_page)
    : VnodeF2fs(fs, ino, mode, std::move(node_page)) {}

File::File(F2fs *fs, ino_t ino, umode_t mode, std::optional<gid_t> gid) : VnodeF2fs(fs, ino, mode) {
  if (gid) {
    SetGid(*gid);
  }
}

zx_status_t File::Truncate(size_t len) {
  TRACE_DURATION("f2fs", "File::Truncate", "event", "File::Truncate", "ino", Ino(), "length", len);

  if (GetSuperblockInfo().TestCpFlags(CpFlag::kCpErrorFlag)) {
    return ZX_ERR_BAD_STATE;
  }

  if (len == GetSize()) {
    return ZX_OK;
  }

  if (len > MaxFileSize()) {
    return ZX_ERR_INVALID_ARGS;
  }

  fs::SharedLock lock(f2fs::GetGlobalLock());
  if (TestFlag(InodeInfoFlag::kInlineData) && len >= MaxInlineData()) {
    ConvertInlineData();
  }

  if (TestFlag(InodeInfoFlag::kInlineData)) {
    if (zx_status_t ret = TruncateInline(len); ret != ZX_OK) {
      return ret;
    }
    SetSize(len);
    return ZX_OK;
  }

  {
    std::lock_guard file_lock(mutex_);
    if (zx_status_t ret = DoTruncate(len); ret != ZX_OK) {
      return ret;
    }
    SetTime<Timestamps::ModificationTime>();
  }
  SetSize(len);
  return ZX_OK;
}

size_t File::MaxFileSize() {
  size_t result = GetAddrsPerInode();
  size_t leaf_count = kAddrsPerBlock;

  // two direct node blocks
  result += (leaf_count * 2);

  // two indirect node blocks
  leaf_count *= kNidsPerBlock;
  result += (leaf_count * 2);

  // one double indirect node block
  leaf_count *= kNidsPerBlock;
  result += leaf_count;

  result <<= GetSuperblockInfo().GetLogBlocksize();
  return result;
}

zx_status_t File::GetVmo(fuchsia_io::wire::VmoFlags flags, zx::vmo *out_vmo) {
  if (flags & fuchsia_io::wire::VmoFlags::kExecute) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  // mmapped vnodes are not allowed to have inline data.
  if (TestFlag(InodeInfoFlag::kInlineData)) {
    ConvertInlineData();
  }
  std::lock_guard lock(mutex_);
  return VnodeF2fs::GetVmo(flags, out_vmo);
}

void File::VmoDirty(uint64_t offset, uint64_t length) {
  if (unlikely(offset + length > MaxFileSize())) {
    return ReportPagerError(ZX_PAGER_OP_DIRTY, offset, length, ZX_ERR_BAD_STATE);
  }

  uint32_t num_blocks =
      CheckedDivRoundUp<uint32_t>(safemath::checked_cast<uint32_t>(length), kBlockSize);
  // Touch nothing while |this| is being purged or converting inline data.
  if (unlikely(TestFlag(InodeInfoFlag::kNoAlloc) || TestFlag(InodeInfoFlag::kInlineData))) {
    fs::SharedLock file_lock(mutex_);
    return VnodeF2fs::VmoDirty(offset, length);
  }
  fs()->BalanceFs(num_blocks);

  fs::SharedLock lock(f2fs::GetGlobalLock());
  std::lock_guard file_lock(mutex_);
  zx::result pages = WriteBegin(offset, length);
  if (unlikely(pages.is_error())) {
    return ReportPagerErrorUnsafe(ZX_PAGER_OP_DIRTY, offset, length, pages.error_value());
  }
  SetTime<Timestamps::ModificationTime>();
  SetDirty();
  return VnodeF2fs::VmoDirty(offset, length);
}

void File::VmoRead(uint64_t offset, uint64_t length) {
  ZX_DEBUG_ASSERT(kBlockSize == zx_system_get_page_size());
  ZX_DEBUG_ASSERT(offset % kBlockSize == 0);
  ZX_DEBUG_ASSERT(length);
  ZX_DEBUG_ASSERT(length % kBlockSize == 0);
  fs::SharedLock rlock(mutex_);
  return VnodeF2fs::VmoRead(offset, length);
}

zx::result<zx::stream> File::CreateStream(uint32_t stream_options) {
  if (TestFlag(InodeInfoFlag::kInlineData)) {
    ConvertInlineData();
  }

  std::lock_guard lock(mutex_);
  zx::stream stream;
  if (zx_status_t status = zx::stream::create(stream_options, paged_vmo(), 0u, &stream);
      status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(std::move(stream));
}

block_t File::GetBlockAddr(LockedPage &page) { return GetBlockAddrOnDataSegment(page); }

zx::result<LockedPage> File::FindVictimPage(pgoff_t index) {
  LockedPage data_page;
  if (zx_status_t ret = GrabLockedPage(index, &data_page); ret != ZX_OK) {
    return zx::error(ret);
  }

  // Ask kernel to dirty the vmo area for |data_page|. If the regarding pages are not present, we
  // supply a vmo and dirty it again.
  zx::result dirty = data_page.SetVmoDirty();
  if (dirty.is_ok()) {
    return zx::ok(std::move(data_page));
  }
  if (dirty.error_value() != ZX_ERR_NOT_FOUND) {
    return dirty.take_error();
  }
  pgoff_t offset = safemath::CheckMul(data_page->GetKey(), kBlockSize).ValueOrDie();
  VmoRead(offset, Page::Size());
  if (zx::result ret = data_page.SetVmoDirty(); ret.is_error()) {
    return ret.take_error();
  }
  return zx::ok(std::move(data_page));
}

}  // namespace f2fs
