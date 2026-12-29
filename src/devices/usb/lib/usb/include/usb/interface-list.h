// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_INTERFACE_LIST_H_
#define SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_INTERFACE_LIST_H_

#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/zx/result.h>

#include <cstddef>
#include <cstdint>
#include <iterator>
#include <limits>
#include <optional>
#include <span>
#include <type_traits>
#include <utility>
#include <vector>

#include <usb/descriptors.h>

namespace usb_descriptors {

// Safe, const-correct, non-owning forward iterator over raw USB descriptor bytes in standard USB
// wire format.
//
// Returned descriptor pointers point directly into the underlying span and remain valid only while
// the backing storage remains alive and unmodified.
class DescriptorIter {
 public:
  DescriptorIter() = default;
  explicit DescriptorIter(std::span<const uint8_t> descriptors) : descriptors_(descriptors) {}

  // Resets the iterator to the beginning of the descriptor span.
  void Reset() { offset_ = 0; }

  // Returns the full descriptor span backing this iterator.
  std::span<const uint8_t> descriptors() const { return descriptors_; }

  // Returns the unconsumed suffix of the descriptor span starting at the current position.
  std::span<const uint8_t> remaining() const { return descriptors_.subspan(offset_); }

  // Returns a pointer to one past the end of the backing descriptor span.
  const uint8_t* end_ptr() const { return descriptors_.data() + descriptors_.size(); }

  // Returns the descriptor header at the current position, or nullptr if the remaining bytes do not
  // contain a valid, complete descriptor (i.e. fewer than sizeof(usb_descriptor_header_t) bytes
  // remain, b_length < sizeof(usb_descriptor_header_t), or b_length exceeds remaining bytes).
  const usb_descriptor_header_t* Peek() const;

  // Advances past the current descriptor. Returns false without advancing if Peek() would return
  // nullptr.
  bool Advance();

  // Returns a pointer to the current descriptor if Peek() succeeds, |structure_size| > 0, and the
  // descriptor's declared b_length is at least |structure_size|; otherwise returns nullptr.
  // Prefer GetStruct<T>() for typed descriptor access.
  const void* GetStructure(size_t structure_size) const;

  // Returns a typed pointer to the current descriptor if it is valid per Peek() and its declared
  // b_length is at least sizeof(T); otherwise returns nullptr.
  template <typename T>
    requires(std::is_trivially_copyable_v<T> && alignof(T) == 1 &&
             sizeof(T) >= sizeof(usb_descriptor_header_t) &&
             sizeof(T) <= std::numeric_limits<uint8_t>::max())
  const T* GetStruct() const {
    const usb_descriptor_header_t* header = Peek();
    if (!header || header->b_length < sizeof(T)) {
      return nullptr;
    }
    return reinterpret_cast<const T*>(header);
  }

  // Advances to and returns the next interface descriptor, optionally skipping alternate settings
  // (b_alternate_setting != 0).
  //
  // If |assoc| is non-null and one or more interface association descriptors (IADs) precede the
  // returned interface, |*assoc| is set to the first such IAD (ignoring subsequent duplicate IADs).
  // If no IAD precedes the returned interface, or if no interface is found, |*assoc| is unchanged.
  const usb_interface_info_descriptor_t* NextInterface(
      bool skip_alt, const usb_interface_assoc_descriptor_t** assoc = nullptr);

  // Advances to and returns the next endpoint descriptor within the current interface. Stops
  // without advancing at an interface or interface association descriptor.
  const usb_endpoint_info_descriptor_t* NextEndpoint();

  // Advances to and returns the next SuperSpeed endpoint companion descriptor within the current
  // endpoint. Stops without advancing at an endpoint, interface, or interface association
  // descriptor.
  const usb_ss_ep_comp_descriptor_info_t* NextSsEpComp();

  // Advances to and returns the next SuperSpeedPlus isochronous endpoint companion descriptor
  // within the current endpoint. Stops without advancing at an endpoint, interface, or interface
  // association descriptor.
  const usb_ss_isoch_ep_comp_descriptor_t* NextSsIsochEpComp();

