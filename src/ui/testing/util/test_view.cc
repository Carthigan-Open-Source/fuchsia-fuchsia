// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/testing/util/test_view.h"

#include <lib/fidl/cpp/channel.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/ui/scenic/cpp/view_creation_tokens.h>
#include <lib/ui/scenic/cpp/view_identity.h>
#include <lib/ui/scenic/cpp/view_ref_pair.h>

#include <algorithm>
#include <cmath>
#include <string_view>

#include "src/lib/fsl/handles/object_info.h"

namespace ui_testing {
namespace {

using fuchsia_ui_composition::ContentId;
using fuchsia_ui_composition::TransformId;

void CheckOneWayResult(const fit::result<fidl::OneWayError>& result, std::string_view op) {
  if (result.is_error()) {
    FX_LOGS(ERROR) << op << " failed: " << result.error_value();
  }
}

}  // namespace

void TestViewAccess::SetTestView(const fxl::WeakPtr<TestView>& view) { test_view_ = view; }

void TestView::OnStart() {
  FX_CHECK(
      outgoing()
          ->AddUnmanagedProtocol<fuchsia_ui_app::ViewProvider>(
              view_provider_bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure))
          .is_ok());
}

std::optional<zx_koid_t> TestView::GetViewRefKoid() {
  if (!view_ref_) {
    return std::nullopt;
  }

  return fsl::GetKoid(view_ref_->reference().get());
}

void TestView::DrawContent() {
  FX_CHECK(width() > 0);
  FX_CHECK(height() > 0);

  if (content_type_ == ContentType::COORDINATE_GRID) {
    DrawCoordinateGrid();
  } else {
    DrawSimpleBackground();
  }

  PresentChanges();
}

void TestView::DrawCoordinateGrid() {
  const uint32_t view_width = width();
  const uint32_t view_height = height();

  FX_LOGS(INFO) << "Test view width " << view_width;
  FX_LOGS(INFO) << "Test view height " << view_height;

  const uint32_t pane_width =
      static_cast<uint32_t>(std::ceil(static_cast<float>(view_width) / 2.f));

  const uint32_t pane_height =
      static_cast<uint32_t>(std::ceil(static_cast<float>(view_height) / 2.f));

  for (uint8_t i = 0; i < 2; i++) {
    for (uint8_t j = 0; j < 2; j++) {
      // Compute width and height as integers.
      DrawRectangle(/* x = */ i * pane_width,
                    /* y = */ j * pane_height,
                    /* z = */ -20,
                    /* width = */ pane_width,
                    /* height = */ pane_height,
                    /* red = */ i * 255,
                    /* green = */ 0,
                    /* blue = */ j * 255,
                    /* alpha = */ 255);
    }
  }

  DrawRectangle(/* x = */ 3 * view_width / 8,
                /* y = */ 3 * view_height / 8,
                /* z = */ -40,
                /* width = */ view_width / 4,
                /* height = */ view_height / 4,
                /* red = */ 0,
                /* green = */ 255,
                /* blue = */ 0,
                /* alpha = */ 255);
}

void TestView::DrawSimpleBackground() {
  DrawRectangle(/* x = */ 0,
                /* y = */ 0,
                /* z = */ 0,
                /* width = */ width(),
                /* height = */ height(),
                /* red = */ 0,
                /* green = */ 255,
                /* blue = */ 0,
                /* alpha = */ 255);
}

void TestView::DrawRectangle(int32_t x, int32_t y, int32_t z, uint32_t width, uint32_t height,
                             uint8_t red, uint8_t green, uint8_t blue, uint8_t alpha) {
  const ContentId filled_rect_id{{.value = next_resource_id_++}};
  const TransformId transform_id{{.value = next_resource_id_++}};

  float red_f = static_cast<float>(red) / 255.f;
  float green_f = static_cast<float>(green) / 255.f;
  float blue_f = static_cast<float>(blue) / 255.f;
  float alpha_f = static_cast<float>(alpha) / 255.f;

  CheckOneWayResult(flatland_->CreateFilledRect({{.rect_id = filled_rect_id}}),
                    "Flatland::CreateFilledRect");
  CheckOneWayResult(
      flatland_->SetSolidFill(
          {{.rect_id = filled_rect_id,
            .color = {{.red = red_f, .green = green_f, .blue = blue_f, .alpha = alpha_f}},
            .size = {{.width = width, .height = height}}}}),
      "Flatland::SetSolidFill");

  // Associate the rect with a transform.
  CheckOneWayResult(flatland_->CreateTransform({{.transform_id = transform_id}}),
                    "Flatland::CreateTransform");
  CheckOneWayResult(
      flatland_->SetContent({{.transform_id = transform_id, .content_id = filled_rect_id}}),
      "Flatland::SetContent");
  CheckOneWayResult(flatland_->SetTranslation(
                        {{.transform_id = transform_id, .translation = {{.x = x, .y = y}}}}),
                    "Flatland::SetTranslation");

  // Attach the transform to the view.
  CheckOneWayResult(flatland_->AddChild(
                        {{.parent_transform_id = TransformId{{.value = kRectangleHolderTransform}},
                          .child_transform_id = transform_id}}),
                    "Flatland::AddChild");
}

