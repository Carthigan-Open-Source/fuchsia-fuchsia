// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#ifndef SRC_DEVICES_BUS_LIB_VIRTIO_INCLUDE_LIB_VIRTIO_RING_H_
#define SRC_DEVICES_BUS_LIB_VIRTIO_INCLUDE_LIB_VIRTIO_RING_H_

#include <lib/dma-buffer/buffer.h>
#include <lib/memory_barriers/memory_barriers.h>
#include <zircon/types.h>

#include <cstdint>
#include <memory>
#include <vector>

#include <virtio/virtio_ring.h>

namespace virtio {

class Device;

class Ring {
 public:
  explicit Ring(Device* device);

  Ring(const Ring& other) = delete;
  Ring& operator=(const Ring& other) = delete;
  Ring(Ring&& other) noexcept;
  Ring& operator=(Ring&& other) noexcept;

  ~Ring();

  // Initialize ring |index| with default (device-offered) size.
  zx_status_t Init(uint16_t index);
  zx_status_t Init(uint16_t index, uint16_t count);

  // Returns false if |desc_index| is out of bounds or not a single-descriptor allocation.
  bool FreeDesc(uint16_t desc_index);
  // Frees a descriptor chain starting at |head_index| using driver-owned chain metadata,
  // invoking |on_desc| on each descriptor before freeing it. Returns false if |head_index|
  // is out of bounds or not the head of an allocated chain.
  template <typename OnDesc>
  bool FreeDescChain(uint16_t head_index, OnDesc&& on_desc);
  bool FreeDescChain(uint16_t head_index);
  struct vring_desc* AllocDescChain(uint16_t count, uint16_t* start_index);
  void SubmitChain(uint16_t desc_index);
  void Kick();

  bool IsValidDescIndex(uint16_t index) const { return index < ring_.num; }

  struct vring_desc* DescFromIndex(uint16_t index) {
    if (!IsValidDescIndex(index)) {
      return nullptr;
    }
    return &ring_.desc[index];
  }

  // VIRTIO 1.4 Section 2.7.5.1 / 2.7.13: advances |index| to the next descriptor in an allocated
  // chain using host-owned metadata rather than reading back DMA-shared desc->next.
  struct vring_desc* NextDesc(uint16_t* index) {
    if (index == nullptr || !IsValidDescIndex(*index) ||
        desc_meta_[*index].state == DescState::kFree) {
      return nullptr;
    }
    const uint16_t next = desc_meta_[*index].next;
    if (next == kDescListEnd) {
      return nullptr;
    }
    *index = next;
    return DescFromIndex(*index);
  }

  template <typename T>
  void IrqRingUpdate(T free_chain);

  bool NoNotify() {
    // VIRTIO 1.4 Section 2.7.13.4.1: order prior avail->idx writes before checking used->flags.
    DataMemoryBarrier();
    return (ReadVolatileU16(&ring_.used->flags) & VRING_USED_F_NO_NOTIFY) != 0;
  }
  // VIRTIO 1.4 Section 2.7.6: VRING_AVAIL_F_NO_INTERRUPT is the only defined avail->flags bit;
  // use single volatile stores rather than read-modify-write on DMA memory.
  void SetNoInterrupt() { WriteVolatileU16(&ring_.avail->flags, VRING_AVAIL_F_NO_INTERRUPT); }
  // Note that unless you are performing you own memory barriers, you most likely want to use the
  // combined ClearNoInterruptCheckHasWork below.
  void ClearNoInterrupt() { WriteVolatileU16(&ring_.avail->flags, 0); }
  // VIRTIO 1.4 Section 2.7.8: single-fetch volatile load of device-written used->idx.
  bool HasWork() { return ReadVolatileU16(&ring_.used->idx) != ring_.last_used; }

  // Re-enables interrupts and then checks if there is any work pending. This is performed with an
  // appropriate barrier to ensure the driver cannot observe a state that would cause it to fail to
  // an inject an interrupt, whilst at the same time we are waiting for one.
  bool ClearNoInterruptCheckHasWork() {
    ClearNoInterrupt();
    // Perform a memory barrier to ensure the load in HasWork does not get reordered before the
    // store in ClearNoInterrupt.
    DataMemoryBarrier();
    return HasWork();
  }

  // Provides access to the underlying memory. Meant for use in tests.
  vring& vring_unsafe() { return ring_; }

 private:
  // VIRTIO 1.4 Section 2.7 caps power-of-two split-virtqueue sizes at 32768.
  static constexpr uint16_t kMaxRingSize = 32768;
  // Driver-internal list terminator above kMaxRingSize (0xffff matches vring_init).
  static constexpr uint16_t kDescListEnd = 0xffff;

