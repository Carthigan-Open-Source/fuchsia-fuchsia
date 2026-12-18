// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/starnix/tests/syscalls/cpp/test_helper.h"

#include <dirent.h>
#include <elf.h>
#include <fcntl.h>
#include <lib/fit/function.h>
#include <lib/stdcompat/string_view.h>
#include <limits.h>
#include <link.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

#include <algorithm>
#include <chrono>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <limits>
#include <optional>
#include <string_view>
#include <tuple>

#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/fs.h>
#include <linux/input.h>
#include <linux/loop.h>
#include <linux/uinput.h>

#include "src/lib/files/file.h"
#include "src/lib/files/file_descriptor.h"
#include "src/lib/fxl/strings/split_string.h"
#include "src/lib/fxl/strings/string_number_conversions.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"

namespace test_helper {

ForkResult ForkHelper::GenerateForkResult(pid_t pid, int wstatus, int expected_exit_status,
                                          int death_signum) {
  // If we had a normal death signal wired up, only fail if the exit status wasn't expected.
  if (death_signum == 0 && (!WIFEXITED(wstatus) || WEXITSTATUS(wstatus) != expected_exit_status)) {
    auto unexpected_exit = ::testing::AssertionFailure()
                           << "wait_status: WIFEXITED(wstatus) = " << WIFEXITED(wstatus)
                           << ", WEXITSTATUS(wstatus) = " << WEXITSTATUS(wstatus)
                           << ", WTERMSIG(wstatus) = " << WTERMSIG(wstatus);
    return {.subprocess_id = pid,
            .subprocess_exit_status = WEXITSTATUS(wstatus),
            .determined_result = unexpected_exit};
  }
  // If the death signal was set differently, fail if the termination signal didn't match.
  else if (death_signum != 0 && (!WIFSIGNALED(wstatus) || WTERMSIG(wstatus) != death_signum)) {
    auto unexpected_death = ::testing::AssertionFailure()
                            << "wait_status: WIFSIGNALED(wstatus) = " << WIFSIGNALED(wstatus)
                            << ", WEXITSTATUS(wstatus) = " << WEXITSTATUS(wstatus)
                            << ", WTERMSIG(wstatus) = " << WTERMSIG(wstatus);
    return {.subprocess_id = pid,
            .subprocess_exit_status = WEXITSTATUS(wstatus),
            .determined_result = unexpected_death};
  }
  // Otherwise, we can mark this forked process as successful.
  else {
    return {.subprocess_id = pid,
            .subprocess_exit_status = WEXITSTATUS(wstatus),
            .determined_result = testing::AssertionSuccess()};
  }
}

std::vector<ForkResult> ForkHelper::WaitForChildrenInternal(bool no_hang) {
  std::vector<ForkResult> results;
  int options = no_hang ? WNOHANG : 0;
  for (auto it = child_pids_.begin(); wait_for_all_children_ || it != child_pids_.end();) {
    int wstatus;
    pid_t target_pid = wait_for_all_children_ ? -1 : *it;
    pid_t pid = HANDLE_EINTR(waitpid(target_pid, &wstatus, options));
    if (pid == 0) {
      if (wait_for_all_children_) {
        break;
      }
      ++it;
      continue;
    }
    if (pid == -1) {
      if (errno == ECHILD) {
        if (wait_for_all_children_) {
          // No more children, reaping is done.
          child_pids_.clear();
          break;
        }
        // If we are waiting for specific children, ECHILD means target_pid is not waitable
        // (typically because it was already reaped manually).
        it = child_pids_.erase(it);
        continue;
      }

      // Another error is unexpected, so we'll push that to the results stack.
      auto unexpected_failure = testing::AssertionFailure()
                                << "wait error: " << strerror(errno) << "(" << errno << ")";
      results.push_back({.subprocess_id = pid,
                         .subprocess_exit_status = errno,
                         .determined_result = unexpected_failure});
      if (wait_for_all_children_) {
        break;
      }
      it = child_pids_.erase(it);
      continue;
    }

    if (wait_for_all_children_) {
      it = std::ranges::find(child_pids_, pid);
    }

    if (WIFSTOPPED(wstatus)) {
      // A ptraced child reports stops to waitpid(..., 0) even without WUNTRACED. If
      // KillChildrenOnDestroy is enabled or a non-blocking reap is running before killing
      // children, leave the still-living child in child_pids_ so it can be killed and reaped;
      // otherwise remove it so ~ForkHelper() does not block waiting for it again.
      if (it != child_pids_.end()) {
        if (kill_children_on_destroy_ || no_hang) {
          ++it;
        } else {
          it = child_pids_.erase(it);
        }
      }
      if (!no_hang) {
        results.push_back(GenerateForkResult(pid, wstatus, expected_exit_status_, death_signum_));
        break;
      }
      continue;
    }

    if (it != child_pids_.end()) {
      it = child_pids_.erase(it);
    }
    results.push_back(GenerateForkResult(pid, wstatus, expected_exit_status_, death_signum_));
  }

  return results;
}

ForkHelper::ForkHelper() {
  // Ensure that all children will ends up being parented to the process that
  // created the helper.
  prctl(PR_SET_CHILD_SUBREAPER, 1);
}

ForkHelper::~ForkHelper() {
  if (kill_children_on_destroy_) {
    EXPECT_TRUE(KillChildren());
  } else {
    EXPECT_TRUE(WaitForChildren());
  }
}

void ForkHelper::OnlyWaitForForkedChildren() { wait_for_all_children_ = false; }

void ForkHelper::KillChildrenOnDestroy() { kill_children_on_destroy_ = true; }

testing::AssertionResult ForkHelper::KillChildren() {
  testing::AssertionResult final_result = testing::AssertionSuccess();
  auto reap_and_check = [this, &final_result](bool no_hang) {
    for (const auto &result : WaitForChildrenInternal(no_hang)) {
      if (result.determined_result != testing::AssertionSuccess()) {
        final_result = result.determined_result;
      }
    }
    return child_pids_.empty();
  };

  int previous_death_signum = death_signum_;
  if (!reap_and_check(/*no_hang=*/true)) {
    for (pid_t pid : child_pids_) {
      EXPECT_THAT(kill(pid, SIGKILL), AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(ESRCH)));
    }
    ExpectSignal(SIGKILL);
  }

  // Wait for all remaining children, and ensure none failed.
  reap_and_check(/*no_hang=*/false);
  ExpectSignal(previous_death_signum);
  return final_result;
}

void ForkHelper::ExpectSignal(int signum) { death_signum_ = signum; }

void ForkHelper::ExpectExitValue(int value) { expected_exit_status_ = value; }

testing::AssertionResult ForkHelper::WaitForChildren() {
  for (const auto &result : WaitForChildrenInternal()) {
    if (result.determined_result != testing::AssertionSuccess()) {
      return result.determined_result;
    }
  }

  return testing::AssertionSuccess();
}

ForkResult ForkHelper::WaitForChild(pid_t child_pid) {
  return WaitForChild(child_pid, expected_exit_status_, death_signum_);
}

