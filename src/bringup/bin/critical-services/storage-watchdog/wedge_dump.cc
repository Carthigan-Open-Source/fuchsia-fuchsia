// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/bringup/bin/critical-services/storage-watchdog/wedge_dump.h"

#include <elf-search.h>
#include <fidl/fuchsia.driver.development/cpp/fidl.h>
#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <inttypes.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/zx/clock.h>
#include <lib/zx/process.h>
#include <lib/zx/suspend_token.h>
#include <lib/zx/thread.h>
#include <stdio.h>
#include <zircon/process.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/object.h>

#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <cstring>
#include <format>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <print>
#include <span>
#include <string>
#include <thread>
#include <unordered_set>
#include <vector>

#include <task-utils/walker.h>

#include "src/bringup/bin/critical-services/storage-watchdog/archivist_snapshot.h"
#include "src/bringup/bin/critical-services/storage-watchdog/diagnostics_text.h"
#include "src/bringup/bin/critical-services/storage-watchdog/pager_fault.h"
#include "src/lib/fsl/handles/object_info.h"

namespace storage_watchdog {
namespace {

namespace fdf = fuchsia_driver_framework;
namespace fdd = fuchsia_driver_development;

constexpr char kTag[] = "STORAGE WATCHDOG";
constexpr zx::duration kDeadline = zx::sec(60);
constexpr zx::duration kSuspendTimeout = zx::msec(100);
constexpr zx::duration kRuntimeSampleWindow = zx::msec(250);
constexpr zx::duration kModuleTimeout = zx::sec(2);
constexpr size_t kMaxFrames = 48;
constexpr size_t kMaxStarnixThreads = 64;
// stdout goes to the debuglog, one record (40 byte header + text) per line. The crashlog keeps
// only the newest 128 KiB of the debuglog, so the dump must stay well below that (~64 KiB of
// headroom) so critical-process teardown across large containers and kernel page-fault diagnostics
// during root-job kill cannot evict the start of the dump. Runtime deltas are capped at
// kMaxRuntimeDebuglogBytes so primary stacks always fit within kMaxStackDebuglogBytes; health
// checks, logs, and Inspect get what's left of kMaxDebuglogBytes.
constexpr size_t kMaxRuntimeDebuglogBytes = 16ULL * 1024;
constexpr size_t kMaxStackDebuglogBytes = 48ULL * 1024;
constexpr size_t kMaxHealthCheckDebuglogBytes = 4ULL * 1024;
static_assert(kMaxRuntimeDebuglogBytes < kMaxStackDebuglogBytes);
static_assert(kMaxStackDebuglogBytes < kMaxDebuglogBytes);

size_t debuglog_used = 0;

void Print(std::string_view text) {
  fwrite(text.data(), 1, text.size(), stdout);
  debuglog_used += DebuglogCost(text);
}

bool ShouldCheckNode(const fdd::NodeInfo& node) {
  if (!node.moniker().has_value() || node.moniker()->empty() ||
      node.quarantined().value_or(false) || !node.is_running().value_or(false) ||
      !node.bound_driver_url().has_value()) {
    return false;
  }
  // Only probe bootfs drivers: packaged drivers (fuchsia-pkg://) have pager-backed code and
  // would fault on the stuck storage stack if their HealthCheck path is not resident.
  return std::string_view(node.bound_driver_url().value()).starts_with("fuchsia-boot://");
}

std::string SanitizeHealthText(std::string_view raw) {
  std::string out(raw);
  for (char& c : out) {
    const unsigned char uc = static_cast<unsigned char>(c);
    if (uc < 0x20 || uc == 0x7f) {
      c = ' ';
    } else if (c == '"') {
      c = '\'';
    }
  }
  return out;
}

int SeverityRank(fdf::HealthStatus status) {
  switch (status) {
    case fdf::HealthStatus::kOk:
      return 0;
    case fdf::HealthStatus::kDegraded:
      return 1;
    case fdf::HealthStatus::kUnhealthy:
    default:
      return 2;
  }
}

std::string CapHealthLine(std::string line) {
  std::ranges::replace(line, '\n', ' ');
  if (line.size() > kMaxLineLength) {
    line.resize(kMaxLineLength);
  }
  return line;
}

const char* StateName(zx_thread_state_t state) {
  switch (state) {
    case ZX_THREAD_STATE_RUNNING:
      return "running";
    case ZX_THREAD_STATE_SUSPENDED:
      return "suspended";
    case ZX_THREAD_STATE_BLOCKED_EXCEPTION:
      return "exception";
    case ZX_THREAD_STATE_BLOCKED_SLEEPING:
      return "sleeping";
    case ZX_THREAD_STATE_BLOCKED_FUTEX:
      return "futex";
    case ZX_THREAD_STATE_BLOCKED_PORT:
      return "port";
    case ZX_THREAD_STATE_BLOCKED_CHANNEL:
      return "channel";
    case ZX_THREAD_STATE_BLOCKED_WAIT_ONE:
    case ZX_THREAD_STATE_BLOCKED_WAIT_MANY:
      return "wait";
    case ZX_THREAD_STATE_BLOCKED_INTERRUPT:
      return "interrupt";
    case ZX_THREAD_STATE_BLOCKED_PAGER:
      return "pager";
    default:
      return "other";
  }
}

struct Thread {
  zx_koid_t koid;
  zx::thread handle;
  std::string name;
  zx_thread_state_t state;
};

struct Process {
  zx_koid_t koid;
  zx::process handle;
  std::string name;
  std::vector<Thread> threads;
  bool driver_host = false;
  // Whether it runs code from a package blob rather than bootfs.
  bool pager_backed_code = false;
};

// Picks the threads worth a backtrace: all of the focus pager process, fxfs, and fshost, the
// threads of the focus faulting process that are stopped in an exception, any thread blocked on a
// pager, and the non-idle threads of driver hosts (incl. the storage drivers) and Starnix.
class ThreadPicker final : public TaskEnumerator {
 public:
  explicit ThreadPicker(const WedgeDumpFocus& focus) : focus_(focus) {}

