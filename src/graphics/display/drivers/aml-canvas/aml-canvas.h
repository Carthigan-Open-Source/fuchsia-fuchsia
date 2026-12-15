// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_GRAPHICS_DISPLAY_DRIVERS_AML_CANVAS_AML_CANVAS_H_
#define SRC_GRAPHICS_DISPLAY_DRIVERS_AML_CANVAS_AML_CANVAS_H_

#include <fidl/fuchsia.hardware.amlogiccanvas/cpp/wire.h>
#include <lib/driver/mmio/cpp/mmio.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/fzl/pinned-vmo.h>
#include <lib/inspect/component/cpp/component.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/zx/bti.h>
#include <lib/zx/pmt.h>
#include <lib/zx/result.h>
#include <zircon/compiler.h>

#include <array>
#include <cstdint>
#include <memory>
#include <unordered_map>

#include <fbl/mutex.h>
#include <fbl/strong_int.h>

namespace aml_canvas {

constexpr size_t kNumCanvasEntries = 256;

// Canvas slot used by U-Boot for the boot splash logo (`OSD1_CANVAS_INDEX`) on
// Amlogic boards:
// - Astro:
// https://third-party-mirror.googlesource.com/u-boot/+/refs/heads/astro/include/amlogic/canvas.h#52
// - Sherlock:
// https://third-party-mirror.googlesource.com/u-boot/+/refs/heads/sherlock/include/amlogic/canvas.h#52
// - Nelson:
// https://third-party-mirror.googlesource.com/u-boot/+/refs/heads/nelson/include/amlogic/canvas.h#52
//
// Preserved on startup until the display driver takes over and frees it via
// `Free(kBootloaderSplashCanvasIndex)`.
constexpr uint8_t kBootloaderSplashCanvasIndex = 0x40;

DEFINE_STRONG_INT(ClientId, uint64_t);

// Sentinel `ClientId` for unowned / free `CanvasEntry` slots.
constexpr ClientId kUnownedClientId(0);

struct CanvasEntry {
  CanvasEntry() = default;

  CanvasEntry(CanvasEntry&&) = default;
  CanvasEntry& operator=(CanvasEntry&& right) {
    if (this == &right)
      return *this;
    if (pmt)
      pmt.unpin();
    pmt = std::move(right.pmt);
    vmo = std::move(right.vmo);
    node = std::move(right.node);
    client_id = right.client_id;
    right.client_id = kUnownedClientId;
    return *this;
  }

  ~CanvasEntry() {
    if (pmt)
      pmt.unpin();
  }

  zx::pmt pmt;
  // Hold a handle to the VMO so the memory diagnostic tools can realize that it's in use by this
  // process.  See https://fxbug.dev/42155718.
  zx::vmo vmo;
  inspect::Node node;
  ClientId client_id = kUnownedClientId;
};

// Manages the Amlogic DMC canvas lookup table (LUT) and serves
// `fuchsia.hardware.amlogiccanvas/Device` connections.
//
// Each client connection receives a unique `ClientId` and may only free canvas
// entries that it allocated. As an exception, the bootloader splash canvas
// (`kBootloaderSplashCanvasIndex`) is reserved on startup and may be cleared
// and released once by any client via `Free(kBootloaderSplashCanvasIndex)`.
class AmlCanvas {
 public:
  // `mmio` is the region documented as DMC in Section 8.1 "Memory Map" of the
  // AMLogic A311D datasheet.
  //
  // Allocates and pins a zero-filled placeholder page for invalidated LUT entries,
  // and clears all hardware LUT entries except `kBootloaderSplashCanvasIndex`.
  static zx::result<std::unique_ptr<AmlCanvas>> Create(fdf::MmioBuffer mmio, zx::bti bti,
                                                       inspect::Inspector inspector);