ForkResult ForkHelper::WaitForChild(pid_t child_pid, int expected_exit_status, int death_signum) {
  int wstatus;
  pid_t pid = HANDLE_EINTR(waitpid(child_pid, &wstatus, 0));
  if (pid == -1) {
    auto unexpected_failure = testing::AssertionFailure()
                              << "wait error: " << strerror(errno) << "(" << errno << ")";
    return {.subprocess_id = pid,
            .subprocess_exit_status = errno,
            .determined_result = unexpected_failure};
  }

  if (!WIFSTOPPED(wstatus) || !kill_children_on_destroy_) {
    std::erase(child_pids_, pid);
  }

  return GenerateForkResult(pid, wstatus, expected_exit_status, death_signum);
}

std::vector<ForkResult> ForkHelper::WaitForChildrenWithResults() {
  return WaitForChildrenInternal();
}

pid_t ForkHelper::RunInForkedProcess(fit::function<void()> action) {
  // Flush parent buffers before forking to prevent the child from double-flushing them.
  fflush(nullptr);
  pid_t pid = fork();
  if (pid < 0) {
    int err = errno;
    ADD_FAILURE() << "fork() failed: " << strerror(err) << " (" << err << ")";
    errno = err;
    return -1;
  }
  if (pid != 0) {
    child_pids_.push_back(pid);
    return pid;
  }
  child_pids_.clear();
  action();
  if (testing::Test::IsSkipped()) {
    ADD_FAILURE() << "GTEST_SKIP() cannot be used inside ForkHelper::RunInForkedProcess; "
                     "check preconditions in the parent before forking.";
  }
  // Flush buffers before exiting to ensure failures are logged. Unlike exit(), _exit() bypasses
  // flushing.
  fflush(nullptr);
  _exit(testing::Test::HasFailure());
}

int CloneHelper::LambdaWrapper(void *action_ptr) {
  auto *cloned = static_cast<ClonedAction *>(action_ptr);
  cloned->action();
  if (testing::Test::IsSkipped()) {
    ADD_FAILURE() << "GTEST_SKIP() cannot be used inside CloneHelper::runInClonedChild; "
                     "check preconditions in the parent before cloning.";
  }
  if (cloned->flush_stdio) {
    fflush(nullptr);
  }
  return testing::Test::HasFailure();
}

