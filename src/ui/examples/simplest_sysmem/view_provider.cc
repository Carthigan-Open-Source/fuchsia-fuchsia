// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/examples/simplest_sysmem/view_provider.h"

#include <fidl/fuchsia.math/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/ui/scenic/cpp/view_creation_tokens.h>
#include <lib/ui/scenic/cpp/view_identity.h>
#include <zircon/rights.h>

#include <algorithm>
#include <cstdint>
#include <vector>

#include <fbl/algorithm.h>

#include "src/ui/examples/simplest_sysmem/png_helper.h"
#include "src/ui/examples/simplest_sysmem/sysmem_helper.h"

namespace sysmem_example {

namespace {

void WarnOnFlatlandError(fit::result<fidl::OneWayError> result, const char* op_name) {
  if (result.is_error()) {
    FX_LOGS(WARNING) << "Flatland::" << op_name << " failed: " << result.error_value();
  }
}

}  // namespace

ViewProviderImpl::ViewProviderImpl(component::OutgoingDirectory& outgoing,
                                   fidl::ClientEnd<fuchsia_io::Directory> svc,
                                   async_dispatcher_t* dispatcher, RenderType type)
    : outgoing_(outgoing), svc_(std::move(svc)), dispatcher_(dispatcher), render_type_(type) {
  FX_CHECK(dispatcher_ != nullptr);
  FX_CHECK(svc_.is_valid());
  zx::result result = outgoing_.AddUnmanagedProtocol<fuchsia_ui_app::ViewProvider>(
      bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure));
  FX_CHECK(result.is_ok()) << "Failed to add ViewProvider protocol: " << result.status_string();
}

ViewProviderImpl::~ViewProviderImpl() {
  (void)outgoing_.RemoveProtocol<fuchsia_ui_app::ViewProvider>();
}

void ViewProviderImpl::CreateView2(CreateView2Request& request,
                                   CreateView2Completer::Sync& completer) {
  if (!request.args().view_creation_token().has_value()) {
    FX_LOGS(ERROR) << "CreateView2 called without view_creation_token";
    completer.Close(ZX_ERR_INVALID_ARGS);
    return;
  }

  auto flatland_connect = component::ConnectAt<fuchsia_ui_composition::Flatland>(svc_);
  FX_CHECK(flatland_connect.is_ok())
      << "Failed to connect to Flatland: " << flatland_connect.status_string();
  flatland_ =
      fidl::Client(std::move(flatland_connect.value()), dispatcher_, &flatland_event_handler_);

  auto [parent_watcher_client, parent_watcher_server] =
      fidl::Endpoints<fuchsia_ui_composition::ParentViewportWatcher>::Create();
  parent_watcher_ =
      fidl::Client(std::move(parent_watcher_client), dispatcher_, &parent_watcher_event_handler_);

  auto view_identity = scenic::cpp::NewViewIdentityOnCreation();

  fuchsia_ui_composition::FlatlandCreateView2Request create_view_req;
  create_view_req.token(std::move(request.args().view_creation_token().value()));
  create_view_req.view_identity(std::move(view_identity));
  create_view_req.protocols({});
  create_view_req.parent_viewport_watcher(std::move(parent_watcher_server));
  WarnOnFlatlandError(flatland_->CreateView2(std::move(create_view_req)), "CreateView2");

  WarnOnFlatlandError(
      flatland_->CreateTransform({fuchsia_ui_composition::TransformId(kRootTransformId)}),
      "CreateTransform");
  WarnOnFlatlandError(
      flatland_->SetRootTransform({fuchsia_ui_composition::TransformId(kRootTransformId)}),
      "SetRootTransform");

  if (render_type_ == sysmem_example::RenderType::RECTANGLE) {
    const fuchsia_ui_composition::ContentId kFilledRectId(1);

    WarnOnFlatlandError(flatland_->CreateFilledRect({kFilledRectId}), "CreateFilledRect");
    WarnOnFlatlandError(flatland_->SetSolidFill({kFilledRectId,
                                                 fuchsia_ui_composition::ColorRgba(1, 0, 1, 1)
                                                 /* The color fuchsia*/,
                                                 fuchsia_math::SizeU(200, 100) /* size */}),
                        "SetSolidFill");
    // Here we attach view content directly to `kRootTransformId`.
    // See |WriteToSysmem| for a simple example of creating a child transform and attaching it to
    // the root.
    WarnOnFlatlandError(
        flatland_->SetTranslation({fuchsia_ui_composition::TransformId(kRootTransformId), {0, 0}}),
        "SetTranslation");
    WarnOnFlatlandError(flatland_->SetContent(
                            {fuchsia_ui_composition::TransformId(kRootTransformId), kFilledRectId}),
                        "SetContent");
  }

  if (render_type_ == sysmem_example::RenderType::COLOR_BLOCK) {
    uint32_t image_width = 256;
    uint32_t image_height = 256;
    uint32_t total_bytes = image_width * image_height * 4;
    std::vector<uint8_t> image_bytes(total_bytes);

    GenerateColorBlockImage(image_width, image_height, image_bytes.data());
    WriteToSysmem(image_bytes.data(), image_width, image_height,
                  fuchsia_images2::PixelFormat::kB8G8R8A8);
  }

  if (render_type_ == sysmem_example::RenderType::PNG) {
    png_helper::PNGImageSize image_size = {};

    uint8_t* image_bytes;
    png_helper::LoadPngFromFile(&image_size, &image_bytes);
    WriteToSysmem(image_bytes, image_size.width, image_size.height,
                  fuchsia_images2::PixelFormat::kR8G8B8A8);
    delete[] image_bytes;
  }

  WarnOnFlatlandError(flatland_->Present({fuchsia_ui_composition::PresentArgs{}}), "Present");
}