  std::vector<Process> TakeProcesses() { return std::move(processes_); }

  zx_status_t OnJob(int, zx_handle_t job, zx_koid_t koid, zx_koid_t) override {
    // A driver host renames its process after its colocation group or its first driver, but its
    // component job keeps the driver host component's name (driver_host.cm, driver_host_next.cm).
    if (fsl::GetObjectName(job).contains("driver_host")) {
      driver_host_jobs_.insert(koid);
    }
    return ZX_OK;
  }

  zx_status_t OnProcess(int, zx_handle_t process, zx_koid_t koid, zx_koid_t job) override {
    // Never suspend our own threads: one of them might hold a lock that the dump needs.
    if (koid == self_koid_) {
      return ZX_OK;
    }
    std::string name = fsl::GetObjectName(process);
    // Hosts that driver_manager launches itself sit in its job, named driver-host-<name>.
    const bool driver_host = driver_host_jobs_.contains(job) || name.contains("driver-host");
    Process& entry = processes_.emplace_back(
        Process{.koid = koid, .name = std::move(name), .driver_host = driver_host});
    zx_handle_duplicate(process, ZX_RIGHT_SAME_RIGHTS, entry.handle.reset_and_get_address());
    return ZX_OK;
  }

  zx_status_t OnThread(int, zx_handle_t thread, zx_koid_t koid, zx_koid_t parent) override {
    if (processes_.empty() || processes_.back().koid != parent) {
      return ZX_OK;
    }
    Process& process = processes_.back();
    zx_info_thread_t info = {};
    zx_object_get_info(thread, ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr);
    std::string name = fsl::GetObjectName(thread);
    auto has = [](std::string_view s, std::string_view part) { return s.contains(part); };
    const zx_thread_state_t state = info.state;
    const bool busy = state != ZX_THREAD_STATE_BLOCKED_PORT;
    const bool picked = process.koid == focus_.pager_process_koid ||
                        (process.koid == focus_.faulting_process_koid &&
                         state == ZX_THREAD_STATE_BLOCKED_EXCEPTION) ||
                        state == ZX_THREAD_STATE_BLOCKED_PAGER || has(process.name, "fxfs") ||
                        has(process.name, "fshost") ||
                        (busy && (process.driver_host || has(process.name, "starnix_runner"))) ||
                        (has(process.name, "starnix_kernel") &&
                         (has(name, "crypt") || (busy && state != ZX_THREAD_STATE_BLOCKED_FUTEX &&
                                                 process.threads.size() < kMaxStarnixThreads)));
    if (picked) {
      Thread& entry = process.threads.emplace_back(
          Thread{.koid = koid, .name = std::move(name), .state = state});
      zx_handle_duplicate(thread, ZX_RIGHT_SAME_RIGHTS, entry.handle.reset_and_get_address());
    }
    return ZX_OK;
  }

 protected:
  bool has_on_job() const override { return true; }
  bool has_on_process() const override { return true; }
  bool has_on_thread() const override { return true; }

 private:
  const WedgeDumpFocus& focus_;
  std::unordered_set<zx_koid_t> driver_host_jobs_;
  std::vector<Process> processes_;
  const zx_koid_t self_koid_ = fsl::GetCurrentProcessKoid();
};

// A process's mappings, and which of them are pager-backed (package blobs and file mappings,
// whose pages may have to come from the stuck storage stack).
class Mappings {
 public:
  explicit Mappings(const zx::process& process) : maps_(GetProcessMaps(process)) {
    for (const zx_info_vmo_t& vmo : GetProcessVmos(process)) {
      if (vmo.flags & ZX_INFO_VMO_PAGER_BACKED) {
        paged_vmos_.insert(vmo.koid);
      }
    }
  }

  // Whether any executable mapping is pager-backed, i.e. the process runs code from a package
  // blob rather than from bootfs.
  bool any_pager_backed_code() const {
    return std::ranges::any_of(maps_, [this](const zx_info_maps_t& map) {
      return map.type == ZX_INFO_MAPS_TYPE_MAPPING &&
             (map.u.mapping.mmu_flags & ZX_VM_PERM_EXECUTE) &&
             paged_vmos_.contains(map.u.mapping.vmo_koid);
    });
  }

  // The bounds of the writable, non-pager-backed mapping holding |addr|, which is what a stack or
  // shadow call stack is, or {0, 0}. Reading only from these never faults on a pager.
  std::pair<uint64_t, uint64_t> SafeRange(uint64_t addr) const {
    for (const zx_info_maps_t& map : maps_) {
      if (map.type == ZX_INFO_MAPS_TYPE_MAPPING && addr - map.base < map.size) {
        if ((map.u.mapping.mmu_flags & ZX_VM_PERM_WRITE) &&
            !paged_vmos_.contains(map.u.mapping.vmo_koid)) {
          return {map.base, map.base + map.size};
        }
        break;
      }
    }
    return {0, 0};
  }

  // For an executable, non-pager-backed (bootfs) mapping holding |pc|: the mapping of the same VMO
  // at offset 0, where that module's ELF headers are. Otherwise nullptr.
  const zx_info_maps_t* BootfsModuleHeaders(uint64_t pc) const {
    const zx_info_maps_t* code = nullptr;
    for (const zx_info_maps_t& map : maps_) {
      if (map.type == ZX_INFO_MAPS_TYPE_MAPPING && pc - map.base < map.size) {
        code = &map;
        break;
      }
    }
    if (!code || !(code->u.mapping.mmu_flags & ZX_VM_PERM_EXECUTE) ||
        paged_vmos_.contains(code->u.mapping.vmo_koid)) {
      return nullptr;
    }
    for (const zx_info_maps_t& map : maps_) {
      if (map.type == ZX_INFO_MAPS_TYPE_MAPPING &&
          map.u.mapping.vmo_koid == code->u.mapping.vmo_koid && map.u.mapping.vmo_offset == 0) {
        return &map;
      }
    }
    return nullptr;
  }