CloneHelper::CloneHelper() {
  // Stack setup
  this->_childStack =
      static_cast<uint8_t *>(mmap(nullptr, CloneHelper::_childStackSize, PROT_WRITE | PROT_READ,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  if (this->_childStack == MAP_FAILED) {
    int err = errno;
    ADD_FAILURE() << "CloneHelper mmap failed: " << strerror(err) << " (" << err << ")";
    errno = err;
    this->_childStackBegin = nullptr;
    return;
  }
  this->_childStackBegin = this->_childStack + CloneHelper::_childStackSize;
}

CloneHelper::~CloneHelper() {
  if (this->_childStack != MAP_FAILED) {
    munmap(this->_childStack, CloneHelper::_childStackSize);
  }
}

int CloneHelper::runInClonedChild(unsigned int cloneFlags, int (*childFunction)(void *)) {
  if (this->_childStackBegin == nullptr) {
    ADD_FAILURE() << "CloneHelper stack allocation failed";
    errno = ENOMEM;
    return -1;
  }
  if (!(cloneFlags & CLONE_VM)) {
    fflush(nullptr);
  }
  int pid = clone(childFunction, this->_childStackBegin, cloneFlags, nullptr);
  int err = errno;
  EXPECT_THAT(pid, SyscallSucceeds());
  errno = err;
  return pid;
}

int CloneHelper::runInClonedChild(unsigned int cloneFlags, std::function<void()> action) {
  if (this->_childStackBegin == nullptr) {
    ADD_FAILURE() << "CloneHelper stack allocation failed";
    errno = ENOMEM;
    return -1;
  }
  const bool flush_stdio = !(cloneFlags & CLONE_VM);
  if (flush_stdio) {
    fflush(nullptr);
  }
  actions_.push_back(std::make_unique<ClonedAction>(ClonedAction{
      .action = std::move(action),
      .flush_stdio = flush_stdio,
  }));
  int pid = clone(LambdaWrapper, this->_childStackBegin, cloneFlags, actions_.back().get());
  int err = errno;
  EXPECT_THAT(pid, SyscallSucceeds());
  errno = err;
  return pid;
}

int CloneHelper::sleep_1sec(void *) {
  struct timespec res;
  res.tv_sec = 1;
  res.tv_nsec = 0;
  clock_nanosleep(CLOCK_MONOTONIC, 0, &res, &res);
  return 0;
}

int CloneHelper::doNothing(void *) { return 0; }

SignalMaskHelper::SignalMaskHelper() { sigemptyset(&this->_sigmaskCopy); }

SignalMaskHelper::~SignalMaskHelper() { restoreSigmask(); }

void SignalMaskHelper::blockSignal(int signal) {
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, signal);
  if (sigprocmask(SIG_BLOCK, &set, sigmask_saved_ ? nullptr : &this->_sigmaskCopy) == 0) {
    sigmask_saved_ = true;
  } else {
    int err = errno;
    ADD_FAILURE() << "sigprocmask(SIG_BLOCK) failed: " << strerror(err) << " (" << err << ")";
    errno = err;
  }
}

void SignalMaskHelper::waitForSignal(int signal) {
  sigset_t wait_set;
  sigemptyset(&wait_set);
  sigaddset(&wait_set, signal);
  int sig;
  int result = static_cast<int>(TEMP_FAILURE_RETRY(sigwait(&wait_set, &sig)));
  ASSERT_EQ(result, 0);
  ASSERT_EQ(sig, signal);
}

int SignalMaskHelper::timedWaitForSignal(int signal, time_t msec, siginfo_t *siginfo) {
  sigset_t wait_set;
  sigemptyset(&wait_set);
  sigaddset(&wait_set, signal);
  siginfo_t local_siginfo;
  struct timespec ts = {
      .tv_sec = msec / 1000,
      .tv_nsec = (msec % 1000) * 1000000,
  };
  siginfo_t *target_info = siginfo ? siginfo : &local_siginfo;
  return static_cast<int>(TEMP_FAILURE_RETRY(sigtimedwait(&wait_set, target_info, &ts)));
}

void SignalMaskHelper::restoreSigmask() {
  if (sigmask_saved_) {
    SAFE_SYSCALL(sigprocmask(SIG_SETMASK, &this->_sigmaskCopy, nullptr));
    sigmask_saved_ = false;
  }
}

ScopedTempFD::ScopedTempFD() : name_(get_tmp_path() + "/proc_test_file_XXXXXX") {
  fd_ = fbl::unique_fd(mkstemp(name_.data()));
}

ScopedTempFD::ScopedTempFD(ScopedTempFD &&other) noexcept
    : name_(std::move(other.name_)), fd_(std::move(other.fd_)) {}

ScopedTempFD &ScopedTempFD::operator=(ScopedTempFD &&other) noexcept {
  name_ = std::move(other.name_);
  fd_ = std::move(other.fd_);
  return *this;
}

ScopedTempDir::ScopedTempDir() : ScopedTempDir(get_tmp_path()) {}

ScopedTempDir::ScopedTempDir(const std::string &parent_path) {
  path_ = parent_path + "/testdirXXXXXX";
  if (!mkdtemp(path_.data())) {
    path_.clear();
  }
}

ScopedTempDir::~ScopedTempDir() {
  if (!path_.empty()) {
    RecursiveUnmountAndRemove(path_);
  }
}

ScopedTempSymlink::ScopedTempSymlink(const char *target_path) {
  std::string prefix = get_tmp_path() + "/syscall_test_symlink_";
  size_t retries = 100;
  while (retries--) {
    std::string path = prefix + RandomHexString(6);
    if (symlink(target_path, path.c_str()) == 0) {
      path_ = path;
      return;
    }
  }
  path_.clear();
}

ScopedTempSymlink::~ScopedTempSymlink() {
  if (!path_.empty()) {
    unlink(path_.c_str());
  }
}

namespace {

fit::result<int, std::string> ReadSysctl(const std::string &path) {
  fbl::unique_fd fd(HANDLE_EINTR(open(path.c_str(), O_RDONLY)));
  std::string content;
  if (!fd.is_valid() || !files::ReadFileDescriptorToString(fd.get(), &content)) {
    return fit::error(errno);
  }
  return fit::ok(std::move(content));
}

fit::result<int> WriteSysctl(const std::string &path, std::string_view value) {
  fbl::unique_fd fd(HANDLE_EINTR(open(path.c_str(), O_WRONLY | O_TRUNC)));
  if (!fd.is_valid() ||
      !fxl::WriteFileDescriptor(fd.get(), value.data(), static_cast<ssize_t>(value.size()))) {
    return fit::error(errno);
  }
  return fit::ok();
}

}  // namespace

fit::result<int, ScopedSysctl> ScopedSysctl::Create(std::string path) {
  auto prev = ReadSysctl(path);
  if (prev.is_error()) {
    return prev.take_error();
  }
  ScopedSysctl sysctl;
  sysctl.path_ = std::move(path);
  sysctl.previous_value_ = std::move(prev.value());
  sysctl.restore_ = true;
  return fit::ok(std::move(sysctl));
}

fit::result<int, ScopedSysctl> ScopedSysctl::Create(std::string path, std::string_view value) {
  auto sysctl = Create(std::move(path));
  if (sysctl.is_error()) {
    return sysctl.take_error();
  }
  if (auto res = WriteSysctl(sysctl.value().path_, value); res.is_error()) {
    sysctl.value().restore_ = false;
    return res.take_error();
  }
  return sysctl;
}

ScopedSysctl::ScopedSysctl(ScopedSysctl &&other) noexcept
    : path_(std::move(other.path_)),
      previous_value_(std::move(other.previous_value_)),
      restore_(other.restore_) {
  other.restore_ = false;
}

ScopedSysctl &ScopedSysctl::operator=(ScopedSysctl &&other) noexcept {
  if (this != &other) {
    Restore();
    path_ = std::move(other.path_);
    previous_value_ = std::move(other.previous_value_);
    restore_ = other.restore_;
    other.restore_ = false;
  }
  return *this;
}

ScopedSysctl::~ScopedSysctl() { Restore(); }

void ScopedSysctl::Restore() {
  if (restore_) {
    if (auto res = WriteSysctl(path_, previous_value_); res.is_error()) {
      ADD_FAILURE() << path_ << ": " << strerror(res.error_value());
    }
    restore_ = false;
  }
}

fit::result<int, ScopedSysctl> ScopedSysctl::PerfEventParanoid(int value) {
  return Create(kPerfEventParanoidPath, std::to_string(value));
}

ScopedSigAction::ScopedSigAction(int signum, const struct sigaction &act) : signum_(signum) {
  int res = sigaction(signum_, &act, &oldact_);
  EXPECT_THAT(res, SyscallSucceeds());
  if (res == 0) {
    active_ = true;
  }
}

ScopedSigAction::ScopedSigAction(int signum, sighandler_t handler, int flags)
    : ScopedSigAction(signum, [handler, flags] {
        struct sigaction act = {};
        act.sa_handler = handler;
        act.sa_flags = flags;
        sigemptyset(&act.sa_mask);
        return act;
      }()) {}

ScopedSigAction::ScopedSigAction(int signum, void (*sigaction_handler)(int, siginfo_t *, void *),
                                 int flags)
    : ScopedSigAction(signum, [sigaction_handler, flags] {
        struct sigaction act = {};
        act.sa_sigaction = sigaction_handler;
        act.sa_flags = flags | SA_SIGINFO;
        sigemptyset(&act.sa_mask);
        return act;
      }()) {}

ScopedSigAction::~ScopedSigAction() {
  if (active_) {
    EXPECT_THAT(sigaction(signum_, &oldact_, nullptr), SyscallSucceeds());
  }
}

ScopedSocketPair::ScopedSocketPair(int type) {
  auto result = Create(AF_UNIX, type, 0);
  EXPECT_THAT(result, SyscallResultIsOk());
  if (result.is_ok()) {
    *this = std::move(result.value());
  }
}

fit::result<int, ScopedSocketPair> ScopedSocketPair::Create(int domain, int type, int protocol) {
  int raw_fds[2] = {-1, -1};
  if (socketpair(domain, type, protocol, raw_fds) != 0) {
    return fit::error(errno);
  }
  return fit::ok(ScopedSocketPair(fbl::unique_fd(raw_fds[0]), fbl::unique_fd(raw_fds[1])));
}

std::string get_tmp_path() {
  static std::string tmp_path = [] {
    const char *tmp = getenv("TEST_TMPDIR");
    if (tmp == nullptr)
      tmp = "/tmp";
    return tmp;
  }();
  return tmp_path;
}

std::string GetSystemDynamicLinkerPath() {
  fbl::unique_fd fd(open("/proc/self/exe", O_RDONLY));
  if (!fd) {
    return "";
  }
  ElfW(Ehdr) ehdr;
  if (read(fd.get(), &ehdr, sizeof(ehdr)) != sizeof(ehdr)) {
    return "";
  }
  if (memcmp(ehdr.e_ident, ELFMAG, SELFMAG) != 0) {
    return "";
  }
  std::vector<ElfW(Phdr)> phdrs(ehdr.e_phnum);
  if (pread(fd.get(), phdrs.data(), ehdr.e_phnum * sizeof(ElfW(Phdr)), ehdr.e_phoff) !=
      static_cast<ssize_t>(ehdr.e_phnum * sizeof(ElfW(Phdr)))) {
    return "";
  }
  for (const auto &phdr : phdrs) {
    if (phdr.p_type == PT_INTERP) {
      std::string interp(phdr.p_filesz, '\0');
      if (pread(fd.get(), interp.data(), phdr.p_filesz, phdr.p_offset) ==
          static_cast<ssize_t>(phdr.p_filesz)) {
        if (!interp.empty() && interp.back() == '\0') {
          interp.pop_back();
        }
        return interp;
      }
    }
  }
  return "";
}

std::string GetTestResourcePath(const std::string &resource) {
  std::filesystem::path test_file = std::filesystem::path("data") / resource;
  return test_file.string();
}

namespace {
std::optional<MemoryMapping> parse_mapping_entry(std::string_view line) {
  // format:
  // start-end perms offset device inode path
  std::vector<std::string_view> parts =
      fxl::SplitString(line, " ", fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty);
  if (parts.size() < 5) {
    return std::nullopt;
  }
  std::vector<std::string_view> addrs =
      fxl::SplitString(parts[0], "-", fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty);
  if (addrs.size() != 2) {
    return std::nullopt;
  }

  uintptr_t start;
  uintptr_t end;

  if (!fxl::StringToNumberWithError(addrs[0], &start, fxl::Base::k16) ||
      !fxl::StringToNumberWithError(addrs[1], &end, fxl::Base::k16)) {
    return std::nullopt;
  }

  size_t offset;
  size_t inode;
  if (!fxl::StringToNumberWithError(parts[2], &offset, fxl::Base::k16) ||
      !fxl::StringToNumberWithError(parts[4], &inode, fxl::Base::k10)) {
    return std::nullopt;
  }

  std::string pathname;
  if (parts.size() > 5) {
    // Padded headers place the pathname at column 73 (preserving any leading spaces in the
    // filename); unpadded short headers start at the first pathname character; wide headers whose
    // inode runs past column 73 start one space after the inode.
    constexpr size_t kPaddedPathColumn = 73;
    const size_t after_inode =
        static_cast<size_t>(parts[4].data() - line.data()) + parts[4].size() + 1;
    const size_t first_path_char = static_cast<size_t>(parts[5].data() - line.data());
    pathname =
        std::string(line.substr(std::clamp(kPaddedPathColumn, after_inode, first_path_char)));
  }

  return MemoryMapping{
      .start = start,
      .end = end,
      .perms = std::string(parts[1]),
      .offset = offset,
      .device = std::string(parts[3]),
      .inode = inode,
      .pathname = pathname,
  };
}

std::optional<size_t> parse_field_in_kb(std::string_view value) {
  const std::string_view suffix = " kB";
  if (!value.ends_with(suffix)) {
    return std::nullopt;
  }

  value.remove_suffix(suffix.length());
  size_t result;
  if (!fxl::StringToNumberWithError(value, &result, fxl::Base::k10)) {
    return std::nullopt;
  }
  return result;
}

std::optional<std::pair<std::string_view, std::string_view>> split_proc_field(
    std::string_view line) {
  std::vector<std::string_view> fields =
      fxl::SplitString(line, ":", fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty);
  if (fields.size() != 2) {
    return std::nullopt;
  }
  return std::pair{fields[0], fields[1]};
}

bool parse_smaps_entry_line(std::string_view line, MemoryMappingExt *active_mapping) {
  if (line.starts_with("VmFlags:")) {
    active_mapping->vm_flags =
        fxl::SplitStringCopy(line.substr(std::string_view("VmFlags:").size()), " ",
                             fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty);
    return true;
  }
  std::optional<std::pair<std::string_view, std::string_view>> field = split_proc_field(line);
  if (!field || field->first.find_first_of(" \t") != std::string_view::npos) {
    return false;
  }
  static constexpr std::pair<std::string_view, size_t MemoryMappingExt::*> kKbFields[] = {
      {"Size", &MemoryMappingExt::size},
      {"Rss", &MemoryMappingExt::rss},
      {"Pss", &MemoryMappingExt::pss},
      {"Pss_Dirty", &MemoryMappingExt::pss_dirty},
      {"Shared_Clean", &MemoryMappingExt::shared_clean},
      {"Shared_Dirty", &MemoryMappingExt::shared_dirty},
      {"Private_Clean", &MemoryMappingExt::private_clean},
      {"Private_Dirty", &MemoryMappingExt::private_dirty},
      {"Referenced", &MemoryMappingExt::referenced},
      {"Anonymous", &MemoryMappingExt::anonymous},
      {"Swap", &MemoryMappingExt::swap},
      {"SwapPss", &MemoryMappingExt::swap_pss},
      {"Locked", &MemoryMappingExt::locked},
  };
  for (const auto &[name, member] : kKbFields) {
    if (field->first == name) {
      std::optional<size_t> parsed = parse_field_in_kb(field->second);
      if (!parsed) {
        return false;
      }
      active_mapping->*member = *parsed;
      return true;
    }
  }
  return true;
}
}  // namespace

std::map<std::string, size_t> ParseFieldsInKb(std::string_view contents) {
  std::map<std::string, size_t> out;
  for (const auto &line :
       fxl::SplitString(contents, "\n", fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty)) {
    if (auto field = split_proc_field(line)) {
      if (std::optional<size_t> val = parse_field_in_kb(field->second)) {
        out.emplace(std::string(field->first), *val);
      }
    }
  }
  return out;
}

std::optional<size_t> GetStatusFieldInKb(const std::string &status_path,
                                         std::string_view field_name) {
  std::string status;
  if (!files::ReadFileToString(status_path, &status)) {
    return std::nullopt;
  }

  for (const auto &line :
       fxl::SplitString(status, "\n", fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty)) {
    if (auto field = split_proc_field(line); field && field->first == field_name) {
      return parse_field_in_kb(field->second);
    }
  }
  return std::nullopt;
}

std::optional<MemoryMapping> find_memory_mapping(fit::function<bool(const MemoryMapping &)> match,
                                                 std::string_view maps) {
  std::vector<std::string_view> lines =
      fxl::SplitString(maps, "\n", fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty);
  for (auto line : lines) {
    std::optional<MemoryMapping> mapping = parse_mapping_entry(line);
    if (!mapping) {
      return std::nullopt;
    }

    if (match(*mapping)) {
      return mapping;
    }
  }
  return std::nullopt;
}

std::optional<MemoryMapping> find_memory_mapping(uintptr_t addr, std::string_view maps) {
  return find_memory_mapping(
      [addr](const MemoryMapping &mapping) { return mapping.start <= addr && addr < mapping.end; },
      maps);
}

std::optional<std::vector<MemoryMappingExt>> parse_memory_mappings_ext(std::string_view maps) {
  std::vector<std::string_view> lines =
      fxl::SplitString(maps, "\n", fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty);
  std::vector<MemoryMappingExt> out;
  for (auto line : lines) {
    if (std::optional<MemoryMapping> maybe_new_mapping = parse_mapping_entry(line)) {
      out.emplace_back(*maybe_new_mapping);
      continue;
    }
    if (out.empty() || !parse_smaps_entry_line(line, &out.back())) {
      return std::nullopt;
    }
  }
  return out;
}

std::optional<MemoryMappingExt> find_memory_mapping_ext(
    fit::function<bool(const MemoryMappingExt &)> match, std::string_view maps) {
  std::optional<std::vector<MemoryMappingExt>> mappings = parse_memory_mappings_ext(maps);
  if (!mappings) {
    return std::nullopt;
  }
  for (auto &mapping : *mappings) {
    if (match(mapping)) {
      return std::move(mapping);
    }
  }
  return std::nullopt;
}

std::optional<MemoryMappingExt> find_memory_mapping_ext(uintptr_t addr, std::string_view maps) {
  return find_memory_mapping_ext(
      [addr](const MemoryMappingExt &mapping) {
        return mapping.start <= addr && addr < mapping.end;
      },
      maps);
}

std::ostream &operator<<(std::ostream &os, const MemoryMappingExt &mapping) {
  os << "\tstart:\t0x" << std::hex << mapping.start << "\n";
  os << "\tend:\t0x" << std::hex << mapping.end << "\n";
  os << "\tperms:\t" << mapping.perms << "\n";
  os << "\toffset:\t0x" << mapping.offset << std::dec << "\n";
  os << "\tdevice:\t" << mapping.device << "\n";
  os << "\tinode:\t" << mapping.inode << "\n";
  os << "\tpath:\t" << mapping.pathname << "\n";
  os << "\tsize:\t" << mapping.size << "\n";
  os << "\trss:\t" << mapping.rss << "\n";
  os << "\tpss:\t" << mapping.pss << "\n";
  os << "\tpss_dirty:\t" << mapping.pss_dirty << "\n";
  os << "\tshared_clean:\t" << mapping.shared_clean << "\n";
  os << "\tshared_dirty:\t" << mapping.shared_dirty << "\n";
  os << "\tprivate_clean:\t" << mapping.private_clean << "\n";
  os << "\tprivate_dirty:\t" << mapping.private_dirty << "\n";
  os << "\treferenced:\t" << mapping.referenced << "\n";
  os << "\tanonymous:\t" << mapping.anonymous << "\n";
  os << "\tswap:\t" << mapping.swap << "\n";
  os << "\tswap_pss:\t" << mapping.swap_pss << "\n";
  os << "\tlocked:\t" << mapping.locked << "\n";
  os << "\tflags:\t";
  for (auto &vm_flag : mapping.vm_flags) {
    os << vm_flag << " ";
  }
  return os;
}

std::string RandomHexString(size_t length) {
  constexpr char kHexCharacters[] = "0123456789ABCDEF";
  constexpr size_t kRadix = sizeof(kHexCharacters) - 1;

  std::string value(length, '\0');
  for (size_t i = 0; i < length; ++i) {
    value[i] = kHexCharacters[random() % kRadix];
  }

  return value;
}

bool HasSysAdmin() { return HasCapability(CAP_SYS_ADMIN); }

bool IsStarnix() {
  struct utsname buf;
  return uname(&buf) == 0 && strstr(buf.release, "starnix") != nullptr;
}

bool IsPrivilegedTestEnvironment() {
  const char *val = getenv("TEST_REQUIRE_PRIVILEGES");
  return val != nullptr && std::string_view(val) == "1";
}

namespace internal {

// NOLINTNEXTLINE(misc-unconventional-assign-operator)
void SkipOrFail::operator=(const ::testing::Message &extra_msg) const {
  const std::string extra = extra_msg.GetString();
  std::string msg(prefix_);
  if (!extra.empty()) {
    msg.append(": ");
    msg.append(extra);
  }
  if (IsPrivilegedTestEnvironment()) {
    msg.append(" (privileged test runner requires precondition)");
    GTEST_MESSAGE_AT_(file_, line_, msg.c_str(), ::testing::TestPartResult::kFatalFailure);
  } else {
    GTEST_MESSAGE_AT_(file_, line_, msg.c_str(), ::testing::TestPartResult::kSkip);
  }
}

}  // namespace internal

bool IsKernelVersionAtLeast(int min_major, int min_minor) {
  struct utsname buf;
  int major, minor;
  if (uname(&buf) != 0) {
    return false;
  }
  if (sscanf(buf.release, "%d.%d:", &major, &minor) != 2) {
    return false;
  }
  return major > min_major || (major == min_major && minor >= min_minor);
}

void RecursiveUnmountAndRemove(const std::string &path) {
  if (HasSysAdmin()) {
    // Repeatedly call umount to handle shadowed mounts properly.
    do {
      errno = 0;
      ASSERT_THAT(umount2(path.c_str(), MNT_DETACH),
                  AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EINVAL)))
          << path;
    } while (errno != EINVAL);
  }

  int dir_fd = open(path.c_str(), O_DIRECTORY | O_NOFOLLOW | O_RDONLY);
  if (dir_fd >= 0) {
    std::vector<std::pair<std::string, unsigned char>> entries;

    // Use getdents64 directly to avoid EOVERFLOW on 32-bit architectures
    // when the filesystem returns 64-bit inode numbers or offsets.
    struct linux_dirent64 {
      uint64_t d_ino;
      int64_t d_off;
      unsigned short d_reclen;
      unsigned char d_type;
      char d_name[];
    };

    std::vector<uint8_t> buffer(32768);
    while (true) {
      long nread = syscall(SYS_getdents64, dir_fd, buffer.data(), buffer.size());
      if (nread == -1) {
        ADD_FAILURE() << "getdents64 failed: " << std::strerror(errno);
        break;
      }
      if (nread == 0) {
        break;
      }

      long bpos = 0;
      while (bpos < nread) {
        ASSERT_EQ(bpos % 8, 0);
        auto d = reinterpret_cast<linux_dirent64 *>(buffer.data() + bpos);
        std::string name(d->d_name);
        if (name != "." && name != "..") {
          entries.push_back({name, d->d_type});
        }
        bpos += d->d_reclen;
      }
    }

    for (const auto &entry : entries) {
      std::string subpath = std::string(path) + "/" + entry.first;
      if (entry.second == DT_DIR) {
        RecursiveUnmountAndRemove(subpath);
      } else {
        EXPECT_THAT(unlink(subpath.c_str()), SyscallSucceeds()) << subpath;
      }
    }
    close(dir_fd);
    EXPECT_THAT(rmdir(path.c_str()), SyscallSucceeds()) << path;
  }
}

