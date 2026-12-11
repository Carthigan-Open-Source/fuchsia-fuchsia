// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "rng.h"

#include <inttypes.h>
#include <lib/virtio/driver_utils.h>
#include <limits.h>
#include <zircon/status.h>

#include <memory>
#include <mutex>
#include <utility>

#define LOCAL_TRACE 0

namespace virtio {

RngDevice::RngDevice(zx::bti bti, std::unique_ptr<Backend> backend, EntropyCallback add_entropy)
    : virtio::Device(std::move(bti), std::move(backend)), add_entropy_(std::move(add_entropy)) {}

RngDevice::~RngDevice() { Release(); }

void RngDevice::Release() {
  if (!backend_) {
    return;
  }

  if (seed_thread_started_) {
    seed_thread_stop_event_.signal(0, kSeedThreadStopSignal);
    thrd_join(seed_thread_, nullptr);
    seed_thread_started_ = false;
  }

  // VIRTIO 1.4 Section 3.3.1: Reset the device before freeing virtqueue and DMA buffers so
  // hardware DMA cannot target memory after teardown.
  DeviceReset();
  WaitForDeviceReset();

  if (irq_thread_started_) {
    Device::Release();
    irq_thread_started_ = false;
  } else {
    backend_.reset();
  }
}

zx_status_t RngDevice::Init() {
  // reset the device
  DeviceReset();

  // ack and set the driver status bit
  DriverStatusAck();

  if (DeviceFeaturesSupported() & VIRTIO_F_VERSION_1) {
    DriverFeaturesAck(VIRTIO_F_VERSION_1);
    if (zx_status_t status = DeviceStatusFeaturesOk(); status != ZX_OK) {
      fdf::error("Feature negotiation failed: {}", zx_status_get_string(status));
      return status;
    }
  }

  {
    std::scoped_lock lock(lock_);

    // allocate the main vring
    zx_status_t status = vring_.Init(kRingIndex, kRingSize);
    if (status != ZX_OK) {
      fdf::error("{}: failed to allocate vring", tag());
      return status;
    }

    // allocate the entropy buffer
    assert(kBufferSize <= zx_system_get_page_size());
    auto factory = dma_buffer::CreateBufferFactory();
    status = factory->CreateContiguous(bti(), zx_system_get_page_size(), 0,
                                       dma_buffer::CacheOptions::kEnabled, &buf_);
    if (status != ZX_OK) {
      fdf::error("{}: cannot allocate entropy buffer: {}", tag(), status);
      return status;
    }

    fdf::debug("{}: allocated entropy buffer at {:p}, physical address {:#x}", tag(), buf_->virt(),
               buf_->phys());
  }

  zx_status_t status = zx::event::create(0, &seed_thread_stop_event_);
  if (status != ZX_OK) {
    fdf::error("{}: failed to create seed thread stop event: {}", tag(),
               zx_status_get_string(status));
    return status;
  }

  // start the interrupt thread
  StartIrqThread();
  irq_thread_started_ = true;

  // set DRIVER_OK
  DriverStatusOk();

  // TODO(https://fxbug.dev/42098992): The kernel should trigger entropy requests, instead of
  // relying on this userspace thread to push entropy whenever it wants to. As a temporary hack,
  // this thread pushes entropy to the kernel every 300 seconds instead.
  if (thrd_create_with_name(&seed_thread_, RngDevice::SeedThreadEntry, this,
                            "virtio-rng-seed-thread") != thrd_success) {
    fdf::error("{}: failed to create seed thread", tag());
    Release();
    return ZX_ERR_NO_RESOURCES;
  }
  seed_thread_started_ = true;

  fdf::info("{}: initialization succeeded", tag());

  return ZX_OK;
}

void RngDevice::IrqRingUpdate() {
  fdf::debug("{}: Got irq ring update", tag());

  std::scoped_lock lock(lock_);
  // Ring::IrqRingUpdate invokes the callback synchronously while lock_ is held.
  vring_.IrqRingUpdate([this](vring_used_elem* used_elem)
                           TA_NO_THREAD_SAFETY_ANALYSIS { OnUsedElem(used_elem); });
}

void RngDevice::OnUsedElem(vring_used_elem* used_elem) {
  // VIRTIO 1.4 Section 5.4.6.1-5.4.6.2: The device places one or more random bytes into the
  // buffer and may use less than the entire buffer length.
  const uint16_t index = static_cast<uint16_t>(used_elem->id);
  if (!vring_.FreeDesc(index)) {
    return;
  }

  if (used_elem->len == 0) {
    fdf::warn("{}: entropy response has zero length", tag());
    return;
  }

  size_t entropy_len = used_elem->len;
  if (entropy_len > kBufferSize) {
    fdf::warn("{}: entropy response length {} exceeds buffer size {}; clamping", tag(), entropy_len,
              kBufferSize);
    entropy_len = kBufferSize;
  }

  fdf::debug("{}: received {} bytes of entropy; adding to kernel pool", tag(), entropy_len);
  zx_status_t rc = add_entropy_(buf_->virt(), entropy_len);
  if (rc != ZX_OK) {
    fdf::error("{}: add_entropy failed ({})", tag(), rc);
  }
}

void RngDevice::IrqConfigChange() { fdf::debug("{}: Got irq config change (ignoring)", tag()); }

int RngDevice::SeedThreadEntry(void* arg) {
  RngDevice* d = static_cast<RngDevice*>(arg);
  for (;;) {
    zx_status_t rc = d->Request();
    fdf::debug("virtio-rng-seed-thread: RngDevice::Request() returned {}", rc);
    zx_status_t wait_status = d->seed_thread_stop_event_.wait_one(
        kSeedThreadStopSignal, zx::deadline_after(kSeedInterval), nullptr);
    if (wait_status != ZX_ERR_TIMED_OUT) {
      return 0;
    }
  }
}

zx_status_t RngDevice::Request() {
  fdf::debug("{}: sending entropy request", tag());
  std::scoped_lock lock(lock_);
  uint16_t i;
  vring_desc* desc = vring_.AllocDescChain(1, &i);
  if (!desc) {
    fdf::error("{}: failed to allocate descriptor chain of length 1", tag());
    return ZX_ERR_NO_RESOURCES;
  }

  desc->addr = buf_->phys();
  desc->len = kBufferSize;
  desc->flags = VRING_DESC_F_WRITE;
  fdf::debug("{}: allocated descriptor chain desc {:p}, i {}", tag(), (void*)desc, i);

  vring_.SubmitChain(i);
  vring_.Kick();

  fdf::debug("{}: kicked off entropy request", tag());

  return ZX_OK;
}

RngDriver::RngDriver() : fdf::DriverBase2(kDriverName) {}

zx::result<> RngDriver::Start(fdf::DriverContext context) {
  zx::result pci_client_result =
      context.incoming().Connect<fuchsia_hardware_pci::Service::Device>();
  if (pci_client_result.is_error()) {
    fdf::error("Failed to get pci client: {}", pci_client_result);
    return pci_client_result.take_error();
  }

  zx::result bti_and_backend_result =
      virtio::GetBtiAndBackend(std::move(pci_client_result).value());
  if (!bti_and_backend_result.is_ok()) {
    fdf::error("GetBtiAndBackend failed: {}", bti_and_backend_result);
    return bti_and_backend_result.take_error();
  }
  auto [bti, backend] = std::move(bti_and_backend_result).value();

  device_ = std::make_unique<RngDevice>(std::move(bti), std::move(backend));

  zx_status_t status = device_->Init();
  if (status != ZX_OK) {
    return zx::error(status);
  }

  return zx::ok();
}

void RngDriver::Stop(fdf::StopCompleter completer) {
  if (device_) {
    device_->Release();
  }
  completer(zx::ok());
}

}  // namespace virtio