 private:
  std::vector<zx_info_maps_t> maps_;
  std::unordered_set<zx_koid_t> paged_vmos_;
};

// Returns the PC and return addresses of a stopped thread, read only from its shadow call stack
// or, failing that, its frame pointer chain. src/lib/unwinder isn't usable here: it needs the
// module memory of every PC (for CFI and to validate PCs), and package modules are pager-backed,
// so with storage stuck it would hang on the first frame in one.
std::vector<uint64_t> UnwindFromStack(const zx::process& process, const Mappings& maps,
                                      const zx_thread_state_general_regs_t& regs) {
#ifdef __aarch64__
  const uint64_t pc = regs.pc, sp = regs.sp, fp = regs.r[29], lr = regs.lr, scs = regs.r[18];
#elifdef __x86_64__
  const uint64_t pc = regs.rip, sp = regs.rsp, fp = regs.rbp, lr = 0, scs = 0;
#else
  const uint64_t pc = regs.pc, sp = 0, fp = 0, lr = 0, scs = 0;
#endif
  std::vector<uint64_t> return_addresses;
  // x18 points just past the newest entry, and the oldest entry is preceded by a zero.
  if (auto [start, end] = maps.SafeRange(scs - 8); end != 0 && scs % 8 == 0) {
    uint64_t entries[kMaxFrames];
    const uint64_t from = scs - std::min<uint64_t>(scs - start, sizeof(entries));
    size_t actual = 0;
    if (process.read_memory(from, entries, scs - from, &actual) == ZX_OK) {
      for (size_t i = actual / 8; i > 0 && entries[i - 1] != 0; i--) {
        return_addresses.push_back(entries[i - 1]);
      }
    }
  }
  if (return_addresses.empty()) {
    // Frame records are {previous fp, return address}, at increasing addresses.
    auto [start, end] = maps.SafeRange(sp);
    uint64_t frame = fp;
    while (return_addresses.size() < kMaxFrames && frame % 8 == 0 && frame >= start &&
           frame + 16 <= end) {
      uint64_t record[2];
      size_t actual = 0;
      if (process.read_memory(frame, record, sizeof(record), &actual) != ZX_OK ||
          actual != sizeof(record) || record[1] == 0) {
        break;
      }
      return_addresses.push_back(record[1]);
      if (record[0] <= frame) {
        break;
      }
      frame = record[0];
    }
  }

  std::vector<uint64_t> pcs = {pc};
  // A leaf function doesn't push the link register.
  if (lr != 0 && (return_addresses.empty() || return_addresses.front() != lr)) {
    pcs.push_back(lr);
  }
  pcs.insert(pcs.end(), return_addresses.begin(), return_addresses.end());
  return pcs;
}

// Suspends |thread| unless it's stopped in an exception, and unwinds it.
std::optional<std::vector<uint64_t>> SampleThread(const zx::process& process, const Mappings& maps,
                                                  const Thread& thread) {
  zx::suspend_token token;
  if (thread.state != ZX_THREAD_STATE_BLOCKED_EXCEPTION) {
    zx_signals_t observed = 0;
    if (thread.handle.suspend(&token) != ZX_OK ||
        thread.handle.wait_one(ZX_THREAD_SUSPENDED | ZX_THREAD_TERMINATED,
                               zx::deadline_after(kSuspendTimeout), &observed) != ZX_OK ||
        !(observed & ZX_THREAD_SUSPENDED)) {
      return std::nullopt;
    }
  }
  zx_thread_state_general_regs_t regs;
  if (thread.handle.read_state(ZX_THREAD_STATE_GENERAL_REGS, &regs, sizeof(regs)) != ZX_OK) {
    return std::nullopt;
  }
  return UnwindFromStack(process, maps, regs);
}

// Formats the {{{module}}} and {{{mmap}}} markup for one module loaded at |bias|.
std::string ModuleMarkup(unsigned int id, std::string_view name, std::span<const uint8_t> build_id,
                         uint64_t bias, std::span<const Elf64_Phdr> phdrs) {
  const uint64_t page_size = zx_system_get_page_size();
  char buf[160];
  std::string text = "{{{module:" + std::to_string(id) + ":" + std::string(name) + ":elf:";
  for (uint8_t byte : build_id) {
    snprintf(buf, sizeof(buf), "%02x", byte);
    text += buf;
  }
  text += "}}}\n";
  for (const Elf64_Phdr& phdr : phdrs) {
    if (phdr.p_type == PT_LOAD) {
      const uint64_t start = phdr.p_vaddr & -page_size;
      const uint64_t end = (phdr.p_vaddr + phdr.p_memsz + page_size - 1) & -page_size;
      snprintf(
          buf, sizeof(buf), "{{{mmap:0x%" PRIx64 ":0x%" PRIx64 ":load:%u:%s%s%s:0x%" PRIx64 "}}}\n",
          bias + start, end - start, id, (phdr.p_flags & static_cast<uint32_t>(PF_R)) ? "r" : "",
          (phdr.p_flags & static_cast<uint32_t>(PF_W)) ? "w" : "",
          (phdr.p_flags & static_cast<uint32_t>(PF_X)) ? "x" : "", start);
      text += buf;
    }
  }
  return text;
}

// The module markup for |pcs| in a process whose code is all from bootfs. It reads ELF headers
// only from the bootfs mapping that holds them, so it never waits on a pager. elf_search would
// also read the start of every other read-only mapping, and fxfs maps pager-backed VMOs whose
// pager is the storage driver, so with storage stuck that blocks.
std::string BootfsModuleContext(const zx::process& process, const Mappings& maps,
                                std::span<const uint64_t> pcs) {
  constexpr size_t kMaxPhdrs = 32;
  constexpr size_t kMaxNotes = 1024;
  const uint64_t page_size = zx_system_get_page_size();
  std::string text;
  std::vector<zx_koid_t> seen;
  unsigned int id = 0;
  for (uint64_t pc : pcs) {
    const zx_info_maps_t* headers = maps.BootfsModuleHeaders(pc);
    if (!headers || std::ranges::contains(seen, headers->u.mapping.vmo_koid)) {
      continue;
    }
    seen.push_back(headers->u.mapping.vmo_koid);
    auto read = [&](uint64_t addr, void* buf, size_t size) {
      size_t actual = 0;
      return addr - headers->base < headers->size && size <= headers->base + headers->size - addr &&
             process.read_memory(addr, buf, size, &actual) == ZX_OK && actual == size;
    };
    Elf64_Ehdr ehdr;
    if (!read(headers->base, &ehdr, sizeof(ehdr)) || memcmp(ehdr.e_ident, ELFMAG, SELFMAG) != 0 ||
        ehdr.e_ident[EI_CLASS] != ELFCLASS64 || ehdr.e_phentsize != sizeof(Elf64_Phdr) ||
        ehdr.e_phnum == 0 || ehdr.e_phnum > kMaxPhdrs) {
      continue;
    }
    Elf64_Phdr phdr_buf[kMaxPhdrs];
    if (!read(headers->base + ehdr.e_phoff, phdr_buf, ehdr.e_phnum * sizeof(Elf64_Phdr))) {
      continue;
    }
    const std::span<const Elf64_Phdr> phdrs(phdr_buf, ehdr.e_phnum);
    auto first_load = std::ranges::find(phdrs, PT_LOAD, &Elf64_Phdr::p_type);
    if (first_load == phdrs.end()) {
      continue;
    }
    const uint64_t bias = headers->base - (first_load->p_vaddr & -page_size);
    std::vector<uint8_t> build_id;
    for (const Elf64_Phdr& phdr : phdrs) {
      uint8_t notes[kMaxNotes];
      if (phdr.p_type != PT_NOTE || phdr.p_filesz > sizeof(notes) ||
          !read(bias + phdr.p_vaddr, notes, phdr.p_filesz)) {
        continue;
      }
      for (size_t offset = 0; offset + sizeof(Elf64_Nhdr) <= phdr.p_filesz;) {
        Elf64_Nhdr nhdr;
        memcpy(&nhdr, notes + offset, sizeof(nhdr));
        const size_t name = offset + sizeof(nhdr);
        const size_t desc = name + ((nhdr.n_namesz + 3) & ~size_t{3});
        const size_t next = desc + ((nhdr.n_descsz + 3) & ~size_t{3});
        if (next > phdr.p_filesz) {
          break;
        }
        if (nhdr.n_type == NT_GNU_BUILD_ID && nhdr.n_namesz == sizeof("GNU") &&
            memcmp(notes + name, "GNU", sizeof("GNU")) == 0) {
          build_id.assign(notes + desc, notes + desc + nhdr.n_descsz);
        }
        offset = next;
      }
    }
    if (!build_id.empty()) {
      text += ModuleMarkup(id++, headers->name, build_id, bias, phdrs);
    }
  }
  return text;
}

// Formats the {{{module}}} and {{{mmap}}} markup for the modules that contain |pcs|. elf_search
// reads ELF headers from process memory, which for package modules is pager-backed, so this runs
// on a thread that's abandoned if it doesn't finish within kModuleTimeout.
std::optional<std::string> ModuleContext(const zx::process& process, std::vector<uint64_t> pcs) {
  struct Result {
    std::mutex mutex;
    std::condition_variable cv;
    std::optional<std::string> text;
  };
  auto result = std::make_shared<Result>();
  zx::process dup;
  if (process.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup) != ZX_OK) {
    return std::nullopt;
  }
  std::thread([result, process = std::move(dup), pcs = std::move(pcs)] {
    std::string text;
    unsigned int id = 0;
    elf_search::ForEachModule(process, [&](const elf_search::ModuleInfo& info) {
      auto contains = [&info](uint64_t pc) {
        return std::ranges::any_of(info.phdrs, [&](const Elf64_Phdr& phdr) {
          return phdr.p_type == PT_LOAD && pc - (info.vaddr + phdr.p_vaddr) < phdr.p_memsz;
        });
      };
      if (std::ranges::none_of(pcs, contains)) {
        return;
      }
      text += ModuleMarkup(id++, info.name, info.build_id, info.vaddr, info.phdrs);
    });
    std::scoped_lock lock(result->mutex);
    result->text = std::move(text);
    result->cv.notify_all();
  }).detach();