int MemFdCreate(const char *name, unsigned int flags) {
  return static_cast<int>(syscall(SYS_memfd_create, name, flags));
}

int PidFdOpen(pid_t pid, unsigned int flags) {
  return static_cast<int>(syscall(SYS_pidfd_open, pid, flags));
}

int PidFdGetFd(int pidfd, int targetfd, unsigned int flags) {
#ifndef SYS_pidfd_getfd
#if defined(__aarch64__) || defined(__x86_64__) || defined(__riscv)
#define SYS_pidfd_getfd 438
#else
#error SYS_pidfd_getfd needs a definition for this architecture.
#endif
#endif
  return static_cast<int>(syscall(SYS_pidfd_getfd, pidfd, targetfd, flags));
}

// Attempts to read a byte from the given memory address.
// Returns whether the read succeeded or not.
bool TryRead(uintptr_t addr) {
  fbl::unique_fd mem_fd(MemFdCreate("try_read", O_WRONLY));
  EXPECT_TRUE(mem_fd.is_valid());

  return write(mem_fd.get(), reinterpret_cast<void *>(addr), 1) == 1;
}

// Attempts to write a zero byte to the given memory address.
// Returns whether the write succeeded or not.
bool TryWrite(uintptr_t addr) {
  fbl::unique_fd zero_fd(open("/dev/zero", O_RDONLY));
  EXPECT_TRUE(zero_fd.is_valid());

  return read(zero_fd.get(), reinterpret_cast<void *>(addr), 1) == 1;
}