void TestView::PresentChanges() {
  CheckOneWayResult(flatland_->Present({{.args = fuchsia_ui_composition::PresentArgs{}}}),
                    "Flatland::Present");
}

void TestView::ResizeChildViewport() {
  if (!child_view_is_nested) {
    return;
  }

  fuchsia_ui_composition::ViewportProperties viewport_properties;
  viewport_properties.logical_size(fuchsia_math::SizeU{
      {.width = std::max(1u, width() / 4), .height = std::max(1u, height() / 4)}});
  CheckOneWayResult(flatland_->SetViewportProperties(
                        {{.viewport_id = ContentId{{.value = kChildViewportContentId}},
                          .properties = viewport_properties}}),
                    "Flatland::SetViewportProperties");

  CheckOneWayResult(
      flatland_->SetTranslation({{.transform_id = TransformId{{.value = kChildViewportTransformId}},
                                  .translation = {{.x = static_cast<int32_t>(width() * 3 / 8),
                                                   .y = static_cast<int32_t>(height() * 3 / 8)}}}}),
      "Flatland::SetTranslation");
  PresentChanges();
}

void TestView::CreateView2(CreateView2Request& request, CreateView2Completer::Sync& completer) {
  FX_CHECK(!flatland_.is_valid());

  auto factory_client_end = Connect<fuchsia_ui_composition::FlatlandFactory>();
  FX_CHECK(factory_client_end.is_ok()) << factory_client_end.status_string();
  flatland_factory_.Bind(std::move(*factory_client_end), dispatcher_,
                         &flatland_factory_error_handler_);

  auto [flatland_client_end, flatland_server_end] =
      fidl::Endpoints<fuchsia_ui_composition::Flatland>::Create();
  flatland_factory_
      ->CreateFlatland({{.server_end = std::move(flatland_server_end),
                         .config = fuchsia_ui_composition::FlatlandConfig{}}})
      .Then([](fidl::Result<fuchsia_ui_composition::FlatlandFactory::CreateFlatland>& result) {
        if (result.is_error()) {
          if (result.error_value().is_framework_error() &&
              (result.error_value().framework_error().is_peer_closed() ||
               result.error_value().framework_error().is_canceled())) {
            return;
          }
          FX_LOGS(ERROR) << "FlatlandFactory::CreateFlatland failed: " << result.error_value();
        }
      });
  flatland_.Bind(std::move(flatland_client_end), dispatcher_, &flatland_error_handler_);
  CheckOneWayResult(flatland_->SetDebugName({{.name = "TestView"}}), "Flatland::SetDebugName");

  // Set up parent watcher to retrieve layout info.
  auto [parent_watcher_client_end, parent_watcher_server_end] =
      fidl::Endpoints<fuchsia_ui_composition::ParentViewportWatcher>::Create();
  parent_watcher_.Bind(std::move(parent_watcher_client_end), dispatcher_,
                       &parent_watcher_error_handler_);

  // Create a11y view's ViewRef.
  auto view_identity = scenic::cpp::NewViewIdentityOnCreation();
  view_ref_ = scenic::cpp::CloneViewRef(view_identity.view_ref());

  FX_CHECK(request.args().view_creation_token().has_value());
  CheckOneWayResult(
      flatland_->CreateView2({{.token = std::move(*request.args().view_creation_token()),
                               .view_identity = std::move(view_identity),
                               .protocols = fuchsia_ui_composition::ViewBoundProtocols{},
                               .parent_viewport_watcher = std::move(parent_watcher_server_end)}}),
      "Flatland::CreateView2");

  CheckOneWayResult(
      flatland_->CreateTransform({{.transform_id = TransformId{{.value = kRootTransformId}}}}),
      "Flatland::CreateTransform");
  CheckOneWayResult(
      flatland_->SetRootTransform({{.transform_id = TransformId{{.value = kRootTransformId}}}}),
      "Flatland::SetRootTransform");

  CheckOneWayResult(flatland_->CreateTransform(
                        {{.transform_id = TransformId{{.value = kRectangleHolderTransform}}}}),
                    "Flatland::CreateTransform");
  CheckOneWayResult(
      flatland_->AddChild(
          {{.parent_transform_id = TransformId{{.value = kRootTransformId}},
            .child_transform_id = TransformId{{.value = kRectangleHolderTransform}}}}),
      "Flatland::AddChild");

  parent_watcher_->GetLayout().Then(
      [this](fidl::Result<fuchsia_ui_composition::ParentViewportWatcher::GetLayout>& result) {
        if (result.is_error()) {
          if (result.error_value().is_peer_closed() || result.error_value().is_canceled()) {
            return;
          }
          FX_LOGS(ERROR) << "ParentViewportWatcher::GetLayout failed: " << result.error_value();
          return;
        }
        layout_info_ = std::move(result->info());

        DrawContent();
        ResizeChildViewport();
      });
}

