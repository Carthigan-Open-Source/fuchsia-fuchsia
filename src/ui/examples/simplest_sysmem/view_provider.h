// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_EXAMPLES_SIMPLEST_SYSMEM_VIEW_PROVIDER_H_
#define SRC_UI_EXAMPLES_SIMPLEST_SYSMEM_VIEW_PROVIDER_H_

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/markers.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.ui.app/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/syslog/cpp/macros.h>

#include <cstdint>

namespace sysmem_example {

enum class RenderType {
  PNG,         // Loads a .png file from resource, and render using sysmem.
  RECTANGLE,   // Uses Flagland API `CreateFilledRect` to draw a fuchsia colored rectangle.
  COLOR_BLOCK  // Generates a 4 colored block and render using sysmem.
};

class ViewProviderImpl final : public fidl::Server<fuchsia_ui_app::ViewProvider> {
 public:
  // Registers `fuchsia_ui_app::ViewProvider` on `outgoing`.
  //
  // Preconditions:
  // - `outgoing` and `dispatcher` must outlive `ViewProviderImpl`.
  // - `dispatcher` must be non-null and match `outgoing`'s synchronized dispatcher.
  // - Construction and destruction must occur on that `dispatcher` thread.
  // - `svc` must be valid.
  ViewProviderImpl(component::OutgoingDirectory& outgoing,
                   fidl::ClientEnd<fuchsia_io::Directory> svc, async_dispatcher_t* dispatcher,
                   RenderType type);
  ~ViewProviderImpl() override;

  // |fidl::Server<fuchsia_ui_app::ViewProvider>|
  void CreateView2(CreateView2Request& request, CreateView2Completer::Sync& completer) override;
  void CreateViewWithViewRef(CreateViewWithViewRefRequest& request,
                             CreateViewWithViewRefCompleter::Sync& completer) override {
    ZX_PANIC("Not Implemented");
  }

 private:
  class FlatlandEventHandler final
      : public fidl::AsyncEventHandler<fuchsia_ui_composition::Flatland> {
   public:
    void on_fidl_error(fidl::UnbindInfo error) override {
      FX_LOGS(ERROR) << "Lost connection to Scenic: " << error;
    }

    void handle_unknown_event(
        fidl::UnknownEventMetadata<fuchsia_ui_composition::Flatland> metadata) override {
      FX_LOGS(WARNING) << "Ignoring unknown Flatland event with ordinal " << metadata.event_ordinal;
    }
  };

  class ParentWatcherEventHandler final
      : public fidl::AsyncEventHandler<fuchsia_ui_composition::ParentViewportWatcher> {
   public:
    void on_fidl_error(fidl::UnbindInfo error) override {
      FX_LOGS(ERROR) << "Error from fuchsia_ui_composition::ParentViewportWatcher: " << error;
    }
  };

  // Generates a 4 block image based on `image_width` and `image_height`
  //
  // @param image_width Image width in number of pixels.
  // @param image_height Image height in number of pixels.
  // @param image_bytes Array pointer used to stores the generated image pixels.
  void GenerateColorBlockImage(uint32_t image_width, uint32_t image_height, uint8_t* image_bytes);

  // Populates a image buffer with provided arguments and sets up the image for present using
  // Flatland.
  //
  // @param image_data Image vector containing bytes in the specified `pixel_format`.
  // @param image_width Image width in number of pixels.
  // @param image_height Image height in number of pixels.
  // @param pixel_format One of pixel supported pixel format (ex: BGRA32, R8G8B8A8).
  void WriteToSysmem(uint8_t* image_data, uint32_t image_width, uint32_t image_height,
                     fuchsia_images2::PixelFormat pixel_format);

  component::OutgoingDirectory& outgoing_;
  fidl::ClientEnd<fuchsia_io::Directory> svc_;
  async_dispatcher_t* dispatcher_;
  RenderType render_type_;
  fidl::SyncClient<fuchsia_sysmem2::Allocator> sysmem_allocator_;
  fidl::SyncClient<fuchsia_ui_composition::Allocator> flatland_allocator_;
  FlatlandEventHandler flatland_event_handler_;
  fidl::Client<fuchsia_ui_composition::Flatland> flatland_;
  ParentWatcherEventHandler parent_watcher_event_handler_;
  fidl::Client<fuchsia_ui_composition::ParentViewportWatcher> parent_watcher_;
  fidl::ServerBindingGroup<fuchsia_ui_app::ViewProvider> bindings_;

  static constexpr uint64_t kRootTransformId = 1;

  // Color pixels in BGRA32 format.
  static constexpr uint8_t kRed[] = {0, 0, 255, 255};
  static constexpr uint8_t kGreen[] = {0, 255, 0, 255};
  static constexpr uint8_t kBlue[] = {255, 0, 0, 255};
  static constexpr uint8_t kYellow[] = {0, 255, 255, 255};
};

}  // namespace sysmem_example

#endif  // SRC_UI_EXAMPLES_SIMPLEST_SYSMEM_VIEW_PROVIDER_H_