testing::AssertionResult WaitUntilBlocked(pid_t target, bool ignore_tracer) {
  return WaitForTaskState(target, target, [ignore_tracer](std::string_view state) {
    return state == "S" || (!ignore_tracer && (state == "t" || state == "T"));
  });
}

testing::AssertionResult WaitUntilZombie(pid_t target) {
  return WaitForTaskState(target, target,
                          [](std::string_view state) { return cpp23::contains(state, 'Z'); });
}

std::optional<std::string_view> GetTaskState(std::string_view stat) {
  // From https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html, the name of the executable
  // is the second field, and is the only field in parenthesis. Task state is the field
  // immediately following it.
  size_t last_paren = stat.rfind(')');
  if (last_paren != std::string_view::npos && last_paren + 2 < stat.size()) {
    return stat.substr(last_paren + 2, 1);
  }
  return std::nullopt;
}

testing::AssertionResult WaitForTaskState(pid_t pid, pid_t tid,
                                          fit::function<bool(std::string_view)> predicate) {
  std::string stat_path = (pid == tid) ? fxl::StringPrintf("/proc/%d/stat", pid)
                                       : fxl::StringPrintf("/proc/%d/task/%d/stat", pid, tid);
  std::string stat_buf;
  for (int i = 0; i < 100000; i++) {
    if (!files::ReadFileToString(stat_path, &stat_buf)) {
      return testing::AssertionFailure() << "Failed to read " << stat_path;
    }

    if (auto task_state = GetTaskState(stat_buf); task_state && predicate(*task_state)) {
      return testing::AssertionSuccess();
    }
    usleep(1000);  // Sleep for 1ms to avoid busy-looping.
  }
  return testing::AssertionFailure() << "Failed to wait for task with PID=" << pid << " TID=" << tid
                                     << " to reach state. Final state: " << stat_buf;
}

