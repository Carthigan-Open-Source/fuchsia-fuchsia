// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "start-main.h"

#include <lib/ld/fuchsia-debugdata.h>
#include <lib/zx/channel.h>
#include <zircon/sanitizer.h>
#include <zircon/startup.h>

#include <cassert>
#include <iterator>
#include <mutex>

#include "../threads/thread-list.h"
#include "../threads/thread-storage.h"
#include "libc.h"
#include "src/stdlib/exit.h"
#include "threads_impl.h"
#include "zircon_impl.h"

namespace LIBC_NAMESPACE_DECL {
namespace {

void InitThreadList() {
  // Initialize the list of all threads.  Locking isn't really required since
  // there are no other threads yet, but it's harmlessly cheap and meets the
  // -Wthread-safety requirements.
  std::lock_guard lock(gAllThreadsLock);
  assert(gAllThreads == nullptr);
  pthread* self = __pthread_self();
  self->prevp = &gAllThreads;
  gAllThreads = self;
}

// If there was a deferred channel of /svc messages, forward that now.  If it
// has nowhere to go, drop it and its messages (and owned VMOs) now.
void ForwardSvc(zx::channel deferred) {
  zx::unowned_channel svc{__zircon_namespace_svc};
  if (deferred && *svc) {
    std::ignore = ld::Debugdata::Forward(svc->borrow(), std::move(deferred));
  }
}

void BeforeCtors(zx::channel deferred, zx_startup_arguments_t args) {
  // Run `__sanitizer_module_loaded` before accessing normal libc globals below.
  // This code itself may be instrumented (e.g. under HWASan, accessing tagged
  // globals compares pointer tags against shadow memory), so loaded module
  // globals must be registered first.  At this point only the Compiler ABI,
  // vDSO syscalls, shadow primitives, and stateless libc functions (e.g.
  // memcpy/memset) are ready; see <zircon/sanitizer.h>.
  StartupSanitizerModuleLoaded();

  __environ = args.envp;

  InitThreadList();
  atomic_store(&libc.thread_count, 1);

  ForwardSvc(std::move(deferred));

  // Finish allocator setup.  Hereafter code outside libc proper can run and
  // might use most normal libc facilities, even though static constructors
  // haven't run yet.
  __libc_init_gwp_asan();

  // Let the sanitizer runtime initialize itself after core libc internal state
  // is in place, but before `_zx_startup_preinit` (e.g. fdio,
  // zx_take_startup_handle, zx_job_default, UTC clock) and static constructors.
  const std::span stack = ThreadStorage::ThreadMachineStack(*__pthread_self());
  __sanitizer_startup_hook(args.argc, args.argv, args.envp, stack.data(), stack.size_bytes());
}

// This does all the work of the final __libc_start_main before calling main.
// It's in a separate function so that main's direct caller will always be just
// __libc_start_main, but other calls won't be under the umbrella of the
// no_sanitizer attribute that is necessary to call main.
zx_startup_arguments_t PreMain(void* hook, zx_handle_t svc_server_end,
                               zx_handle_t ldsvc_client_end) {
  zx::channel deferred_svc{svc_server_end};
  zx::channel ldsvc_client{ldsvc_client_end};

  // Now finish core libc initialization.
  zx_startup_arguments_t args = _zx_startup_get_arguments(hook);
  if (args.argc == 0) {
    static char* empty_argv[] = {nullptr};
    args.argv = empty_argv;
  } else {
    ZX_DEBUG_ASSERT(args.argv);
    ZX_DEBUG_ASSERT(!args.argv[args.argc]);
  }
  if (!args.envp) {
    static char* empty_envp[] = {nullptr};
    args.envp = empty_envp;
  } else {
    ZX_DEBUG_ASSERT(([](char** ep) {
                      int n = 0;
                      while (*ep++) {
                        ++n;
                      }
                      return n;
                    }(args.envp)) >= 0);
  }

  BeforeCtors(std::move(deferred_svc), args);

  // Do any final initialization that's contingent on the bootstrap protocol.
  _zx_startup_preinit(hook);

  // TODO(https://fxbug.dev/338239708): plumb for dlopen to find
  ldsvc_client.reset();

  // Finally run user constructors and then main.
  StartupCtors();

  return args;
}

}  // namespace

// This is called on the original machine stack, but outside the basic ABI
// bubble.  That makes it safe to use globals that might be instrumented.  But
// it still needs to be kept quite minimal so that its call graph cannot reach
// code that uses much more stack.
void SetStartHandles(zx::process process_self, zx::vmar allocation_vmar) {
  __zircon_process_self = process_self.release();
  __zircon_vmar_root_self = allocation_vmar.release();

  // Initialize the rest of the struct pthread now, since it's simple.
  pthread* self = __pthread_self();
  self->locale = &libc.global_locale;

  // These handles are used to create new threads.  They can be changed by
  // thrd_set_zx_create_handles() or thrd_set_zx_process(), and are inherited
  // in new threads as they are created.
  self->create_handles = {
      .process = __zircon_process_self,
      .machine_stack_vmar = __zircon_vmar_root_self,
      .security_stack_vmar = __zircon_vmar_root_self,
      .thread_block_vmar = __zircon_vmar_root_self,
  };

  // The same VMAR handles are kept separately for unmapping this initial
  // thread's ThreadStorage blocks.  These don't change.
  self->storage_handles = self->create_handles;
}

// This is called on the proper final machine stack.  The MainFunction type
// includes the attribute saying that the actual signature of the callee need
// not exactly match the type used here, since any of the three signatures is
// equally valid in the user's definition.
void __libc_start_main(void* hook,  //
                       zx_handle_t svc_server_end, zx_handle_t ldsvc_client_end,
                       MainFunction* main) {
  zx_startup_arguments_t args = PreMain(hook, svc_server_end, ldsvc_client_end);
  exit((*main)(args.argc, args.argv, __environ));
}

}  // namespace LIBC_NAMESPACE_DECL
