// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/f2fs/test/unit/test_env.h"

#include "src/storage/lib/block_client/cpp/fake_block_device.h"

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

F2fsTestEnv::F2fsTestEnv(std::unique_ptr<BcacheMapper> device, TestEnvOptions options)
    : options_(std::move(options)), bc_(std::move(device)) {
  if (options_.mount) {
    Mount();
  }
}

F2fsTestEnv::~F2fsTestEnv() {
  // It removes the hook that a test may leave, so that the device works for the below.
  if (is_mounted() || bc_) {
    SetDeviceHook(nullptr);
  }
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

zx::result<std::unique_ptr<BcacheMapper>> F2fsTestEnv::CreateDevice(const TestEnvOptions &options) {
  auto device = std::make_unique<block_client::FakeBlockDevice>(
      block_client::FakeBlockDevice::Config{.block_count = options.block_count,
                                            .block_size = options.block_size,
                                            .supports_trim = options.supports_trim});
  return CreateBcacheMapper(std::move(device), true);
}

zx::result<std::unique_ptr<BcacheMapper>> F2fsTestEnv::FormatDevice(const TestEnvOptions &options) {
  zx::result bc = CreateDevice(options);
  if (bc.is_error()) {
    return bc.take_error();
  }
  MkfsWorker mkfs(std::move(*bc), options.mkfs_options);
  return mkfs.DoMkfs();
}

void F2fsTestEnv::Format() {
  zx::result device = FormatDevice(options_);
  ASSERT_TRUE(device.is_ok()) << device.status_string();
  bc_ = std::move(*device);
}

void F2fsTestEnv::Mount() {
  ASSERT_FALSE(is_mounted());
  ASSERT_TRUE(bc_);
  // Create a vfs object for unit tests.
  zx::result vfs = ComponentRunner::CreateRunner(loop_.dispatcher());
  ASSERT_TRUE(vfs.is_ok()) << vfs.status_string();
  zx::result readonly = options_.mount_options.GetValue(MountOption::kReadOnly);
  ASSERT_TRUE(readonly.is_ok());
  if (*readonly) {
    vfs->SetReadonly(true);
  }
  zx::result fs = F2fs::Create(nullptr, std::move(bc_), options_.mount_options, (*vfs).get());
  ASSERT_TRUE(fs.is_ok()) << fs.status_string();
  (*fs)->SetVfsForTests(std::move(*vfs));
  fs_ = std::move(*fs);

  zx::result root = fs_->GetVnode(fs_->GetSuperblockInfo().GetRootIno());
  ASSERT_TRUE(root.is_ok()) << root.status_string();
  ASSERT_EQ(root->Open(nullptr), ZX_OK);
  root_ = TestDir(fbl::RefPtr<Dir>::Downcast(*std::move(root)));
}

void F2fsTestEnv::Unmount() {
  ASSERT_TRUE(is_mounted());
  root_.Close();
  fs_->Sync();
  fs_->PutSuper();
  ReleaseDevice();
}

void F2fsTestEnv::Remount() {
  Unmount();
  Mount();
}

void F2fsTestEnv::PowerCut() {
  ASSERT_TRUE(is_mounted());
  root_.Close();
  fs_->GetVCache().ForDirtyVnodesIf([&](fbl::RefPtr<VnodeF2fs> &vnode) {
    vnode->ResetFileCache();
    vnode->ClearDirty();
    return ZX_OK;
  });
  fs_->GetVCache().Reset();

  // destroy f2fs internal modules
  fs_->Reset();
  ReleaseDevice();
}

void F2fsTestEnv::ReleaseDevice() {
  // |fs_| is empty from here, so that F2fsTestEnv does not unmount it again.
  std::unique_ptr<F2fs> fs = std::move(fs_);
  zx::result vfs = fs->TakeVfsForTests();
  ASSERT_TRUE(vfs.is_ok()) << vfs.status_string();
  zx::result bc = fs->TakeBc();
  ASSERT_TRUE(bc.is_ok()) << bc.status_string();
  bc_ = std::move(*bc);
  // Trigger teardown before deleting fs.
  (*vfs).reset();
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

void F2fsTestEnv::SetDeviceHook(BcacheMapper &device, DeviceHook hook) {
  auto fake_device = [](Bcache *bcache) {
    return static_cast<block_client::FakeBlockDevice *>(bcache->GetDevice());
  };
  device.ForEachBcache([&](Bcache *bcache) { fake_device(bcache)->Pause(); });
  device.ForEachBcache([&](Bcache *bcache) { fake_device(bcache)->set_hook(hook); });
  device.ForEachBcache([&](Bcache *bcache) { fake_device(bcache)->Resume(); });
}

void F2fsTestEnv::SetDeviceHook(DeviceHook hook) {
  ZX_ASSERT(is_mounted() || bc_);
  SetDeviceHook(is_mounted() ? fs_->GetBc() : *bc_, std::move(hook));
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
    uint32_t slots = (de->name_len + kNameLen - 1) / kNameLen;

    std::string_view dir_entry_name(reinterpret_cast<char *>(dentry_blk->filename[bit_pos]),
                                    de->name_len);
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