// This variable is accessed from within a signal handler and thus must be declared volatile.
static volatile void *expected_fault_address;

testing::AssertionResult TestThatAccessSegfaults(void *test_address, AccessType type) {
  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([test_address, type] {
    ScopedSigAction scoped_sigsegv(SIGSEGV, [](int signo, siginfo_t *info, void *ucontext) {
      if (signo == SIGSEGV && info->si_addr == expected_fault_address) {
        _exit(EXIT_SUCCESS);
      } else {
        _exit(EXIT_FAILURE);
      }
    });
    expected_fault_address = test_address;
    if (type == AccessType::Read) {
      *static_cast<volatile std::byte *>(test_address);
    } else {
      *static_cast<volatile std::byte *>(test_address) = std::byte{};
    }
    FAIL() << "Must have observed segfault after access.";
  });
  return helper.WaitForChildren();
}

ScopedLoopDevice::ScopedLoopDevice(fbl::unique_fd dev_fd, std::string device_path)
    : dev_fd_(std::move(dev_fd)), device_path_(std::move(device_path)) {}

fit::result<int, ScopedLoopDevice> ScopedLoopDevice::Create(int image_fd) {
  fbl::unique_fd loop_control(open("/dev/loop-control", O_RDWR | O_CLOEXEC));
  if (!loop_control.is_valid()) {
    return fit::error(errno);
  }
  int num = ioctl(loop_control.get(), LOOP_CTL_GET_FREE, nullptr);
  if (num < 0) {
    return fit::error(errno);
  }
  std::string device_path = "/dev/loop" + std::to_string(num);
  int mode = fcntl(image_fd, F_GETFL) & O_ACCMODE;
  int dev_flags = (mode == O_RDONLY) ? O_RDONLY : O_RDWR;
  fbl::unique_fd dev_fd(open(device_path.c_str(), dev_flags | O_CLOEXEC));
  if (!dev_fd.is_valid()) {
    return fit::error(errno);
  }
  if (ioctl(dev_fd.get(), LOOP_SET_FD, image_fd) < 0) {
    return fit::error(errno);
  }
  return fit::ok(ScopedLoopDevice(std::move(dev_fd), std::move(device_path)));
}

ScopedLoopDevice &ScopedLoopDevice::operator=(ScopedLoopDevice &&other) noexcept {
  if (this == &other) {
    return *this;
  }
  Detach();
  dev_fd_ = std::move(other.dev_fd_);
  device_path_ = std::move(other.device_path_);
  return *this;
}

ScopedLoopDevice::~ScopedLoopDevice() { Detach(); }

void ScopedLoopDevice::Detach() {
  if (dev_fd_.is_valid()) {
    ioctl(dev_fd_.get(), LOOP_CLR_FD, 0);
    dev_fd_.reset();
  }
}

ScopedMount::ScopedMount(std::string target_path)
    : target_path_(std::move(target_path)), is_mounted_(true) {}

fit::result<int, ScopedMount> ScopedMount::Mount(const std::string &source,
                                                 const std::string &target,
                                                 const std::string &filesystemtype,
                                                 unsigned long mountflags, const void *data) {
  if (mount(source.c_str(), target.c_str(), filesystemtype.c_str(), mountflags, data) != 0) {
    int error = errno;
    return fit::error(error);
  }
  return fit::ok(ScopedMount(target));
}

fit::result<int, ScopedMount> ScopedMount::CreateDirAndMount(const std::string &source,
                                                             const std::string &target,
                                                             const std::string &filesystemtype,
                                                             unsigned long mountflags,
                                                             const void *data) {
  if (mkdir(target.c_str(), 0777) != 0 && errno != EEXIST) {
    return fit::error(errno);
  }
  return Mount(source, target, filesystemtype, mountflags, data);
}

ScopedMount &ScopedMount::operator=(ScopedMount &&other) noexcept {
  if (this != &other) {
    Unmount();
    is_mounted_ = other.is_mounted_;
    target_path_ = std::move(other.target_path_);
    other.is_mounted_ = false;
  }
  return *this;
}

ScopedMount::ScopedMount(ScopedMount &&other) noexcept
    : target_path_(std::move(other.target_path_)), is_mounted_(other.is_mounted_) {
  other.is_mounted_ = false;
}

ScopedMount::~ScopedMount() { Unmount(); }

void ScopedMount::Unmount() {
  if (is_mounted_) {
    umount(target_path_.c_str());
    is_mounted_ = false;
  }
}

fit::result<int> SetCasefold(const std::string &path, bool enable) {
  fbl::unique_fd dir_fd(open(path.c_str(), O_RDONLY | O_DIRECTORY));
  if (!dir_fd.is_valid()) {
    return fit::error(errno);
  }
  int flags = 0;
  if (ioctl(dir_fd.get(), FS_IOC_GETFLAGS, &flags) < 0) {
    return fit::error(errno);
  }
  if (enable) {
    flags |= FS_CASEFOLD_FL;
  } else {
    flags &= ~FS_CASEFOLD_FL;
  }
  if (ioctl(dir_fd.get(), FS_IOC_SETFLAGS, &flags) < 0) {
    return fit::error(errno);
  }
  return fit::ok();
}

ScopedPipe::ScopedPipe() : ScopedPipe(0) {}

ScopedPipe::ScopedPipe(int flags) {
  int pipe_fds[2] = {-1, -1};
  int res = pipe2(pipe_fds, flags);
  EXPECT_THAT(res, SyscallSucceeds());
  if (res == 0) {
    read_side_ = fbl::unique_fd(pipe_fds[0]);
    write_side_ = fbl::unique_fd(pipe_fds[1]);
  }
}

ScopedPipe::ScopedPipe(ScopedPipe &&o)
    : read_side_(std::move(o.read_side_)), write_side_(std::move(o.write_side_)) {}

