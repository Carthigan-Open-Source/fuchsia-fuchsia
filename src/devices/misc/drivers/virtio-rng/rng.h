// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#ifndef SRC_DEVICES_MISC_DRIVERS_VIRTIO_RNG_RNG_H_
#define SRC_DEVICES_MISC_DRIVERS_VIRTIO_RNG_RNG_H_

#include <lib/dma-buffer/buffer.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/fit/function.h>
#include <lib/virtio/device.h>
#include <lib/virtio/ring.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <lib/zx/event.h>
#include <lib/zx/time.h>
#include <stdlib.h>
#include <zircon/compiler.h>
#include <zircon/syscalls.h>

#include <memory>

namespace virtio {

class Ring;
class RngTest;

class RngDevice final : public Device {
 public:
  using EntropyCallback = fit::function<zx_status_t(const void* buf, size_t len)>;

  // |add_entropy| is invoked while |lock_| is held, so callbacks must not acquire |lock_| or
  // re-enter Request().
  RngDevice(zx::bti bti, std::unique_ptr<Backend> backend,
            EntropyCallback add_entropy = zx_cprng_add_entropy);
  ~RngDevice() override;

  zx_status_t Init() override;
  void Release() override;

  void IrqRingUpdate() override;
  void IrqConfigChange() override;
  const char* tag() const override { return "virtio-rng"; }

 private:
  friend class RngTest;

  static constexpr uint16_t kRingIndex = 0;
  static constexpr uint16_t kRingSize = 1;
  static constexpr size_t kBufferSize = ZX_CPRNG_ADD_ENTROPY_MAX_LEN;
  static constexpr zx::duration kSeedInterval = zx::sec(300);
  static constexpr zx_signals_t kSeedThreadStopSignal = ZX_USER_SIGNAL_0;

  // TODO(https://fxbug.dev/42098992): The kernel should trigger entropy requests, instead of
  // relying on this userspace thread to push entropy whenever it wants to. As a temporary hack,
  // this thread pushes entropy to the kernel every 300 seconds instead.

  // the entry point for the entropy seeding thread
  static int SeedThreadEntry(void* arg);

  // the method called by SeedThreadEntry() to actually launch a request
  zx_status_t Request() TA_EXCL(lock_);
  void OnUsedElem(vring_used_elem* used_elem) TA_REQ(lock_);

  EntropyCallback add_entropy_;

  // the thread that seeds the system CPRNG periodically
  thrd_t seed_thread_ = {};
  bool irq_thread_started_ = false;
  bool seed_thread_started_ = false;
  zx::event seed_thread_stop_event_;

  // the virtio ring
  Ring vring_ TA_GUARDED(lock_){this};

  // the buffer used to receive entropy
  std::unique_ptr<dma_buffer::ContiguousBuffer> buf_ TA_GUARDED(lock_);
};

class RngDriver : public fdf::DriverBase2 {
 public:
  static constexpr char kDriverName[] = "virtio-rng";

  RngDriver();
  ~RngDriver() override = default;

  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

 private:
  std::unique_ptr<RngDevice> device_;
};

}  // namespace virtio

#endif  // SRC_DEVICES_MISC_DRIVERS_VIRTIO_RNG_RNG_H_