  std::unique_lock lock(result->mutex);
  result->cv.wait_for(lock, std::chrono::nanoseconds(kModuleTimeout.get()),
                      [&] { return result->text.has_value(); });
  return result->text;
}

// Prints each distinct stack of |process|'s picked threads once, as many as fit in |budget| bytes
// of debuglog, and appends its summary line to |summary|. Returns false if reading module headers
// timed out.
bool DumpProcess(const Process& process, bool skip_pager_backed_modules, size_t budget,
                 std::string& summary) {
  const Mappings maps(process.handle);
  struct Stack {
    std::vector<uint64_t> pcs;
    size_t threads = 0;
    std::string owners;
  };
  std::vector<Stack> stacks;
  size_t skipped = 0;
  for (const Thread& thread : process.threads) {
    std::optional pcs = SampleThread(process.handle, maps, thread);
    if (!pcs) {
      skipped++;
      continue;
    }
    auto it = std::ranges::find(stacks, *pcs, &Stack::pcs);
    if (it == stacks.end()) {
      it = stacks.insert(stacks.end(), Stack{.pcs = std::move(*pcs)});
    }
    // Keep the line within one debuglog record.
    if (++it->threads, it->owners.size() < 120) {
      char owner[64];
      snprintf(owner, sizeof(owner), " %s(%" PRIu64 ",%s)", thread.name.c_str(), thread.koid,
               StateName(thread.state));
      it->owners += owner;
    }
  }

  char line[256];
  std::vector<std::string> stack_texts;
  stack_texts.reserve(stacks.size());
  for (const Stack& stack : stacks) {
    snprintf(line, sizeof(line), "%s: %zu threads:%s\n", kTag, stack.threads, stack.owners.c_str());
    std::string& text = stack_texts.emplace_back(line);
    for (size_t i = 0; i < stack.pcs.size(); i++) {
      snprintf(line, sizeof(line), "{{{bt:%zu:0x%" PRIx64 ":%s}}}\n", i, stack.pcs[i],
               i == 0 ? "pc" : "ra");
      text += line;
    }
  }
  // A process with many distinct stacks (e.g. kMaxStarnixThreads threads of kMaxFrames frames) can
  // cost more than the whole dump's budget, so the budget has to be enforced per stack. Dropping
  // stacks before the module lookup also keeps their modules out of the markup.
  const size_t kept = FirstWithinBudget(stack_texts, budget).size();
  std::vector<uint64_t> kept_pcs;
  for (const Stack& stack : std::span(stacks).first(kept)) {
    kept_pcs.insert(kept_pcs.end(), stack.pcs.begin(), stack.pcs.end());
  }

  std::optional<std::string> modules;
  if (kept > 0 && !process.pager_backed_code) {
    modules = BootfsModuleContext(process.handle, maps, kept_pcs);
  } else if (kept > 0 && !skip_pager_backed_modules) {
    modules = ModuleContext(process.handle, std::move(kept_pcs));
  }

  std::string omitted;
  if (kept < stacks.size()) {
    omitted = std::format(" ({} omitted, out of debuglog space)", stacks.size() - kept);
  }
  std::string text = "{{{reset}}}\n";
  snprintf(line, sizeof(line), "%s: %s (%" PRIu64 "): %zu threads, %zu skipped, %zu stacks%s%s\n",
           kTag, process.name.c_str(), process.koid, process.threads.size(), skipped, stacks.size(),
           omitted.c_str(), (modules || kept == 0) ? "" : "; no module info (pager stuck?)");
  text += line;
  summary += line;
  if (modules) {
    text += *modules;
  }
  for (const std::string& stack_text : std::span(stack_texts).first(kept)) {
    text += stack_text;
  }
  Print(text);
  return modules.has_value() || kept == 0 || !process.pager_backed_code;
}

std::optional<TaskRuntimeSample> ReadTaskRuntime(zx_handle_t handle) {
  zx_info_task_runtime_t info = {};
  if (zx_object_get_info(handle, ZX_INFO_TASK_RUNTIME, &info, sizeof(info), nullptr, nullptr) !=
      ZX_OK) {
    return std::nullopt;
  }
  return TaskRuntimeSample{
      .cpu_ns = info.cpu_time,
      .queue_ns = info.queue_time,
      .page_fault_ns = info.page_fault_time,
      .lock_contention_ns = info.lock_contention_time,
  };
}

// Samples ZX_INFO_TASK_RUNTIME twice across kRuntimeSampleWindow for bootfs processes, driver
// hosts, and the focus pager. cpu_time and queue_time include the time a thread has spent in its
// current state, so their deltas show CPU spin and run-queue starvation. The kernel only charges
// page_fault_time and lock_contention_time when a page fault or kernel lock wait ends, so their
// deltas show churn. A thread stuck in one fault or lock wait for the whole window has 0 deltas,
// like an idle thread; the thread state in the stack dump (e.g. "pager") tells those apart.
void LogPrimaryTaskRuntimeDeltas(std::span<const Process> processes, const WedgeDumpFocus& focus) {
  struct ThreadSnapshot {
    const Thread* thread = nullptr;
    std::optional<TaskRuntimeSample> before;
  };
  struct ProcessSnapshot {
    const Process* process = nullptr;
    std::optional<TaskRuntimeSample> before;
    std::vector<ThreadSnapshot> threads;
  };

  std::vector<ProcessSnapshot> snapshots;
  for (const Process& process : processes) {
    // ZX_INFO_TASK_RUNTIME only queries kernel task counters and never touches pager-backed memory,
    // so package-backed driver hosts are safe to sample alongside bootfs processes.
    if (process.pager_backed_code && !process.driver_host &&
        process.koid != focus.pager_process_koid) {
      continue;
    }
    ProcessSnapshot& proc_snap = snapshots.emplace_back(ProcessSnapshot{
        .process = &process,
        .before = ReadTaskRuntime(process.handle.get()),
    });
    proc_snap.threads.reserve(process.threads.size());
    for (const Thread& thread : process.threads) {
      proc_snap.threads.push_back(ThreadSnapshot{
          .thread = &thread,
          .before = ReadTaskRuntime(thread.handle.get()),
      });
    }
  }
  if (snapshots.empty()) {
    return;
  }

  const zx::time sample_start = zx::clock::get_monotonic();
  zx::nanosleep(sample_start + kRuntimeSampleWindow);
  const int64_t window_ms = (zx::clock::get_monotonic() - sample_start).to_msecs();

  constexpr size_t kMaxThreadsPerProcess = 16;
  constexpr size_t kOverflowLineSlack = 128;
  std::string text;
  size_t runtime_cost = 0;
  size_t printed_processes = 0;
  size_t omitted_processes = 0;
  for (const ProcessSnapshot& proc_snap : snapshots) {
    const Process& process = *proc_snap.process;
    std::string proc_delta;
    if (proc_snap.before) {
      if (std::optional<TaskRuntimeSample> after = ReadTaskRuntime(process.handle.get())) {
        proc_delta = FormatTaskRuntimeDelta(*proc_snap.before, *after);
      }
    }

    std::string thread_lines;
    size_t active_threads = 0;
    for (const ThreadSnapshot& thread_snap : proc_snap.threads) {
      if (!thread_snap.before) {
        continue;
      }
      const Thread& thread = *thread_snap.thread;
      std::optional<TaskRuntimeSample> after = ReadTaskRuntime(thread.handle.get());
      if (!after) {
        continue;
      }
      const std::string delta = FormatTaskRuntimeDelta(*thread_snap.before, *after);
      if (delta.empty()) {
        continue;
      }
      if (active_threads < kMaxThreadsPerProcess) {
        zx_info_thread_t info = {};
        const zx_thread_state_t state =
            zx_object_get_info(thread.handle.get(), ZX_INFO_THREAD, &info, sizeof(info), nullptr,
                               nullptr) == ZX_OK
                ? info.state
                : thread.state;
        thread_lines += std::format("{}:   thread {}({},{}): {}\n", kTag, thread.name, thread.koid,
                                    StateName(state), delta);
      }
      active_threads++;
    }
    if (active_threads > kMaxThreadsPerProcess) {
      thread_lines += std::format("{}:   ... +{} active threads\n", kTag,
                                  active_threads - kMaxThreadsPerProcess);
    }

    if (proc_delta.empty() && thread_lines.empty()) {
      continue;
    }
    std::string entry =
        std::format("{}: runtime +{}ms {} ({}): {}\n", kTag, window_ms, process.name, process.koid,
                    proc_delta.empty() ? "threads active" : std::string_view(proc_delta));
    entry += thread_lines;
    const size_t entry_cost = DebuglogCost(entry);
    if (runtime_cost + entry_cost + kOverflowLineSlack > kMaxRuntimeDebuglogBytes) {
      omitted_processes++;
      continue;
    }
    runtime_cost += entry_cost;
    printed_processes++;
    text += entry;
  }

  if (omitted_processes > 0) {
    text += std::format("{}: runtime budget reached, skipped {} active processes\n", kTag,
                        omitted_processes);
  } else if (printed_processes == 0) {
    text += std::format(
        "{}: runtime +{}ms: no cpu, queue, or completed fault/lock time in {} primary processes\n",
        kTag, window_ms, snapshots.size());
  }
  Print(text);
}

// Dies as a process critical to the root job, or kills the root job if that fails. Either way
// the kernel reboots with USERSPACE ROOT JOB TERMINATION.
[[noreturn]] void Reboot(const zx::job& root_job, const char* why) {
  static std::atomic_flag rebooting;
  if (!rebooting.test_and_set()) {
    std::println("{}: {}; terminating the root job", kTag, why);
    fflush(stdout);
    // The crashlog names the critical process, and feedback turns that into the crash signature.
    fsl::SetObjectName(zx_process_self(), "storage-watchdog");
    zx_status_t status = zx_job_set_critical(
        root_job.get(), ZX_JOB_CRITICAL_PROCESS_RETCODE_NONZERO, zx_process_self());
    if (status == ZX_OK) {
      zx_process_exit(1);
    }
    std::println("{}: zx_job_set_critical failed: {}; killing the root job", kTag,
                 zx_status_get_string(status));
    fflush(stdout);
    root_job.kill();
  }
  while (true) {
    zx::nanosleep(zx::time::infinite());
  }
}

// Actively probes running bootfs drivers via
// fuchsia.driver.development/Manager.RunHealthCheck(kFast) until |deadline|. Returns a summary line
// and one "health_check <moniker>: ..." line per degraded, unhealthy, or timed-out driver.
ArchivistSnapshot RunDriverHealthChecks(zx::time deadline, fidl::ClientEnd<fdd::Manager> manager) {
  if (!manager.is_valid()) {
    zx::result connected = component::Connect<fdd::Manager>();
    if (connected.is_error()) {
      return ArchivistSnapshot{
          .summary = std::string("health_checks: connect: ") + connected.status_string(),
      };
    }
    manager = std::move(*connected);
  }
  if (zx::clock::get_monotonic() >= deadline) {
    return ArchivistSnapshot{
        .summary = "health_checks: 0 checked, TIMED OUT, 0 lines",
    };
  }

  enum class State {
    kPending,
    kOk,
    kNoInfo,
    kDegraded,
    kUnhealthy,
  };
  struct NodeOutcome {
    State state = State::kPending;
    std::string line;
  };

  // Declare all state captured by FIDL callbacks before |loop|, |client|, and |iter| so their
  // lifetimes strictly enclose the dispatcher and clients on every exit path.
  std::vector<std::string> monikers;
  std::unordered_set<std::string> seen;
  std::vector<NodeOutcome> outcomes;
  std::string error;
  size_t completed = 0;
  bool checks_started = false;

  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  fidl::Client<fdd::Manager> client(std::move(manager), loop.dispatcher());

  auto [iter_client_end, iter_server_end] = fidl::Endpoints<fdd::NodeInfoIterator>::Create();
  if (fit::result get_status = client->GetNodeInfo({{}, std::move(iter_server_end), false});
      get_status.is_error()) {
    return ArchivistSnapshot{
        .summary = "health_checks: GetNodeInfo: " + get_status.error_value().FormatDescription(),
    };
  }

  fidl::Client<fdd::NodeInfoIterator> iter(std::move(iter_client_end), loop.dispatcher());

  auto start_health_checks = [&] {
    checks_started = true;
    if (monikers.empty()) {
      loop.Quit();
      return;
    }
    outcomes.resize(monikers.size());
    for (size_t i = 0; i < monikers.size(); i++) {
      client->RunHealthCheck({monikers[i], fdf::HealthCheckRequest::kFast})
          .Then([&, i](fidl::Result<fdd::Manager::RunHealthCheck>& result) {
            NodeOutcome& out = outcomes[i];
            const std::string& moniker = monikers[i];
            if (result.is_ok()) {
              const fdf::HealthCheckResponse& resp = *result;
              fdf::HealthStatus worst = fdf::HealthStatus::kOk;
              const fdf::HealthCondition* primary = nullptr;
              if (resp.conditions().has_value()) {
                for (const fdf::HealthCondition& cond : *resp.conditions()) {
                  const fdf::HealthStatus st =
                      cond.status().value_or(fdf::HealthStatus::kUnhealthy);
                  if (SeverityRank(st) > SeverityRank(worst)) {
                    worst = (st == fdf::HealthStatus::kDegraded) ? fdf::HealthStatus::kDegraded
                                                                 : fdf::HealthStatus::kUnhealthy;
                    primary = &cond;
                  }
                }
              }
              if (worst == fdf::HealthStatus::kOk) {
                out.state = State::kOk;
              } else {
                const bool degraded = worst == fdf::HealthStatus::kDegraded;
                out.state = degraded ? State::kDegraded : State::kUnhealthy;
                std::string line =
                    "health_check " + moniker + ": " + (degraded ? "DEGRADED" : "UNHEALTHY");
                if (primary && primary->reason_code().has_value() &&
                    !primary->reason_code()->empty()) {
                  line += " reason=" + SanitizeHealthText(*primary->reason_code());
                }
                if (primary && primary->message().has_value() && !primary->message()->empty()) {
                  line += " msg=\"" + SanitizeHealthText(*primary->message()) + "\"";
                }
                out.line = CapHealthLine(std::move(line));
              }
            } else if (result.error_value().is_domain_error()) {
              const fdf::HealthCheckError err = result.error_value().domain_error();
              if (err == fdf::HealthCheckError::kNotSupported ||
                  err == fdf::HealthCheckError::kUnavailable ||
                  err == fdf::HealthCheckError::kInvalidState ||
                  err == fdf::HealthCheckError::kNotFound) {
                out.state = State::kNoInfo;
              } else {
                out.state = State::kUnhealthy;
                std::string err_str = "UNKNOWN";
                if (err == fdf::HealthCheckError::kTimeout) {
                  err_str = "TIMEOUT";
                } else if (err == fdf::HealthCheckError::kInternalError) {
                  err_str = "INTERNAL_ERROR";
                } else if (err == fdf::HealthCheckError::kCommunicationError) {
                  err_str = "COMMUNICATION_ERROR";
                }
                out.line = CapHealthLine("health_check " + moniker + ": ERROR=" + err_str);
              }
            } else {
              out.state = State::kUnhealthy;
              out.line = CapHealthLine("health_check " + moniker + ": FIDL_ERROR=" +
                                       result.error_value().framework_error().FormatDescription());
            }
            if (++completed == monikers.size()) {
              loop.Quit();
            }
          });
    }
  };

  std::function<void()> fetch_next;
  fetch_next = [&] {
    iter->GetNext().Then([&](fidl::Result<fdd::NodeInfoIterator::GetNext>& result) {
      if (result.is_error()) {
        error = "GetNext: " + result.error_value().FormatDescription();
        start_health_checks();
        return;
      }
      if (result->nodes().empty()) {
        start_health_checks();
        return;
      }
      for (const fdd::NodeInfo& node : result->nodes()) {
        if (ShouldCheckNode(node) && seen.insert(*node.moniker()).second) {
          monikers.push_back(*node.moniker());
        }
      }
      fetch_next();
    });
  };
  fetch_next();

  const bool timed_out = (loop.Run(deadline) == ZX_ERR_TIMED_OUT);
  iter = {};
  client = {};
  loop.Shutdown();

  size_t ok_count = 0;
  size_t no_info_count = 0;
  size_t problem_count = 0;
  std::vector<std::string> lines;
  std::vector<std::string> degraded_lines;
  for (size_t i = 0; i < outcomes.size(); i++) {
    switch (outcomes[i].state) {
      case State::kOk:
        ok_count++;
        break;
      case State::kNoInfo:
        no_info_count++;
        break;
      case State::kDegraded:
        problem_count++;
        degraded_lines.push_back(std::move(outcomes[i].line));
        break;
      case State::kUnhealthy:
        problem_count++;
        lines.push_back(std::move(outcomes[i].line));
        break;
      case State::kPending:
        problem_count++;
        lines.push_back(CapHealthLine("health_check " + monikers[i] + ": TIMED_OUT"));
        break;
    }
  }
  lines.insert(lines.end(), std::make_move_iterator(degraded_lines.begin()),
               std::make_move_iterator(degraded_lines.end()));

  std::string summary = "health_checks: " + std::to_string(outcomes.size()) + " checked";
  if (!outcomes.empty()) {
    summary += " (" + std::to_string(ok_count) + " ok, " + std::to_string(no_info_count) +
               " no-info, " + std::to_string(problem_count) + " problems)";
  }
  if (timed_out || !checks_started) {
    summary += ", TIMED OUT";
  }
  if (!error.empty()) {
    summary += ", error: " + error;
  }
  summary += ", " + std::to_string(lines.size()) + " lines";
  return ArchivistSnapshot{
      .summary = std::move(summary),
      .lines = std::move(lines),
  };
}

}  // namespace