ScopedPipe &ScopedPipe::operator=(ScopedPipe &&o) {
  read_side_ = std::move(o.read_side_);
  write_side_ = std::move(o.write_side_);
  return *this;
}

Poker::Poker(fbl::unique_fd pipe_write_side) : pipe_write_side_(std::move(pipe_write_side)) {}

Poker::Poker(Poker &&o) : pipe_write_side_(std::move(o.pipe_write_side_)) {}

Poker &Poker::operator=(Poker &&o) {
  pipe_write_side_ = std::move(o.pipe_write_side_);
  return *this;
}

void Poker::poke() {
  char clog[] = "clog";  // This data will enter but never leave the pipe.
  SAFE_SYSCALL(write(pipe_write_side_.get(), clog, sizeof(clog)));
  SAFE_SYSCALL(pipe_write_side_.reset());
}

Holder::Holder(fbl::unique_fd pipe_read_side) : pipe_read_side_(std::move(pipe_read_side)) {}

Holder::Holder(Holder &&o) : pipe_read_side_(std::move(o.pipe_read_side_)) {}

Holder &Holder::operator=(Holder &&o) {
  pipe_read_side_ = std::move(o.pipe_read_side_);
  return *this;
}

void Holder::hold() {
  if (!pipe_read_side_.is_valid()) {
    ADD_FAILURE() << "Holder pipe is invalid";
    return;
  }
  struct pollfd pfd = {
      .fd = pipe_read_side_.get(),
      .events = POLLIN | POLLHUP,
      .revents = 0,
  };
  if (HANDLE_EINTR(poll(&pfd, 1, -1)) < 0) {
    const int err = errno;
    ADD_FAILURE() << "poll() failed: " << strerror(err) << " (" << err << ")";
    return;
  }
  EXPECT_TRUE(pfd.revents & POLLIN)
      << "Peer closed pipe without poking (revents=" << pfd.revents << ")";
}

testing::AssertionResult Holder::hold(std::chrono::milliseconds timeout) {
  if (!pipe_read_side_.is_valid()) {
    return testing::AssertionFailure() << "Holder pipe is invalid";
  }
  struct pollfd pfd = {
      .fd = pipe_read_side_.get(),
      .events = POLLIN | POLLHUP,
      .revents = 0,
  };
  const auto clamped_timeout = std::chrono::milliseconds(
      std::clamp<int64_t>(timeout.count(), 0, std::numeric_limits<int>::max()));
  const auto deadline = std::chrono::steady_clock::now() + clamped_timeout;
  int res = 0;
  do {
    const auto remaining =
        std::chrono::ceil<std::chrono::milliseconds>(deadline - std::chrono::steady_clock::now());
    res = poll(&pfd, 1, static_cast<int>(std::max<int64_t>(remaining.count(), 0)));
  } while (res < 0 && errno == EINTR);
  if (res < 0) {
    const int err = errno;
    return testing::AssertionFailure() << "poll() failed: " << strerror(err) << " (" << err << ")";
  }
  if (res == 0) {
    return testing::AssertionFailure()
           << "Timed out after " << clamped_timeout.count() << "ms waiting for peer to poke";
  }
  if ((pfd.revents & POLLIN) == 0) {
    return testing::AssertionFailure()
           << "Peer closed pipe without poking (revents=" << pfd.revents << ")";
  }
  return testing::AssertionSuccess();
}

Rendezvous MakeRendezvous() { return MakeRendezvous(ScopedPipe()); }

Rendezvous MakeRendezvous(ScopedPipe pipe) {
  return {
      .poker = Poker(std::move(pipe.WriteSide())),
      .holder = Holder(std::move(pipe.ReadSide())),
  };
}

fit::result<int, std::vector<MountInfo>> ReadMountInfo() {
  std::string content;
  if (!files::ReadFileToString("/proc/self/mountinfo", &content)) {
    return fit::error(errno);
  }

  std::vector<MountInfo> result;
  std::vector<std::string_view> lines =
      fxl::SplitString(content, "\n", fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty);

  for (auto line : lines) {
    std::vector<std::string_view> parts =
        fxl::SplitString(line, " ", fxl::kTrimWhitespace, fxl::kSplitWantNonEmpty);
    if (parts.size() < 10) {
      continue;
    }

    MountInfo info;
    info.mount_id = std::string(parts[0]);
    info.parent_id = std::string(parts[1]);
    info.major_minor = std::string(parts[2]);
    info.root = std::string(parts[3]);
    info.mount_point = std::string(parts[4]);
    info.mount_options = std::string(parts[5]);

    size_t i = 6;
    while (i < parts.size() && parts[i] != "-") {
      info.optional_fields.push_back(std::string(parts[i]));
      i++;
    }

    if (i < parts.size() && parts[i] == "-") {
      i++;  // Skip separator
    }

    if (i + 2 < parts.size()) {
      info.fs_type = std::string(parts[i]);
      info.mount_source = std::string(parts[i + 1]);
      info.super_options = std::string(parts[i + 2]);
    }
    result.push_back(std::move(info));
  }

  return fit::ok(result);
}

std::optional<MountInfo> ReadMountInfoLine(const std::string &path) {
  auto result = ReadMountInfo();
  if (result.is_error()) {
    return std::nullopt;
  }

  for (const auto &info : result.value()) {
    if (info.mount_point == path) {
      return std::make_optional(info);
    }
  }

  return std::nullopt;
}

fit::result<int, std::set<std::string>> ListDirectory(const char *dir) {
  DIR *d = opendir(dir);
  if (d == nullptr) {
    return fit::error(errno);
  }
  std::set<std::string> name_set;
  dirent *e;
  while ((e = readdir(d)) != nullptr) {
    if (strcmp(e->d_name, ".") != 0 && strcmp(e->d_name, "..") != 0) {
      name_set.insert(e->d_name);
    }
  }
  closedir(d);
  return fit::ok(std::move(name_set));
}

constexpr char kDevInputDir[] = "/dev/input";

std::vector<std::string> WaitForDevice(const std::set<std::string> &ls_before) {
  std::vector<std::string> diff;
  for (int i = 0; i < 200; ++i) {
    diff.clear();
    auto ls_after = ListDirectory(kDevInputDir);
    if (ls_after.is_error()) {
      if (ls_after.error_value() != ENOENT) {
        return {};
      }
    } else {
      std::set_difference(ls_after->begin(), ls_after->end(), ls_before.begin(), ls_before.end(),
                          std::back_inserter(diff));
      if (!diff.empty()) {
        break;
      }
    }
    usleep(50000);  // 50ms (total 10s)
  }
  return diff;
}

bool WaitForDevicesRemoved(const std::set<std::string> &baseline) {
  for (int i = 0; i < 200; ++i) {
    auto ls = ListDirectory(kDevInputDir);
    if (ls.is_error()) {
      if (ls.error_value() == ENOENT) {
        return true;
      }
      return false;
    }
    if (std::includes(baseline.begin(), baseline.end(), ls->begin(), ls->end())) {
      return true;
    }
    usleep(50000);  // 50ms (total 10s)
  }
  return false;
}