 private:
  std::span<const uint8_t> descriptors_;
  size_t offset_ = 0;
};

// DescriptorList iterates all non-interface descriptors belonging to an Interface, stopping before
// the next interface or interface association descriptor. The returned descriptor pointers are
// valid for the lifetime of the backing InterfaceList or descriptor buffer.
//
// Example Usage:
//   zx::result interfaces = usb_descriptors::InterfaceList::Create(client, /*skip_alt=*/true);
//   if (interfaces.is_error()) {
//     ...
//   }
//   for (const auto& interface : *interfaces) {
//     for (const auto& descriptor : interface.GetDescriptorList()) {
//       if (descriptor.b_descriptor_type ==
//           fuchsia_hardware_usb_descriptor::DescriptorType::kHid) {
//         ...
//       }
//     }
//   }
class DescriptorList {
 private:
  class iterator_impl;

 public:
  using iterator = iterator_impl;
  using const_iterator = iterator_impl;

  DescriptorList(const DescriptorIter& iter, const usb_interface_info_descriptor_t* descriptor)
      : iter_(iter), descriptor_(descriptor) {}

  DescriptorList() = delete;

  const usb_interface_info_descriptor_t* descriptor() const { return descriptor_; }

  iterator begin() const;
  const_iterator cbegin() const;
  iterator end() const;
  const_iterator cend() const;

 private:
  class iterator_impl {
   public:
    using iterator_category = std::forward_iterator_tag;
    using difference_type = std::ptrdiff_t;
    using value_type = usb_descriptor_header_t;
    using pointer = const usb_descriptor_header_t*;
    using reference = const usb_descriptor_header_t&;

    friend class DescriptorList;

    iterator_impl() = default;
    iterator_impl(const DescriptorIter& iter, const usb_descriptor_header_t* header)
        : iter_(iter), header_(header) {}

    bool operator==(const iterator_impl& other) const { return other.header_ == header_; }
    bool operator!=(const iterator_impl& other) const { return !(*this == other); }

    iterator_impl operator++(int) {
      iterator_impl ret(*this);
      ++(*this);
      return ret;
    }

    iterator_impl& operator++() {
      header_ = ReadHeader(&iter_);
      return *this;
    }

    const usb_descriptor_header_t* header() const { return header_; }
    const usb_descriptor_header_t& operator*() const { return *header_; }
    const usb_descriptor_header_t* operator->() const { return header_; }

   private:
    static const usb_descriptor_header_t* ReadHeader(DescriptorIter* iter);

    DescriptorIter iter_;
    const usb_descriptor_header_t* header_ = nullptr;
  };

  DescriptorIter iter_;
  const usb_interface_info_descriptor_t* descriptor_;
};

// Endpoint is accessed by iterating on EndpointList. It contains pointers to an endpoint descriptor
// and its optional SuperSpeed companion descriptors (USB 3.2 Section 9.6.7 and 9.6.8). Returned
// pointers are valid for the lifetime of the backing InterfaceList or descriptor buffer.
class Endpoint {
 public:
  Endpoint() = default;
  Endpoint(
      const usb_endpoint_info_descriptor_t* descriptor,
      std::optional<const usb_ss_ep_comp_descriptor_info_t*> ss_companion,
      std::optional<const usb_ss_isoch_ep_comp_descriptor_t*> ss_isoch_companion = std::nullopt)
      : descriptor_(descriptor),
        ss_companion_(ss_companion),
        ss_isoch_companion_(ss_isoch_companion) {}

  const usb_endpoint_info_descriptor_t* descriptor() const { return descriptor_; }

  std::optional<const usb_ss_ep_comp_descriptor_info_t*> ss_companion() const {
    return ss_companion_;
  }
  std::optional<const usb_ss_isoch_ep_comp_descriptor_t*> ss_isoch_companion() const {
    return ss_isoch_companion_;
  }
  bool has_companion() const { return ss_companion_.has_value(); }

 private:
  const usb_endpoint_info_descriptor_t* descriptor_ = nullptr;
  std::optional<const usb_ss_ep_comp_descriptor_info_t*> ss_companion_;
  std::optional<const usb_ss_isoch_ep_comp_descriptor_t*> ss_isoch_companion_;
};

// EndpointList iterates all USB endpoint descriptors belonging to an Interface. Returned descriptor
// pointers are valid for the lifetime of the backing InterfaceList or descriptor buffer.
class EndpointList {
 private:
  class iterator_impl;

 public:
  using iterator = iterator_impl;
  using const_iterator = iterator_impl;

