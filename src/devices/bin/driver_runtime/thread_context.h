// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BIN_DRIVER_RUNTIME_THREAD_CONTEXT_H_
#define SRC_DEVICES_BIN_DRIVER_RUNTIME_THREAD_CONTEXT_H_

#include <lib/zx/result.h>
#include <zircon/types.h>

#include <atomic>
#include <memory>
#include <optional>

namespace driver_runtime {
class Dispatcher;
}  // namespace driver_runtime

namespace thread_context {

// Adds |driver| to the thread's current call stack.
void PushDriver(const void* driver, driver_runtime::Dispatcher* dispatcher = nullptr);

// Removes the driver at the top of the thread's current call stack.
// The stack must not be empty.
void PopDriver();

// Returns the driver at the top of the thread's current call stack,
// or null if the stack is empty.
const void* GetCurrentDriver();

// Returns the dispatcher at the top of the thread's current call stack,
// or null if the stack is empty.
driver_runtime::Dispatcher* GetCurrentDispatcher();

// Sets the default dispatcher to return in GetCurrentDispatcher
// when the driver context stack is empty. Only meant for testing.
void SetDefaultTestingDispatcher(driver_runtime::Dispatcher* dispatcher);

// Returns whether |driver| is in the thread's current call stack.
bool IsDriverInCallStack(const void* driver);

// Returns whether the thread's current call stack is empty.
bool IsCallStackEmpty();

// Returns the latest generation id seen by the current thread.
uint32_t GetIrqGenerationId();

// Sets the latest generation id seen by the current thread.
void SetIrqGenerationId(uint32_t id);

// Returns the result of setting the role profile for the current thread.
// May be std::nullopt if no attempt has been made to set the role profile.
std::optional<zx_status_t> GetRoleProfileStatus();

// Sets the result of setting the role profile for the current thread.
void SetRoleProfileStatus(zx_status_t status);

zx::result<const void*> GetDriverOnTid(zx_koid_t tid);

// Records that the current thread is servicing a port packet pulled directly from the port loop
// owned by |dispatcher|. This is set by the dispatcher's port loop prologue, and cleared by the
// matching epilogue. Pass nullptr to clear.
//
// Unlike |GetCurrentDispatcher|, which reflects the dynamic top of the driver call stack (and so
// changes when a callback for another dispatcher is inlined onto this thread), this is a static
// property of the thread for the duration of a port packet dispatch.
void SetPortLoopDispatcher(driver_runtime::Dispatcher* dispatcher);

// Returns the dispatcher whose port loop is currently being serviced by this thread, or nullptr if
// the thread is not currently servicing a dispatcher's port loop.
driver_runtime::Dispatcher* GetPortLoopDispatcher();

}  // namespace thread_context

#endif  // SRC_DEVICES_BIN_DRIVER_RUNTIME_THREAD_CONTEXT_H_