ScopedUinputDevice::~ScopedUinputDevice() {
  event_fd.reset();
  if (uinput_fd.is_valid()) {
    EXPECT_EQ(0, ioctl(uinput_fd.get(), UI_DEV_DESTROY));
    uinput_fd.reset();
    EXPECT_TRUE(WaitForDevicesRemoved(ls_before));
  }
}

std::optional<ScopedUinputDevice> ScopedUinputDevice::Create(const char *name, uint16_t product,
                                                             std::optional<int> evbit) {
  fbl::unique_fd uinput_fd(open("/dev/uinput", O_RDWR));
  if (!uinput_fd.is_valid()) {
    if (IsStarnix()) {
      ADD_FAILURE() << "open(\"/dev/uinput\") failed: " << strerror(errno);
    } else {
      [] { GTEST_SKIP() << "/dev/uinput not available, skipping."; }();
    }
    return std::nullopt;
  }

  if (evbit.has_value()) {
    if (ioctl(uinput_fd.get(), UI_SET_EVBIT, *evbit) != 0) {
      ADD_FAILURE() << "ioctl(UI_SET_EVBIT) failed: " << strerror(errno);
      return std::nullopt;
    }
  }

  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = 0x18d1, .product = product}};
  strncpy(usetup.name, name, sizeof(usetup.name) - 1);
  if (ioctl(uinput_fd.get(), UI_DEV_SETUP, &usetup) != 0) {
    ADD_FAILURE() << "ioctl(UI_DEV_SETUP) failed: " << strerror(errno);
    return std::nullopt;
  }

  auto ls_before = ListDirectory(kDevInputDir).value_or(std::set<std::string>{});
  if (ioctl(uinput_fd.get(), UI_DEV_CREATE) != 0) {
#if !defined(__x86_64__)
    if (errno == EPERM) {
      [] {
        GTEST_SKIP() << "UI_DEV_CREATE not supported (input registry not available), skipping.";
      }();
      return std::nullopt;
    }
#endif
    ADD_FAILURE() << "ioctl(UI_DEV_CREATE) failed: " << strerror(errno);
    return std::nullopt;
  }

  ScopedUinputDevice device(std::move(uinput_fd), /*event_fd=*/{}, /*event_node=*/{},
                            std::move(ls_before));

  auto diff = WaitForDevice(device.ls_before);
  if (diff.size() != 1u) {
    ADD_FAILURE() << "Expected 1 device, got " << diff.size();
    return std::nullopt;
  }
  device.event_node = std::move(diff[0]);
  std::string event_path = std::string(kDevInputDir) + "/" + device.event_node;
  device.event_fd = fbl::unique_fd(open(event_path.c_str(), O_RDONLY));
  if (!device.event_fd.is_valid()) {
    ADD_FAILURE() << "failed to open " << event_path << ": " << strerror(errno);
    return std::nullopt;
  }

  return device;
}

testing::AssertionResult WaitForCtimeTick(const struct timespec &prev,
                                          std::chrono::milliseconds timeout) {
  const auto clamped_timeout = std::chrono::milliseconds(
      std::clamp<int64_t>(timeout.count(), 0, std::numeric_limits<int>::max()));
  const auto deadline = std::chrono::steady_clock::now() + clamped_timeout;
  struct timespec now = {};
  while (true) {
    if (clock_gettime(CLOCK_REALTIME_COARSE, &now) != 0) {
      const int err = errno;
      return testing::AssertionFailure()
             << "clock_gettime(CLOCK_REALTIME_COARSE) failed: " << strerror(err) << " (" << err
             << ")";
    }
    if (std::tie(now.tv_sec, now.tv_nsec) > std::tie(prev.tv_sec, prev.tv_nsec)) {
      return testing::AssertionSuccess();
    }
    const auto remaining = deadline - std::chrono::steady_clock::now();
    if (remaining <= std::chrono::steady_clock::duration::zero()) {
      return testing::AssertionFailure()
             << "CLOCK_REALTIME_COARSE (" << now.tv_sec << "." << now.tv_nsec
             << ") did not advance past " << prev.tv_sec << "." << prev.tv_nsec << " within "
             << clamped_timeout.count() << "ms";
    }
    const auto sleep_ns = std::min<int64_t>(
        std::chrono::duration_cast<std::chrono::nanoseconds>(remaining).count(), 1'000'000);
    struct timespec req = {.tv_sec = 0, .tv_nsec = std::max<int64_t>(sleep_ns, 1)};
    if (nanosleep(&req, nullptr) == -1 && errno != EINTR) {
      const int err = errno;
      return testing::AssertionFailure()
             << "nanosleep() failed: " << strerror(err) << " (" << err << ")";
    }
  }
}

namespace {

template <typename Syscall>
fit::result<int, std::vector<std::string>> ListXattrsImpl(Syscall &&syscall_fn) {
  auto buf = ReadXattrBuffer<char>(std::forward<Syscall>(syscall_fn));
  if (buf.is_error()) {
    return buf.take_error();
  }
  return ParseXattrList(std::string_view(buf.value().data(), buf.value().size()));
}

}  // namespace

fit::result<int, std::vector<std::string>> ParseXattrList(std::string_view buf) {
  std::vector<std::string> names;
  size_t pos = 0;
  while (pos < buf.size()) {
    size_t nul = buf.find('\0', pos);
    if (nul == std::string_view::npos || nul == pos) {
      return fit::error(EINVAL);
    }
    names.emplace_back(buf.substr(pos, nul - pos));
    pos = nul + 1;
  }
  return fit::ok(std::move(names));
}

fit::result<int, std::vector<std::string>> ListXattrs(const std::string &path) {
  return ListXattrsImpl([&](char *data, size_t len) { return listxattr(path.c_str(), data, len); });
}

fit::result<int, std::vector<std::string>> LListXattrs(const std::string &path) {
  return ListXattrsImpl(
      [&](char *data, size_t len) { return llistxattr(path.c_str(), data, len); });
}

fit::result<int, std::vector<std::string>> FListXattrs(int fd) {
  return ListXattrsImpl([&](char *data, size_t len) { return flistxattr(fd, data, len); });
}

ScopedUmask::ScopedUmask(mode_t mask) : prev_(umask(mask)) {}

ScopedUmask::~ScopedUmask() { umask(prev_); }

bool SetSelfTimerSlack(uint64_t value, bool via_procfs) {
  if (!via_procfs) {
    if (syscall(SYS_prctl, PR_SET_TIMERSLACK, static_cast<uintptr_t>(value), 0, 0, 0) != 0) {
      ADD_FAILURE() << "prctl(PR_SET_TIMERSLACK, " << value << ") failed: " << strerror(errno);
      return false;
    }
    return true;
  }
  fbl::unique_fd fd(open("/proc/self/timerslack_ns", O_WRONLY));
  if (!fd.is_valid()) {
    if (errno == EROFS) {
      return false;
    }
    ADD_FAILURE() << "Failed to open /proc/self/timerslack_ns for writing: " << strerror(errno);
    return false;
  }
  std::string value_str = std::to_string(value);
  if (write(fd.get(), value_str.c_str(), value_str.size()) !=
      static_cast<ssize_t>(value_str.size())) {
    ADD_FAILURE() << "Failed to write /proc/self/timerslack_ns: " << strerror(errno);
    return false;
  }
  return true;
}

}  // namespace test_helper
