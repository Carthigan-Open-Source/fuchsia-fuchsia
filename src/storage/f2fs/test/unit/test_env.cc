// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/f2fs/test/unit/test_env.h"

namespace f2fs {
namespace {

// It opens |name| in |parent|. It returns nullptr unless |name| exists as a directory when
// |is_dir| is true, or as a file when |is_dir| is false.
fbl::RefPtr<VnodeF2fs> OpenChild(Dir &parent, std::string_view name, bool is_dir) {
  fbl::RefPtr<fs::Vnode> vnode;
  if (zx_status_t status = parent.Lookup(name, &vnode); status != ZX_OK) {
    ADD_FAILURE() << "Lookup(" << name << ") returns " << zx_status_get_string(status);
    return nullptr;
  }
  fbl::RefPtr<VnodeF2fs> child = fbl::RefPtr<VnodeF2fs>::Downcast(std::move(vnode));
  if (is_dir ? !child->IsDir() : !child->IsReg()) {
    ADD_FAILURE() << name << " is not a " << (is_dir ? "directory" : "file");
    return nullptr;
  }
  if (zx_status_t status = child->Open(nullptr); status != ZX_OK) {
    ADD_FAILURE() << "Open(" << name << ") returns " << zx_status_get_string(status);
    return nullptr;
  }
  return child;
}

}  // namespace

F2fsTestEnv::F2fsTestEnv(TestEnvOptions options) : options_(std::move(options)) {
  Format();
  if (options_.mount) {
    Mount();
  }
}

F2fsTestEnv::~F2fsTestEnv() {
  if (is_mounted()) {
    Unmount();
  }
  if (options_.fsck_on_exit && bc_) {
    EXPECT_EQ(Fsck(), ZX_OK);
  }
}

F2fs &F2fsTestEnv::fs() {
  ZX_ASSERT(fs_);
  return *fs_;
}

const TestDir &F2fsTestEnv::root() {
  ZX_ASSERT(root_);
  return root_;
}

BcacheMapper &F2fsTestEnv::device() {
  ZX_ASSERT(!is_mounted() && bc_);
  return *bc_;
}

void F2fsTestEnv::Format() {
  FileTester::MkfsOnFakeDevWithOptions(&bc_, options_.mkfs_options, options_.block_count,
                                       options_.block_size, options_.supports_trim);
}

void F2fsTestEnv::Mount() {
  ASSERT_FALSE(is_mounted());
  ASSERT_TRUE(bc_);
  FileTester::MountWithOptions(loop_.dispatcher(), options_.mount_options, &bc_, &fs_);
  ASSERT_TRUE(fs_);
  fbl::RefPtr<VnodeF2fs> root;
  FileTester::CreateRoot(fs_.get(), &root);
  ASSERT_TRUE(root);
  root_ = TestDir(fbl::RefPtr<Dir>::Downcast(std::move(root)));
}

void F2fsTestEnv::Unmount() {
  ASSERT_TRUE(is_mounted());
  root_.Close();
  FileTester::Unmount(std::move(fs_), &bc_);
}

void F2fsTestEnv::Remount() {
  Unmount();
  Mount();
}

void F2fsTestEnv::PowerCut() {
  ASSERT_TRUE(is_mounted());
  root_.Close();
  FileTester::SuddenPowerOff(std::move(fs_), &bc_);
}

zx_status_t F2fsTestEnv::Fsck(const FsckOptions &options) {
  ZX_ASSERT(!is_mounted() && bc_);
  return f2fs::Fsck(std::move(bc_), options, &bc_);
}

std::unique_ptr<BcacheMapper> F2fsTestEnv::TakeDevice() {
  ZX_ASSERT(!is_mounted() && bc_);
  return std::move(bc_);
}

void F2fsTestEnv::PutDevice(std::unique_ptr<BcacheMapper> device) {
  ZX_ASSERT(!is_mounted() && !bc_);
  bc_ = std::move(device);
}

TestFile TestDir::CreateFile(std::string_view name) const {
  ZX_ASSERT(get());
  zx::result vnode = get()->Create(name, fs::CreationType::kFile);
  EXPECT_TRUE(vnode.is_ok()) << vnode.status_string();
  if (vnode.is_error()) {
    return {};
  }
  return TestFile(fbl::RefPtr<File>::Downcast(*std::move(vnode)));
}

TestDir TestDir::CreateDir(std::string_view name) const {
  ZX_ASSERT(get());
  zx::result vnode = get()->Create(name, fs::CreationType::kDirectory);
  EXPECT_TRUE(vnode.is_ok()) << vnode.status_string();
  if (vnode.is_error()) {
    return {};
  }
  return TestDir(fbl::RefPtr<Dir>::Downcast(*std::move(vnode)));
}

TestFile TestDir::OpenFile(std::string_view name) const {
  ZX_ASSERT(get());
  return TestFile(fbl::RefPtr<File>::Downcast(OpenChild(*get(), name, false)));
}

TestDir TestDir::OpenDir(std::string_view name) const {
  ZX_ASSERT(get());
  return TestDir(fbl::RefPtr<Dir>::Downcast(OpenChild(*get(), name, true)));
}

TestFile F2fsTestEnv::CreateFileWithoutParent() TA_NO_THREAD_SAFETY_ANALYSIS {
  zx::result nid = fs().GetNodeManager().AllocNid();
  EXPECT_TRUE(nid.is_ok()) << nid.status_string();
  if (nid.is_error()) {
    return {};
  }
  fbl::RefPtr<File> file = fbl::MakeRefCounted<File>(&fs(), *nid, static_cast<umode_t>(S_IFREG));
  file->ClearFlag(InodeInfoFlag::kNewInode);
  EXPECT_EQ(file->Open(nullptr), ZX_OK);
  fs().GetVCache().Add(file.get());
  file->ClearLinkCount();
  file->SetOrphan();
  return TestFile(std::move(file));
}

zx_status_t TestFile::Write(const void *data, size_t len, size_t offset, size_t *out_actual) {
  ZX_ASSERT(get());
  zx::result<zx::stream> stream = get()->CreateStream(ZX_STREAM_MODE_WRITE);
  if (stream.is_error()) {
    return stream.error_value();
  }
  // Since zx_iovec_t::buffer is not a const type, we make a copied buffer and use it.
  auto copied = std::make_unique<uint8_t[]>(len);
  std::memcpy(copied.get(), data, len);
  zx_iovec_t iov = {
      .buffer = copied.get(),
      .capacity = len,
  };
  return stream->writev_at(0, offset, &iov, 1, out_actual);
}

zx_status_t TestFile::Read(void *data, size_t len, size_t offset, size_t *out_actual) {
  ZX_ASSERT(get());
  zx::result<zx::stream> stream = get()->CreateStream(ZX_STREAM_MODE_READ);
  if (stream.is_error()) {
    return stream.error_value();
  }
  zx_iovec_t iov = {
      .buffer = data,
      .capacity = len,
  };
  return stream->readv_at(0, offset, &iov, 1, out_actual);
}

void TestFile::Append(const void *data, size_t len) {
  ZX_ASSERT(get());
  size_t actual = 0;
  ASSERT_EQ(Write(data, len, get()->GetSize(), &actual), ZX_OK);
  ASSERT_EQ(actual, len);
}

void TestFile::ReadAt(void *data, size_t len, size_t offset) {
  size_t actual = 0;
  ASSERT_EQ(Read(data, len, offset, &actual), ZX_OK);
  ASSERT_EQ(actual, len);
}

void TestFile::AppendInline(const void *data, size_t len) TA_NO_THREAD_SAFETY_ANALYSIS {
  ZX_ASSERT(get());
  File &file = *get();
  const size_t offset = file.GetSize();
  if (!file.TestFlag(InodeInfoFlag::kInlineData) || offset + len >= file.MaxInlineData()) {
    return;
  }

  LockedPage inline_page;
  ASSERT_EQ(file.fs()->GetNodeManager().GetNodePage(file.Ino(), &inline_page), ZX_OK);
  inline_page.WaitOnWriteback();
  inline_page->Write(data, file.InlineDataOffset() + offset, len);

  file.SetFlag(InodeInfoFlag::kDataExist);
  inline_page.SetDirty();

  file.SetTime<Timestamps::ModificationTime>();
  file.SetDirty();
  file.SetSize(std::max(file.GetSize(), offset + len));
}

void TestDir::CreateChild(umode_t mode, std::string_view name) const {
  ZX_ASSERT(get());
  zx::result child = get()->CreateWithMode(name, mode);
  ASSERT_TRUE(child.is_ok()) << child.status_string();
  ASSERT_EQ(child->Close(), ZX_OK);
}

void TestDir::DeleteFile(std::string_view name) const {
  ZX_ASSERT(get());
  ASSERT_EQ(get()->Unlink(name, false), ZX_OK);
}

void TestDir::DeleteDir(std::string_view name) const {
  ZX_ASSERT(get());
  ASSERT_EQ(get()->Unlink(name, true), ZX_OK);
}

void TestDir::CheckChildren(std::unordered_set<std::string> children) const {
  ZX_ASSERT(get());
  children.insert(".");

  fs::VdirCookie cookie;
  uint8_t buf[kBlockSize];
  size_t len;

  ASSERT_EQ(get()->Readdir(&cookie, buf, sizeof(buf), &len), ZX_OK);

  uint8_t *buf_ptr = buf;

  while (len > 0 && buf_ptr < buf + kBlockSize) {
    auto entry = reinterpret_cast<const fs::DirectoryEntry *>(buf_ptr);
    size_t entry_size = entry->name_length + sizeof(fs::DirectoryEntry);

    std::string_view entry_name(entry->name, entry->name_length);
    auto iter = children.begin();
    for (; iter != children.end(); ++iter) {
      if (entry_name == *iter) {
        break;
      }
    }

    ASSERT_NE(iter, children.end());
    children.erase(iter);

    buf_ptr += entry_size;
    len -= entry_size;
  }

  ASSERT_TRUE(children.empty());
}

void TestDir::CheckChildrenInBlock(uint64_t bidx, std::unordered_set<std::string> children) const {
  ZX_ASSERT(get());
  if (bidx == 0) {
    children.insert(".");
    children.insert("..");
  }

  if (children.empty()) {
    ASSERT_EQ(get()->FindDataPage(bidx).status_value(), ZX_ERR_NOT_FOUND);
    return;
  }

  auto page_or = get()->FindDataPage(bidx);
  ZX_ASSERT(page_or.is_ok());
  DentryBlock *dentry_blk = page_or->GetAddress<DentryBlock>();
  PageBitmap dentry_bitmap(dentry_blk->dentry_bitmap, kNrDentryInBlock);

  size_t bit_pos = 0;
  while ((bit_pos = dentry_bitmap.FindNextBit(bit_pos)) < kNrDentryInBlock) {
    DirEntry *de = &dentry_blk->dentry[bit_pos];
    uint32_t slots = (LeToCpu(de->name_len) + kNameLen - 1) / kNameLen;

    std::string_view dir_entry_name(reinterpret_cast<char *>(dentry_blk->filename[bit_pos]),
                                    LeToCpu(de->name_len));
    auto iter = children.begin();
    for (; iter != children.end(); ++iter) {
      if (dir_entry_name == *iter) {
        break;
      }
    }

    ASSERT_NE(iter, children.end());
    children.erase(iter);

    bit_pos += slots;
  }

  ASSERT_TRUE(children.empty());
}

void TestDir::CheckInline() const {
  ZX_ASSERT(get());
  ASSERT_TRUE(get()->TestFlag(InodeInfoFlag::kInlineDentry));
  ASSERT_EQ(get()->GetSize(), get()->MaxInlineData());
}

void TestDir::CheckNotInline() const {
  ZX_ASSERT(get());
  ASSERT_FALSE(get()->TestFlag(InodeInfoFlag::kInlineDentry));
  ASSERT_GT(get()->GetSize(), get()->MaxInlineData());
}

}  // namespace f2fs