void TestView::NestChildView() {
  FX_CHECK(!child_view_is_nested);

  child_view_is_nested = true;

  auto child_view_provider_client_end = Connect<fuchsia_ui_app::ViewProvider>();
  FX_CHECK(child_view_provider_client_end.is_ok())
      << child_view_provider_client_end.status_string();

  auto [child_view_token, child_viewport_token] = scenic::cpp::ViewCreationTokenPair::New();

  fuchsia_ui_app::CreateView2Args args;
  args.view_creation_token(std::move(child_view_token));
  CheckOneWayResult(
      fidl::Call(*child_view_provider_client_end)->CreateView2({{.args = std::move(args)}}),
      "ViewProvider::CreateView2");

  fuchsia_ui_composition::ViewportProperties viewport_properties;
  viewport_properties.logical_size(fuchsia_math::SizeU{
      {.width = std::max(1u, width() / 4), .height = std::max(1u, height() / 4)}});
  {
    auto [unused_watcher_client, unused_watcher_server] =
        fidl::Endpoints<fuchsia_ui_composition::ChildViewWatcher>::Create();
    CheckOneWayResult(
        flatland_->CreateViewport({{.viewport_id = ContentId{{.value = kChildViewportContentId}},
                                    .token = std::move(child_viewport_token),
                                    .properties = viewport_properties,
                                    .child_view_watcher = std::move(unused_watcher_server)}}),
        "Flatland::CreateViewport");
  }

  CheckOneWayResult(flatland_->CreateTransform(
                        {{.transform_id = TransformId{{.value = kChildViewportTransformId}}}}),
                    "Flatland::CreateTransform");
  CheckOneWayResult(
      flatland_->SetContent({{.transform_id = TransformId{{.value = kChildViewportTransformId}},
                              .content_id = ContentId{{.value = kChildViewportContentId}}}}),
      "Flatland::SetContent");
  CheckOneWayResult(
      flatland_->AddChild(
          {{.parent_transform_id = TransformId{{.value = kRootTransformId}},
            .child_transform_id = TransformId{{.value = kChildViewportTransformId}}}}),
      "Flatland::AddChild");
  CheckOneWayResult(
      flatland_->SetTranslation({{.transform_id = TransformId{{.value = kChildViewportTransformId}},
                                  .translation = {{.x = static_cast<int32_t>(width() * 3 / 8),
                                                   .y = static_cast<int32_t>(height() * 3 / 8)}}}}),
      "Flatland::SetTranslation");

  PresentChanges();
}

uint32_t TestView::width() {
  FX_CHECK(layout_info_ && layout_info_->logical_size().has_value());
  return layout_info_->logical_size()->width();
}

uint32_t TestView::height() {
  FX_CHECK(layout_info_ && layout_info_->logical_size().has_value());
  return layout_info_->logical_size()->height();
}

}  // namespace ui_testing