  AmlCanvas(fdf::MmioBuffer mmio, zx::bti bti, inspect::Inspector inspector,
            zx::vmo placeholder_vmo, fzl::PinnedVmo placeholder_pinned_vmo);

  AmlCanvas(const AmlCanvas&) = delete;
  AmlCanvas(AmlCanvas&&) = delete;
  AmlCanvas& operator=(const AmlCanvas&) = delete;
  AmlCanvas& operator=(AmlCanvas&&) = delete;

  ~AmlCanvas();

  // Binds a new client connection with its own unique `ClientId` so it can only
  // free canvas indices that it allocated. Must be called on `dispatcher_`.
  void BindClient(fidl::ServerEnd<fuchsia_hardware_amlogiccanvas::Device> server_end);

  zx_status_t ServeOutgoing(std::shared_ptr<fdf::OutgoingDirectory>& outgoing);

 private:
  using DeviceServer = fidl::WireServer<fuchsia_hardware_amlogiccanvas::Device>;

  class ClientConnection final : public DeviceServer {
   public:
    ClientConnection(AmlCanvas* canvas, ClientId client_id, async_dispatcher_t* dispatcher,
                     fidl::ServerEnd<fuchsia_hardware_amlogiccanvas::Device> server_end);
    ~ClientConnection() override = default;

    ClientConnection(const ClientConnection&) = delete;
    ClientConnection(ClientConnection&&) = delete;
    ClientConnection& operator=(const ClientConnection&) = delete;
    ClientConnection& operator=(ClientConnection&&) = delete;

    // fidl::WireServer<fuchsia_hardware_amlogiccanvas::Device>
    void Config(ConfigRequestView request, ConfigCompleter::Sync& completer) override {
      canvas_.ConfigForClient(client_id_, request, completer);
    }
    void Free(FreeRequestView request, FreeCompleter::Sync& completer) override {
      canvas_.FreeForClient(client_id_, request, completer);
    }

   private:
    AmlCanvas& canvas_;
    const ClientId client_id_;
    fidl::ServerBinding<fuchsia_hardware_amlogiccanvas::Device> binding_;
  };

  void ConfigForClient(ClientId client_id, DeviceServer::ConfigRequestView request,
                       DeviceServer::ConfigCompleter::Sync& completer) __TA_EXCLUDES(lock_);
  void FreeForClient(ClientId client_id, DeviceServer::FreeRequestView request,
                     DeviceServer::FreeCompleter::Sync& completer) __TA_EXCLUDES(lock_);
  void OnClientClosed(ClientId client_id) __TA_EXCLUDES(lock_);
  void ClearLutEntry(uint32_t index) __TA_REQUIRES(lock_);

  inspect::Inspector inspector_;
  inspect::Node inspect_root_;
  fbl::Mutex lock_;
  fdf::MmioBuffer dmc_regs_ __TA_GUARDED(lock_);
  zx::bti bti_ __TA_GUARDED(lock_);
  // Pinned zero-filled 4 KiB placeholder page that invalidated LUT entries point
  // to (with X/Y wrap enabled) so stray DMA never accesses physical address 0 or
  // unpinned memory. Declared before `entries_` so it outlives all active slots.
  zx::vmo placeholder_vmo_;
  fzl::PinnedVmo placeholder_pinned_vmo_;
  bool bootloader_splash_reserved_ __TA_GUARDED(lock_) = true;
  std::array<CanvasEntry, kNumCanvasEntries> entries_ __TA_GUARDED(lock_);
  async_dispatcher_t* dispatcher_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  // Accessed exclusively on `dispatcher_` (via `BindClient`, `OnClientClosed`,
  // and `~AmlCanvas`).
  ClientId next_client_id_{1};
  std::unordered_map<ClientId, std::unique_ptr<ClientConnection>> clients_;
};

}  // namespace aml_canvas

#endif  // SRC_GRAPHICS_DISPLAY_DRIVERS_AML_CANVAS_AML_CANVAS_H_