  EndpointList(const DescriptorIter& iter, const usb_interface_info_descriptor_t* descriptor)
      : iter_(iter), descriptor_(descriptor) {}

  EndpointList() = delete;

  const usb_interface_info_descriptor_t* descriptor() const { return descriptor_; }

  iterator begin() const;
  const_iterator cbegin() const;
  iterator end() const;
  const_iterator cend() const;

 private:
  class iterator_impl {
   public:
    // Stashing iterator: *it and -> yield references bound to this iterator's lifetime while the
    // descriptor pointers inside Endpoint remain valid for the backing descriptor buffer's
    // lifetime. Copyable for multi-pass scanning, but tagged as input_iterator to satisfy C++20
    // reference-lifetime requirements.
    using iterator_category = std::input_iterator_tag;
    using difference_type = std::ptrdiff_t;
    using value_type = Endpoint;
    using pointer = const Endpoint*;
    using reference = const Endpoint&;

    friend class EndpointList;

    iterator_impl() = default;

    bool operator==(const iterator_impl& other) const {
      return endpoint_.descriptor() == other.endpoint_.descriptor();
    }
    bool operator!=(const iterator_impl& other) const { return !(*this == other); }

    iterator_impl operator++(int) {
      iterator_impl ret(*this);
      ++(*this);
      return ret;
    }

    iterator_impl& operator++() {
      endpoint_ = ReadEp(&iter_);
      return *this;
    }

    const Endpoint& operator*() const [[clang::lifetimebound]] { return endpoint_; }
    const Endpoint* operator->() const [[clang::lifetimebound]] { return &endpoint_; }

   private:
    iterator_impl(const DescriptorIter& iter, Endpoint endpoint)
        : iter_(iter), endpoint_(endpoint) {}

    static Endpoint ReadEp(DescriptorIter* iter);

    DescriptorIter iter_;
    Endpoint endpoint_;
  };

  DescriptorIter iter_;
  const usb_interface_info_descriptor_t* descriptor_;
};

// Interface is accessed by iterating on InterfaceList or UnownedInterfaceList. It contains a
// pointer to an interface descriptor and, when part of an interface association, a pointer to the
// association descriptor. Returned descriptor pointers are valid for the lifetime of the backing
// InterfaceList or descriptor buffer.
class Interface {
 private:
  struct InterfaceAssociation;

 public:
  DescriptorList GetDescriptorList() const;
  EndpointList GetEndpointList() const;
  const usb_interface_info_descriptor_t* descriptor() const { return descriptor_; }
  const usb_interface_assoc_descriptor_t* association() const {
    return assoc_ ? assoc_->assoc_desc : nullptr;
  }

  // Returns the byte length from this interface descriptor up to the next interface (or its
  // preceding interface association descriptor), or to the end of the descriptor buffer.
  size_t length(bool skip_alt) const;

  friend class UnownedInterfaceList;

 private:
  struct InterfaceAssociation {
    const usb_interface_assoc_descriptor_t* assoc_desc;
    // Remaining alternate-0 interfaces in this association.
    uint8_t interface_count;
  };

  Interface() = default;
  Interface(const DescriptorIter& iter, const usb_interface_info_descriptor_t* descriptor,
            const usb_interface_assoc_descriptor_t* association);

  // Advances iter_ to the next interface descriptor.
  void Next(bool skip_alt);

  const usb_interface_info_descriptor_t* descriptor_ = nullptr;
  DescriptorIter iter_;
  std::optional<InterfaceAssociation> assoc_;
};

// Non-owning view over raw USB descriptor bytes for enumerating USB interfaces. The caller must
// guarantee that the backing descriptor bytes outlive the UnownedInterfaceList and any iterators
// or descriptors obtained from it.
class UnownedInterfaceList {
 private:
  class iterator_impl;

 public:
  using iterator = iterator_impl;
  using const_iterator = iterator_impl;

  UnownedInterfaceList() = delete;

  UnownedInterfaceList(const DescriptorIter& iter, bool skip_alt)
      : iter_(iter), skip_alt_(skip_alt) {}
  UnownedInterfaceList(std::span<const uint8_t> descriptors, bool skip_alt)
      : iter_(descriptors), skip_alt_(skip_alt) {}

  iterator begin() const;
  const_iterator cbegin() const;
  iterator end() const;
  const_iterator cend() const;

  std::span<const uint8_t> descriptors() const { return iter_.descriptors(); }