  enum class DescState : uint8_t {
    kFree,
    kAllocatedHead,
    kAllocatedChild,
  };

  struct DescMeta {
    uint16_t next = kDescListEnd;
    DescState state = DescState::kFree;
  };

  // VIRTIO 1.4 Section 2.7.8: single-fetch volatile loads from device-written used ring memory.
  static uint16_t ReadVolatileU16(const uint16_t* ptr) {
    return *static_cast<const volatile uint16_t*>(ptr);
  }
  static void WriteVolatileU16(uint16_t* ptr, uint16_t value) {
    *static_cast<volatile uint16_t*>(ptr) = value;
  }
  static uint32_t ReadVolatileU32(const uint32_t* ptr) {
    return *static_cast<const volatile uint32_t*>(ptr);
  }
  static vring_used_elem ReadUsedElem(const vring_used_elem* ptr) {
    return vring_used_elem{
        .id = ReadVolatileU32(&ptr->id),
        .len = ReadVolatileU32(&ptr->len),
    };
  }

  void ReleaseDesc(uint16_t desc_index);
  void LogInvalidUsedElemId(uint32_t id) const;
  void LogInvalidUsedIdxDelta(uint16_t cur_idx, uint16_t last_used) const;
  void LogInvalidChainHead(uint16_t index) const;

  Device* device_ = nullptr;

  std::unique_ptr<dma_buffer::ContiguousBuffer> ring_buffer_;
  // VIRTIO 1.4 Section 2.7.5.1: mirrors free-list and allocated-chain links in host memory so
  // DMA writes to ring_.desc cannot corrupt allocation, traversal, or chain reclamation.
  std::vector<DescMeta> desc_meta_;

  // VIRTIO 1.4 Section 2.7.6.1: host copy of avail->idx so SubmitChain never reads back DMA.
  uint16_t avail_idx_ = 0;
  uint16_t index_ = 0;

  vring ring_ = {};
};

// perform the main loop of finding free descriptor chains and passing it to a passed in function
template <typename T>
inline void Ring::IrqRingUpdate(T free_chain) {
  // TODO(https://fxbug.dev/349298661): Add back the trace logs below, once the
  // library only supports DFv2 logging (FDF_LOG).
  //
  // TRACEF("used flags %#x idx %#x last_used %u", ring_.used->flags, ring_.used->idx,
  //        ring_.last_used);

  // VIRTIO 1.4 Section 2.7.8: single-fetch used->idx before reading used->ring entries.
  const uint16_t cur_idx = ReadVolatileU16(&ring_.used->idx);
  uint16_t i = ring_.last_used;
  // Read memory barrier before processing a descriptor chain. If we see an updated used->idx
  // we must see updated descriptor chains in the used ring.
  ReadDataMemoryBarrier();
  if (static_cast<uint16_t>(cur_idx - i) > ring_.num) {
    LogInvalidUsedIdxDelta(cur_idx, i);
    ring_.last_used = cur_idx;
    return;
  }
  for (; i != cur_idx; ++i) {
    // TRACEF("looking at idx %u\n", i);

    struct vring_used_elem used_elem = ReadUsedElem(&ring_.used->ring[i & ring_.num_mask]);
    // TRACEF("used chain id %u, len %u\n", used_elem.id, used_elem.len);
    if (used_elem.id >= ring_.num) {
      LogInvalidUsedElemId(used_elem.id);
      continue;
    }

    // free the chain
    free_chain(&used_elem);
  }
  ring_.last_used = i;
}

template <typename OnDesc>
inline bool Ring::FreeDescChain(uint16_t head_index, OnDesc&& on_desc) {
  if (!IsValidDescIndex(head_index) || desc_meta_[head_index].state != DescState::kAllocatedHead) {
    LogInvalidChainHead(head_index);
    return false;
  }
  uint16_t index = head_index;
  for (uint32_t steps = 0; steps < ring_.num; ++steps) {
    if (steps > 0 &&
        (!IsValidDescIndex(index) || desc_meta_[index].state != DescState::kAllocatedChild)) {
      return false;
    }
    const uint16_t next = desc_meta_[index].next;
    on_desc(ring_.desc[index]);
    ReleaseDesc(index);
    if (next == kDescListEnd) {
      return true;
    }
    index = next;
  }
  return false;
}

void virtio_dump_desc(const struct vring_desc* desc);

}  // namespace virtio

#endif  // SRC_DEVICES_BUS_LIB_VIRTIO_INCLUDE_LIB_VIRTIO_RING_H_
