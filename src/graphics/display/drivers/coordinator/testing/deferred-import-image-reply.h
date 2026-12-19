// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_TESTING_DEFERRED_IMPORT_IMAGE_REPLY_H_
#define SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_TESTING_DEFERRED_IMPORT_IMAGE_REPLY_H_

#include <lib/sync/cpp/completion.h>
#include <zircon/types.h>

#include <cstdint>
#include <optional>

#include "src/graphics/display/drivers/coordinator/testing/mock-engine-fidl.h"
#include "src/graphics/display/lib/api-types/cpp/driver-buffer-collection-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-image-id.h"
#include "src/graphics/display/lib/api-types/cpp/image-metadata.h"

namespace display_coordinator::testing {

// An `Engine.ImportImage()` call that the mock engine has received, and that
// the test replies to later.
//
// The mock engine stores the call on its own dispatcher. Most tests reply from
// the test thread. The driver runtime queues a reply written from the test
// thread for the client's dispatcher, so the client then processes the reply on
// the test thread, inside `DriverRuntime::Run*()`.
//
// The methods may be called from any thread. At most one call may be made to
// `ReplySuccess()` or `ReplyError()`, in total.
class DeferredImportImageReply {
 public:
  DeferredImportImageReply();
  DeferredImportImageReply(const DeferredImportImageReply&) = delete;
  DeferredImportImageReply& operator=(const DeferredImportImageReply&) = delete;
  ~DeferredImportImageReply();

  // The arguments of an `Engine.ImportImage()` call.
  struct Request {
    display::ImageMetadata image_metadata;
    display::DriverBufferCollectionId buffer_collection_id;
    uint32_t buffer_index;
  };

  // Returns a mock expectation that stores the call in this instance.
  //
  // If `expected_request` is set, the expectation also checks the call's
  // arguments against it.
  //
  // This instance must outlive the returned checker's call.
  MockEngineFidl::ImportImageChecker Checker(
      std::optional<Request> expected_request = std::nullopt);

  // True if the mock engine has received the call. Does not block.
  bool received() const;

  // Blocks until the mock engine has received the call.
  void WaitUntilReceived();

  // Replies to the call with `driver_image_id`.
  //
  // Waits until the mock engine has received the call. Must be called at most
  // once.
  void ReplySuccess(display::DriverImageId driver_image_id);

  // Replies to the call with the error `status`.
  //
  // Waits until the mock engine has received the call. Must be called at most
  // once.
  void ReplyError(zx_status_t status);

 private:
  // Signaled after `completer_` is set.
  libsync::Completion received_;

  // Written once, on the mock engine's dispatcher, before `received_` is
  // signaled. Read only after `received_` is signaled.
  std::optional<MockEngineFidl::ImportImageCompleter::Async> completer_;
};

}  // namespace display_coordinator::testing

#endif  // SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_TESTING_DEFERRED_IMPORT_IMAGE_REPLY_H_
