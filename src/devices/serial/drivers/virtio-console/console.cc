// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "console.h"

#include <fidl/fuchsia.hardware.pty/cpp/wire.h>
#include <lib/ddk/debug.h>
#include <lib/zx/vmar.h>
#include <string.h>

#include <algorithm>
#include <memory>
#include <utility>

#include <ddktl/fidl.h>
#include <fbl/algorithm.h>
#include <fbl/auto_lock.h>
#include <virtio/virtio.h>

#include "fidl/fuchsia.hardware.pty/cpp/wire_messaging.h"
#include "lib/fidl/cpp/wire/channel.h"

namespace virtio {

TransferBuffer::TransferBuffer() { memset(&buf_, 0, sizeof(buf_)); }

TransferBuffer::~TransferBuffer() { io_buffer_release(&buf_); }

zx_status_t TransferBuffer::Init(const zx::bti& bti, size_t count, uint32_t chunk_size) {
  if (!count)
    return ZX_OK;

  const size_t size = count * chunk_size;

  TransferDescriptor* descriptor = new TransferDescriptor[count];
  if (!descriptor) {
    zxlogf(ERROR, "Failed to allocate transfer descriptors (%d)", ZX_ERR_NO_MEMORY);
    return ZX_ERR_NO_MEMORY;
  }

  descriptor_.reset(descriptor, count);

  zx_status_t status = io_buffer_init(&buf_, bti.get(), size, IO_BUFFER_RW | IO_BUFFER_CONTIG);
  if (status != ZX_OK) {
    zxlogf(ERROR, "Failed to allocate transfer buffers: %s", zx_status_get_string(status));
    return status;
  }

  count_ = count;

  void* virt = io_buffer_virt(&buf_);
  zx_paddr_t phys = io_buffer_phys(&buf_);
  for (size_t i = 0; i < count_; ++i) {
    TransferDescriptor& desc = descriptor_[i];

    desc.virt = reinterpret_cast<uint8_t*>(virt) + i * chunk_size;
    desc.phys = phys + i * chunk_size;
    desc.total_len = chunk_size;
    desc.used_len = 0;
    desc.processed_len = 0;
  }

  return ZX_OK;
}

TransferDescriptor* TransferBuffer::GetDescriptor(size_t index) {
  if (index >= count_)
    return nullptr;
  return &descriptor_[index];
}

void TransferQueue::Add(TransferDescriptor* desc) { queue_.push_front(desc); }

TransferDescriptor* TransferQueue::Peek() {
  if (queue_.is_empty())
    return nullptr;
  return &queue_.back();
}

TransferDescriptor* TransferQueue::Dequeue() {
  if (queue_.is_empty())
    return nullptr;
  return queue_.pop_back();
}

bool TransferQueue::IsEmpty() const { return queue_.is_empty(); }

ConsoleDevice::ConsoleDevice(zx_device_t* bus_device, zx::bti bti, std::unique_ptr<Backend> backend)
    : virtio::Device(std::move(bti), std::move(backend)), DeviceType(bus_device) {}

ConsoleDevice::~ConsoleDevice() = default;

// We don't need to hold request_lock_ during initialization
zx_status_t ConsoleDevice::Init() TA_NO_THREAD_SAFETY_ANALYSIS {
  zxlogf(TRACE, "entry");

  if (zx_status_t status = zx::eventpair::create(0, &event_, &event_remote_); status != ZX_OK) {
    zxlogf(ERROR, "Failed to create event pair: %s", zx_status_get_string(status));
    return status;
  }

  // It's a common part for all virtio devices: reset the device, notify
  // about the driver and negotiate supported features
  DeviceReset();
  DriverStatusAck();
  if (!(DeviceFeaturesSupported() & VIRTIO_F_VERSION_1)) {
    zxlogf(ERROR, "Legacy virtio interface is not supported by this driver");
    return ZX_ERR_NOT_SUPPORTED;
  }
  DriverFeaturesAck(VIRTIO_F_VERSION_1);

  if (zx_status_t status = DeviceStatusFeaturesOk(); status != ZX_OK) {
    zxlogf(ERROR, "Feature negotiation failed: %s", zx_status_get_string(status));
    return status;
  }

  if (zx_status_t status = port0_receive_queue_.Init(0, kDescriptors); status != ZX_OK) {
    zxlogf(ERROR, "Failed to initialize receive queue: %s", zx_status_get_string(status));
    return status;
  }

  if (zx_status_t status = port0_receive_buffer_.Init(bti_, kDescriptors, kChunkSize);
      status != ZX_OK) {
    zxlogf(ERROR, "Failed to allocate buffers for receive queue: %s", zx_status_get_string(status));
    return status;
  }

  // Initially the whole receive buffer is available for device to write, so
  // put all descriptors in the virtio ring available list
  for (size_t i = 0; i < kDescriptors; ++i) {
    TransferDescriptor* desc = port0_receive_buffer_.GetDescriptor(i);
    if (zx_status_t status = QueueTransfer(&port0_receive_queue_, port0_receive_in_flight_, desc,
                                           desc->total_len, /*write=*/false);
        status != ZX_OK) {
      return status;
    }
  }

  if (zx_status_t status = port0_transmit_queue_.Init(1, kDescriptors); status != ZX_OK) {
    zxlogf(ERROR, "Failed to initialize transmit queue: %s", zx_status_get_string(status));
    return status;
  }

  if (zx_status_t status = port0_transmit_buffer_.Init(bti_, kDescriptors, kChunkSize);
      status != ZX_OK) {
    zxlogf(ERROR, "Failed to allocate buffers for transmit queue: %s",
           zx_status_get_string(status));
    return status;
  }

  // Initially the whole transmit buffer available for writing, so put all the
  // descriptors in the queue
  for (size_t i = 0; i < kDescriptors; ++i) {
    TransferDescriptor* desc = port0_transmit_buffer_.GetDescriptor(i);
    port0_transmit_descriptors_.Add(desc);
  }

  zx::result result =
      DdkAddService<fuchsia_hardware_pty::Service>(fuchsia_hardware_pty::Service::InstanceHandler({
          .device = bindings_.CreateHandler(this, fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            fidl::kIgnoreBindingClosure),
      }));
  if (result.is_error()) {
    zxlogf(ERROR, "Failed to add service: %s", result.status_string());
    return result.status_value();
  }

  {
    zx_status_t status = DdkAdd("virtio-console");
    if (status != ZX_OK) {
      zxlogf(ERROR, "Failed to register device: %s", zx_status_get_string(status));
      return status;
    }
  }

  StartIrqThread();
  DriverStatusOk();

  // VIRTIO 1.x Section 3.1.1: the driver must not notify the device of available buffers before
  // setting DRIVER_OK.
  {
    fbl::AutoLock a(&request_lock_);
    port0_receive_queue_.Kick();
  }

  zxlogf(TRACE, "exit");
  return ZX_OK;
}

void ConsoleDevice::DdkUnbind(ddk::UnbindTxn txn) {
  ZX_ASSERT(!unbind_txn_.has_value());
  ddk::UnbindTxn& unbind_txn = unbind_txn_.emplace(std::move(txn));
  auto cleanup = [&unbind_txn]() { unbind_txn.Reply(); };
  bindings_.set_empty_set_handler(cleanup);
  if (!bindings_.CloseAll(ZX_OK)) {
    // Binding set was already empty.
    cleanup();
  }
}

zx_status_t ConsoleDevice::QueueTransfer(Ring* ring,
                                         std::array<TransferDescriptor*, kDescriptors>& in_flight,
                                         TransferDescriptor* trans, uint32_t len, bool write) {
  uint16_t index;
  vring_desc* desc = ring->AllocDescChain(1, &index);
  if (!desc) {
    // This should not happen
    zxlogf(ERROR, "Failed to find free descriptor for the virtio ring");
    return ZX_ERR_NO_MEMORY;
  }

  ZX_ASSERT(index < in_flight.size());
  ZX_ASSERT(in_flight[index] == nullptr);
  in_flight[index] = trans;

  desc->addr = trans->phys;
  desc->len = len;
  // writeable for the driver is readonly for the device and vice versa
  desc->flags = write ? 0 : VRING_DESC_F_WRITE;
  ring->SubmitChain(index);

  return ZX_OK;
}

TransferDescriptor* ConsoleDevice::ReclaimUsedDescriptor(
    Ring& ring, std::array<TransferDescriptor*, kDescriptors>& in_flight, uint32_t id) {
  const uint16_t index = static_cast<uint16_t>(id);
  if (!ring.FreeDesc(index)) {
    return nullptr;
  }
  ZX_ASSERT(index < in_flight.size());
  TransferDescriptor* trans = std::exchange(in_flight[index], nullptr);
  if (!trans || trans->InContainer()) {
    return nullptr;
  }
  return trans;
}

void ConsoleDevice::OnReceiveUsedElem(vring_used_elem* elem, bool& rx_added,
                                      std::array<TransferDescriptor*, kDescriptors>& rx_to_recycle,
                                      size_t& rx_to_recycle_count) {
  // VIRTIO 1.4 Section 2.7.5.1, 2.7.8, and 5.3.6.1: this driver only submits single-descriptor
  // transfers, so identify the completed buffer via host-owned in-flight state instead of
  // re-reading device-accessible descriptor table fields.
  TransferDescriptor* trans =
      ReclaimUsedDescriptor(port0_receive_queue_, port0_receive_in_flight_, elem->id);
  if (!trans) {
    return;
  }

  if (elem->len == 0) {
    // Defer recycling until after draining the used ring so duplicate entries in the same batch
    // cannot observe the slot re-allocated before the device is notified.
    ZX_ASSERT(rx_to_recycle_count < rx_to_recycle.size());
    rx_to_recycle[rx_to_recycle_count++] = trans;
    return;
  }

  if (elem->len > trans->total_len) {
    zxlogf(WARNING, "Receive completion length %u exceeds buffer size %u; clamping", elem->len,
           trans->total_len);
  }
  trans->processed_len = 0;
  trans->used_len = std::min(trans->total_len, elem->len);
  port0_receive_descriptors_.Add(trans);
  rx_added = true;
}

void ConsoleDevice::OnTransmitUsedElem(vring_used_elem* elem, bool& tx_added) {
  // VIRTIO 1.4 Section 2.7.8 and 5.3.6.1: transmit buffers are device-read-only, so ignore
  // elem->len (modern devices set it to 0) and identify the completed buffer via host-owned
  // in-flight state.
  TransferDescriptor* trans =
      ReclaimUsedDescriptor(port0_transmit_queue_, port0_transmit_in_flight_, elem->id);
  if (!trans) {
    return;
  }

  port0_transmit_descriptors_.Add(trans);
  tx_added = true;
}

void ConsoleDevice::IrqRingUpdate() {
  zxlogf(TRACE, "entry");

  fbl::AutoLock a(&request_lock_);

  bool rx_added = false;
  std::array<TransferDescriptor*, kDescriptors> rx_to_recycle = {};
  size_t rx_to_recycle_count = 0;
  // These callbacks are called synchronously while request_lock_ is held.
  port0_receive_queue_.IrqRingUpdate([this, &rx_added, &rx_to_recycle, &rx_to_recycle_count](
                                         vring_used_elem* elem) TA_NO_THREAD_SAFETY_ANALYSIS {
    OnReceiveUsedElem(elem, rx_added, rx_to_recycle, rx_to_recycle_count);
  });
  bool rx_recycled = false;
  for (size_t i = 0; i < rx_to_recycle_count; ++i) {
    TransferDescriptor* trans = rx_to_recycle[i];
    if (QueueTransfer(&port0_receive_queue_, port0_receive_in_flight_, trans, trans->total_len,
                      /*write=*/false) == ZX_OK) {
      rx_recycled = true;
    }
  }
  if (rx_recycled) {
    port0_receive_queue_.Kick();
  }
  if (rx_added) {
    event_.signal_peer(0, DEV_STATE_READABLE);
  }

  bool tx_added = false;
  port0_transmit_queue_.IrqRingUpdate(
      [this, &tx_added](vring_used_elem* elem)
          TA_NO_THREAD_SAFETY_ANALYSIS { OnTransmitUsedElem(elem, tx_added); });
  if (tx_added) {
    event_.signal_peer(0, DEV_STATE_WRITABLE);
  }
  zxlogf(TRACE, "exit");
}

void ConsoleDevice::AddConnection(fidl::ServerEnd<fuchsia_hardware_pty::Device> server_end) {
  bindings_.AddBinding(fdf::Dispatcher::GetCurrent()->async_dispatcher(), std::move(server_end),
                       this, [](fidl::UnbindInfo) {});
}

void ConsoleDevice::Clone(CloneRequestView request, CloneCompleter::Sync& completer) {
  AddConnection(fidl::ServerEnd<fuchsia_hardware_pty::Device>(request->request.TakeChannel()));
}

void ConsoleDevice::Close(CloseCompleter::Sync& completer) {
  completer.ReplySuccess();
  // TODO(https://fxbug.dev/42067652): this does not correctly close the channel.
  completer.Close(ZX_OK);
}

void ConsoleDevice::Query(QueryCompleter::Sync& completer) {
  const std::string_view kProtocol = fidl::DiscoverableProtocolName<fuchsia_hardware_pty::Device>;
  // TODO(https://fxbug.dev/42052765): avoid the const cast.
  uint8_t* data = reinterpret_cast<uint8_t*>(const_cast<char*>(kProtocol.data()));
  completer.Reply(fidl::VectorView<uint8_t>::FromExternal(data, kProtocol.size()));
}

void ConsoleDevice::Read(ReadRequestView request, ReadCompleter::Sync& completer) {
  zxlogf(TRACE, "entry");

  fbl::AutoLock a(&request_lock_);

  TransferDescriptor* desc = port0_receive_descriptors_.Peek();
  if (!desc) {
    event_.signal_peer(DEV_STATE_READABLE, 0);
    return completer.ReplyError(ZX_ERR_SHOULD_WAIT);
  }

  uint8_t buf[fuchsia_io::wire::kMaxBuf];
  uint32_t len = static_cast<uint32_t>(std::min(std::initializer_list<uint64_t>{
      std::numeric_limits<uint32_t>::max(),
      sizeof(buf),
      request->count,
      desc->used_len - desc->processed_len,
  }));
  memcpy(buf, desc->virt + desc->processed_len, len);
  desc->processed_len += len;

  // Did we read the whole buffer? If so return it back to the device
  if (desc->processed_len == desc->used_len) {
    port0_receive_descriptors_.Dequeue();
    if (QueueTransfer(&port0_receive_queue_, port0_receive_in_flight_, desc, desc->total_len,
                      /*write=*/false) == ZX_OK) {
      port0_receive_queue_.Kick();
    }
  }

  zxlogf(TRACE, "exit");
  completer.ReplySuccess(fidl::VectorView<uint8_t>::FromExternal(buf, len));
}

void ConsoleDevice::Write(WriteRequestView request, WriteCompleter::Sync& completer) {
  zxlogf(TRACE, "entry");

  uint64_t count = request->data.size();
  if (count > UINT32_MAX)
    count = UINT32_MAX;

  fbl::AutoLock a(&request_lock_);

  TransferDescriptor* desc = port0_transmit_descriptors_.Dequeue();
  if (!desc) {
    event_.signal_peer(DEV_STATE_WRITABLE, 0);
    return completer.ReplyError(ZX_ERR_SHOULD_WAIT);
  }

  uint32_t len = std::min(static_cast<uint32_t>(count), desc->total_len);
  memcpy(desc->virt, request->data.data(), len);
  desc->used_len = len;

  if (zx_status_t status = QueueTransfer(&port0_transmit_queue_, port0_transmit_in_flight_, desc,
                                         desc->used_len, /*write=*/true);
      status != ZX_OK) {
    port0_transmit_descriptors_.Add(desc);
    return completer.ReplyError(status);
  }
  port0_transmit_queue_.Kick();

  zxlogf(TRACE, "exit");
  completer.ReplySuccess(len);
}

void ConsoleDevice::Describe(DescribeCompleter::Sync& completer) {
  zx::eventpair event;
  if (zx_status_t status = event_remote_.duplicate(ZX_RIGHT_SAME_RIGHTS, &event); status != ZX_OK) {
    completer.Close(status);
  } else {
    fidl::Arena alloc;
    completer.Reply(fuchsia_hardware_pty::wire::DeviceDescribeResponse::Builder(alloc)
                        .event(std::move(event))
                        .Build());
  }
}

void ConsoleDevice::OpenClient(OpenClientRequestView request,
                               OpenClientCompleter::Sync& completer) {
  completer.Reply(ZX_ERR_NOT_SUPPORTED);
}
void ConsoleDevice::ClrSetFeature(ClrSetFeatureRequestView request,
                                  ClrSetFeatureCompleter::Sync& completer) {
  completer.Reply(ZX_ERR_NOT_SUPPORTED, {});
}
void ConsoleDevice::GetWindowSize(GetWindowSizeCompleter::Sync& completer) {
  completer.Reply(ZX_ERR_NOT_SUPPORTED, {});
}
void ConsoleDevice::MakeActive(MakeActiveRequestView request,
                               MakeActiveCompleter::Sync& completer) {
  completer.Reply(ZX_ERR_NOT_SUPPORTED);
}
void ConsoleDevice::ReadEvents(ReadEventsCompleter::Sync& completer) {
  completer.Reply(ZX_ERR_NOT_SUPPORTED, {});
}
void ConsoleDevice::SetWindowSize(SetWindowSizeRequestView request,
                                  SetWindowSizeCompleter::Sync& completer) {
  completer.Reply(ZX_ERR_NOT_SUPPORTED);
}

}  // namespace virtio