std::string BuildWedgeDump(std::string_view reason, std::string_view process_summary,
                           size_t used_bytes, WedgeDumpOptions options) {
  // Actively trigger fast driver health checks BEFORE snapshotting Archivist so that:
  // 1) Any wedged/timed-out driver (e.g. nvme or ufs) is reported directly in the serial
  //    wedge dump even if Archivist is slow.
  // 2) Any [DHC] transition logs emitted by driver_manager during the sweep are present
  //    when TakeArchivistSnapshots() runs immediately after.
  ArchivistSnapshot health_checks = RunDriverHealthChecks(
      zx::deadline_after(options.health_check_timeout), std::move(options.driver_manager));

  // Then the log tail and storage Inspect data, as much as fits. Health check problems and
  // Inspect are small, so they get room first, and the log tail drops its oldest lines to fit in
  // the rest.
  const zx::time archivist_deadline = zx::deadline_after(options.archivist_timeout);
  ArchivistSnapshots snapshots = options.take_archivist_snapshots
                                     ? options.take_archivist_snapshots(archivist_deadline)
                                     : TakeArchivistSnapshots(archivist_deadline);

  // Leave room for the three snapshot summary lines and the trailer below.
  const size_t reserved =
      (4 * (kMaxLineLength + kDebuglogRecordHeader)) + DebuglogCost(process_summary);
  size_t room =
      options.max_debuglog_bytes - std::min(options.max_debuglog_bytes, used_bytes + reserved);

  const size_t hc_budget = std::min(room, kMaxHealthCheckDebuglogBytes);
  std::span<const std::string> hc_lines = health_checks.lines;
  while (DebuglogCost(hc_lines) > hc_budget) {
    hc_lines = hc_lines.first(hc_lines.size() - 1);
  }
  room -= DebuglogCost(hc_lines);

  std::span<const std::string> inspect = snapshots.inspect.lines;
  while (DebuglogCost(inspect) > room) {
    inspect = inspect.first(inspect.size() - 1);
  }
  room -= DebuglogCost(inspect);

  std::span<const std::string> logs = NewestWithinBudget(snapshots.logs.lines, room);
  std::string output;
  for (auto [snapshot, lines] : {std::pair{&health_checks, hc_lines},
                                 {&snapshots.logs, logs},
                                 {&snapshots.inspect, inspect}}) {
    output += std::string(kTag) + ": " + snapshot->summary + ", printing " +
              std::to_string(lines.size()) + "\n";
    for (const std::string& line : lines) {
      output += line + "\n";
    }
  }

  // The kernel prints a whole address space to the debuglog for every page fault that times out,
  // which can push the start of the dump out of the crashlog. So repeat the reason and the process
  // summaries at the end, where they're the last thing to go.
  output += std::string(kTag) + ": ==== WEDGE DUMP END ==== storage stall: " + std::string(reason) +
            "\n" + std::string(process_summary);
  return output;
}