 private:
  class iterator_impl {
   public:
    // Stashing iterator: *it, ->, and get() yield references/pointers bound to this iterator's
    // lifetime while the descriptor pointers inside Interface remain valid for the backing
    // descriptor buffer's lifetime. Copyable for multi-pass scanning, but tagged as
    // input_iterator to satisfy C++20 reference-lifetime requirements.
    using iterator_category = std::input_iterator_tag;
    using difference_type = std::ptrdiff_t;
    using value_type = Interface;
    using pointer = const Interface*;
    using reference = const Interface&;

    iterator_impl() = default;
    iterator_impl(const DescriptorIter& iter, bool skip_alt,
                  const usb_interface_info_descriptor_t* descriptor,
                  const usb_interface_assoc_descriptor_t* association)
        : skip_alt_(skip_alt), interface_(iter, descriptor, association) {}

    bool operator==(const iterator_impl& other) const {
      return interface_.descriptor_ == other.interface_.descriptor_;
    }
    bool operator!=(const iterator_impl& other) const { return !(*this == other); }

    iterator_impl operator++(int) {
      iterator_impl ret(*this);
      ++(*this);
      return ret;
    }

    iterator_impl& operator++() {
      interface_.Next(skip_alt_);
      return *this;
    }

    const Interface* get() const [[clang::lifetimebound]] { return &interface_; }
    const Interface& operator*() const [[clang::lifetimebound]] { return interface_; }
    const Interface* operator->() const [[clang::lifetimebound]] { return &interface_; }

   private:
    bool skip_alt_ = false;
    Interface interface_;
  };

  DescriptorIter iter_;
  bool skip_alt_;
};

// Owning USB interface enumerator backed by fuchsia.hardware.usb/Usb. All descriptors accessed via
// iterators and child lists are valid for the lifetime of the owning InterfaceList (and remain
// valid across moves of the InterfaceList, since ownership of the underlying descriptor buffer is
// transferred).
//
// Alternate interface settings (b_alternate_setting != 0) are skipped when skip_alt is true (USB
// 2.0 Section 9.6.5).
class InterfaceList {
 public:
  using iterator = UnownedInterfaceList::iterator;
  using const_iterator = UnownedInterfaceList::const_iterator;

  InterfaceList() = delete;
  InterfaceList(std::vector<uint8_t> descriptors, bool skip_alt)
      : descriptors_(std::move(descriptors)), skip_alt_(skip_alt) {}

  InterfaceList(const InterfaceList&) = delete;
  InterfaceList& operator=(const InterfaceList&) = delete;

  // Moved-from InterfaceList instances are guaranteed to have an empty descriptor buffer
  // (descriptors().empty() == true, begin() == end()).
  InterfaceList(InterfaceList&&) noexcept = default;
  InterfaceList& operator=(InterfaceList&& other) noexcept {
    if (this != &other) {
      descriptors_ = std::move(other.descriptors_);
      other.descriptors_.clear();
      skip_alt_ = other.skip_alt_;
    }
    return *this;
  }

  ~InterfaceList() = default;

  // Fetches raw USB descriptors from |client| via fuchsia.hardware.usb/Usb.GetDescriptors and
  // returns an owning InterfaceList.
  static zx::result<InterfaceList> Create(fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> client,
                                          bool skip_alt);

  UnownedInterfaceList as_unowned() const [[clang::lifetimebound]] {
    return UnownedInterfaceList(descriptors_, skip_alt_);
  }

  iterator begin() const [[clang::lifetimebound]] { return as_unowned().begin(); }
  const_iterator cbegin() const [[clang::lifetimebound]] { return as_unowned().cbegin(); }
  iterator end() const [[clang::lifetimebound]] { return as_unowned().end(); }
  const_iterator cend() const [[clang::lifetimebound]] { return as_unowned().cend(); }

  std::span<const uint8_t> descriptors() const [[clang::lifetimebound]] { return descriptors_; }

 private:
  std::vector<uint8_t> descriptors_;
  bool skip_alt_;
};

static_assert(std::forward_iterator<DescriptorList::iterator>);
static_assert(std::input_iterator<EndpointList::iterator>);
static_assert(std::input_iterator<UnownedInterfaceList::iterator>);

}  // namespace usb_descriptors

#endif  // SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_INTERFACE_LIST_H_