void ViewProviderImpl::WriteToSysmem(uint8_t* write_values, uint32_t image_width,
                                     uint32_t image_height,
                                     fuchsia_images2::PixelFormat pixel_format) {
  auto sysmem_allocator_connect = component::ConnectAt<fuchsia_sysmem2::Allocator>(svc_);
  FX_CHECK(sysmem_allocator_connect.is_ok())
      << "Failed to connect to sysmem2::Allocator: " << sysmem_allocator_connect.status_string();
  sysmem_allocator_ = fidl::SyncClient(std::move(sysmem_allocator_connect.value()));

  auto flatland_allocator_connect = component::ConnectAt<fuchsia_ui_composition::Allocator>(svc_);
  FX_CHECK(flatland_allocator_connect.is_ok()) << "Failed to connect to composition::Allocator: "
                                               << flatland_allocator_connect.status_string();
  flatland_allocator_ = fidl::SyncClient(std::move(flatland_allocator_connect.value()));

  sysmem_helper::BufferCollectionImportExportTokens ref_pair =
      sysmem_helper::BufferCollectionImportExportTokens::New();

  auto [local_token_client, local_token_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  fidl::SyncClient local_token(std::move(local_token_client));

  auto [dup_token_client, dup_token_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();

  fuchsia_sysmem2::AllocatorAllocateSharedCollectionRequest allocate_request;
  allocate_request.token_request(std::move(local_token_server));
  auto allocate_res = sysmem_allocator_->AllocateSharedCollection(std::move(allocate_request));
  FX_CHECK(allocate_res.is_ok()) << "Cannot allocate shared collection: "
                                 << allocate_res.error_value();

  fuchsia_sysmem2::BufferCollectionTokenDuplicateRequest dup_request;
  dup_request.rights_attenuation_mask(ZX_RIGHT_SAME_RIGHTS);
  dup_request.token_request(std::move(dup_token_server));
  auto dup_res = local_token->Duplicate(std::move(dup_request));
  FX_CHECK(dup_res.is_ok()) << "Cannot duplicate token: " << dup_res.error_value();

  auto sync_result = local_token->Sync();
  FX_CHECK(sync_result.is_ok()) << "Cannot sync token: " << sync_result.error_value();

  fuchsia_ui_composition::RegisterBufferCollectionArgs args;
  args.export_token(std::move(ref_pair.export_token));
  args.buffer_collection_token2(std::move(dup_token_client));
  args.usages(fuchsia_ui_composition::RegisterBufferCollectionUsages::kDefault);

  auto [collection_client, collection_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
  fidl::SyncClient buffer_collection(std::move(collection_client));

  fuchsia_sysmem2::AllocatorBindSharedCollectionRequest bind_request;
  bind_request.token(local_token.TakeClientEnd());
  bind_request.buffer_collection_request(std::move(collection_server));
  auto bind_res = sysmem_allocator_->BindSharedCollection(std::move(bind_request));
  FX_CHECK(bind_res.is_ok()) << "Cannot bind shared collection: " << bind_res.error_value();

  const uint8_t kBytesPerPixel = 4;
  fuchsia_sysmem2::BufferCollectionSetConstraintsRequest constraints_request;
  constraints_request.constraints(
      sysmem_helper::CreateDefaultConstraints(sysmem_helper::BufferConstraint{
          .buffer_count = 1,
          .image_width = image_width,
          .image_height = image_height,
          .bytes_per_pixel = kBytesPerPixel,
          .pixel_format_type = pixel_format,
      }));
  auto set_constraints_res = buffer_collection->SetConstraints(std::move(constraints_request));
  FX_CHECK(set_constraints_res.is_ok())
      << "Cannot set constraints: " << set_constraints_res.error_value();

  fuchsia_ui_composition::AllocatorRegisterBufferCollectionRequest reg_req;
  reg_req.args(std::move(args));
  auto result = flatland_allocator_->RegisterBufferCollection(std::move(reg_req));
  FX_CHECK(result.is_ok()) << "register buffer collection errored: " << result.error_value();

  auto wait_result = buffer_collection->WaitForAllBuffersAllocated();
  FX_CHECK(wait_result.is_ok()) << "WaitForAllBuffersAllocated failed: "
                                << wait_result.error_value();
  auto release_res = buffer_collection->Release();
  FX_CHECK(release_res.is_ok()) << "Release failed: " << release_res.error_value();

  uint32_t buffer_collection_idx = 0;
  FX_CHECK(wait_result->buffer_collection_info().has_value());
  const auto& buffer_collection_info = wait_result->buffer_collection_info().value();
  FX_CHECK(buffer_collection_info.settings().has_value());
  const auto& settings = buffer_collection_info.settings().value();
  FX_CHECK(settings.image_format_constraints().has_value());
  const auto& img_constraints = settings.image_format_constraints().value();
  FX_CHECK(img_constraints.min_bytes_per_row().has_value());
  FX_CHECK(img_constraints.bytes_per_row_divisor().has_value());
  uint32_t bytes_per_row = fbl::round_up(
      std::max(image_width * kBytesPerPixel, img_constraints.min_bytes_per_row().value()),
      img_constraints.bytes_per_row_divisor().value());

  sysmem_helper::MapHostPointer(buffer_collection_info, buffer_collection_idx,
                                [write_values, bytes_per_row, image_width, image_height](
                                    uint8_t* vmo_host, uint32_t num_bytes) {
                                  uint32_t valid_bytes_per_row = image_width * kBytesPerPixel;
                                  FX_CHECK(num_bytes >= bytes_per_row * image_height);
                                  FX_CHECK(bytes_per_row >= valid_bytes_per_row);

                                  if (bytes_per_row == valid_bytes_per_row) {
                                    // When the memory buffer allocated is exactly the same size
                                    // as the image to draw. Note the
                                    // buffer_collection_info.settings.image_format_constraints.bytes_per_row_divisor
                                    // value, buffer row size must be divisible by
                                    // `image_format_constraints.bytes_per_row_divisor`, which isn't
                                    // always the same as the image's actual size (width * height *
                                    // kBytesPerPixel).
                                    uint32_t total_bytes = valid_bytes_per_row * image_height;
                                    memcpy(vmo_host, write_values, total_bytes);
                                  } else {
                                    // Copy over row-by-row.
                                    for (size_t i = 0; i < image_height; ++i) {
                                      memcpy(&vmo_host[i * bytes_per_row],
                                             write_values + (i * valid_bytes_per_row),
                                             valid_bytes_per_row);
                                    }
                                  }
                                });
  FX_CHECK(settings.buffer_settings().has_value());
  const auto& buffer_settings = settings.buffer_settings().value();
  if (buffer_settings.coherency_domain() == fuchsia_sysmem2::CoherencyDomain::kRam) {
    FX_CHECK(buffer_collection_info.buffers().has_value());
    FX_CHECK(buffer_collection_info.buffers()->at(buffer_collection_idx).vmo().has_value());
    FX_CHECK(buffer_settings.size_bytes().has_value());
    buffer_collection_info.buffers()
        ->at(buffer_collection_idx)
        .vmo()
        ->op_range(ZX_VMO_OP_CACHE_CLEAN, 0, buffer_settings.size_bytes().value(), nullptr, 0);
  }

  // Call flatland to show image
  const fuchsia_ui_composition::ContentId kChildContentId(1);
  const fuchsia_ui_composition::TransformId kChildTransformId(2);

  fuchsia_ui_composition::ImageProperties image_properties;
  image_properties.size(fuchsia_math::SizeU(image_width, image_height));
  fuchsia_ui_composition::FlatlandCreateImageRequest create_image_req;
  create_image_req.image_id(kChildContentId);
  create_image_req.import_token(std::move(ref_pair.import_token));
  create_image_req.vmo_index(buffer_collection_idx);
  create_image_req.properties(std::move(image_properties));
  WarnOnFlatlandError(flatland_->CreateImage(std::move(create_image_req)), "CreateImage");
  WarnOnFlatlandError(flatland_->CreateTransform({kChildTransformId}), "CreateTransform");
  WarnOnFlatlandError(flatland_->SetContent({kChildTransformId, kChildContentId}), "SetContent");
  WarnOnFlatlandError(flatland_->SetImageDestinationSize(
                          {kChildContentId, fuchsia_math::SizeU(image_width, image_height)}),
                      "SetImageDestinationSize");
  WarnOnFlatlandError(flatland_->SetTranslation({kChildTransformId, {0, 0} /*translation*/}),
                      "SetTranslation");
  WarnOnFlatlandError(flatland_->AddChild({fuchsia_ui_composition::TransformId(kRootTransformId),
                                           kChildTransformId}),
                      "AddChild");
}

void ViewProviderImpl::GenerateColorBlockImage(uint32_t image_width, uint32_t image_height,
                                               uint8_t* write_values) {
  uint64_t i = 0;
  for (uint32_t row = 0; row < image_height; row++) {
    for (uint32_t col = 0; col < image_width; col++) {
      // Top-left
      if (row < image_height / 2 && col < image_width / 2) {
        write_values[i++] = kRed[0];
        write_values[i++] = kRed[1];
        write_values[i++] = kRed[2];
        write_values[i++] = kRed[3];
      }
      // Top-right
      else if (row < image_height / 2 && col >= image_width / 2) {
        write_values[i++] = kGreen[0];
        write_values[i++] = kGreen[1];
        write_values[i++] = kGreen[2];
        write_values[i++] = kGreen[3];
      }
      // Bottom-left
      else if (row >= image_height / 2 && col < image_width / 2) {
        write_values[i++] = kYellow[0];
        write_values[i++] = kYellow[1];
        write_values[i++] = kYellow[2];
        write_values[i++] = kYellow[3];
      }
      // Bottom-right
      else if (row >= image_height / 2 && col >= image_width / 2) {
        write_values[i++] = kBlue[0];
        write_values[i++] = kBlue[1];
        write_values[i++] = kBlue[2];
        write_values[i++] = kBlue[3];
      }
    }
  }
}
}  // namespace sysmem_example