void DumpWedgeDiagnosticsAndReboot(std::string_view reason, zx::job root_job,
                                   const WedgeDumpFocus& focus) {
  const zx::time start = zx::clock::get_monotonic();
  auto job = std::make_shared<zx::job>(std::move(root_job));
  std::thread([job, deadline = start + kDeadline] {
    zx::nanosleep(deadline);
    Reboot(*job, "wedge dump deadline reached");
  }).detach();

  const int64_t start_ns = start.get();
  Print(std::format("{}: ==== WEDGE DUMP ==== storage stall: {} (mono={}.{:03}s)\n", kTag, reason,
                    start_ns / 1'000'000'000, (start_ns / 1'000'000) % 1000));
  if (std::optional<std::string> focus_line = focus.FormatLine(kTag)) {
    Print(*focus_line + "\n");
  }
  ThreadPicker picker(focus);
  picker.WalkJobTree(job->get());
  std::vector<Process> processes = picker.TakeProcesses();
  std::erase_if(processes, [](const Process& p) { return p.threads.empty(); });
  // Sample bootfs storage and driver processes first before walking or unwinding pager-backed
  // client processes, whose module reads can block on the wedged pager or sample after recovery.
  for (Process& process : processes) {
    process.pager_backed_code = Mappings(process.handle).any_pager_backed_code();
  }
  std::ranges::stable_sort(processes, {}, [&focus](const Process& p) {
    if (!p.pager_backed_code) {
      if (p.koid == focus.pager_process_koid) {
        return 0;
      }
      if (p.name.contains("fxfs") || p.name.contains("fshost")) {
        return 1;
      }
      return 2;
    }
    if (p.koid == focus.pager_process_koid) {
      return 3;
    }
    if (p.koid == focus.faulting_process_koid) {
      return 4;
    }
    if (p.driver_host) {
      return 5;
    }
    return 6;
  });

  LogPrimaryTaskRuntimeDeltas(processes, focus);

  bool pager_stuck = false;
  std::string summary;
  for (size_t i = 0; i < processes.size(); i++) {
    if (debuglog_used >= kMaxStackDebuglogBytes) {
      Print(std::format("{}: out of debuglog space, skipped {} processes\n", kTag,
                        processes.size() - i));
      break;
    }
    pager_stuck |=
        !DumpProcess(processes[i], pager_stuck, kMaxStackDebuglogBytes - debuglog_used, summary);
  }

  Print(BuildWedgeDump(reason, summary, debuglog_used));

  const std::string why =
      std::format("wedge dump done in {:.1f} s",
                  static_cast<double>((zx::clock::get_monotonic() - start).to_msecs()) / 1000.0);
  Reboot(*job, why.c_str());
}

}  // namespace storage_watchdog
