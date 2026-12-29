// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>

#include <usb/interface-list.h>

namespace usb_descriptors {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace {

template <typename T>
const T* NextWithinEndpoint(DescriptorIter& iter, fdescriptor::DescriptorType target_type) {
  const usb_descriptor_header_t* header;
  while ((header = iter.Peek()) != nullptr) {
    const uint8_t desc_type = header->b_descriptor_type;
    if (desc_type == fdescriptor::DescriptorType::kEndpoint ||
        desc_type == fdescriptor::DescriptorType::kInterface ||
        desc_type == fdescriptor::DescriptorType::kInterfaceAssociation) {
      return nullptr;
    }
    if (desc_type == target_type) {
      const auto* desc = iter.GetStruct<T>();
      if (!desc) {
        return nullptr;
      }
      iter.Advance();
      return desc;
    }
    iter.Advance();
  }
  return nullptr;
}

}  // namespace

const usb_descriptor_header_t* DescriptorIter::Peek() const {
  const size_t rem = descriptors_.size() - offset_;
  if (rem < sizeof(usb_descriptor_header_t)) {
    return nullptr;
  }
  const auto* header =
      reinterpret_cast<const usb_descriptor_header_t*>(descriptors_.data() + offset_);
  if (header->b_length < sizeof(usb_descriptor_header_t) || header->b_length > rem) {
    // A descriptor must be at least as large as the header and fit within the remaining buffer,
    // otherwise it could cause infinite loops or out-of-bounds reads.
    return nullptr;
  }
  return header;
}

bool DescriptorIter::Advance() {
  const usb_descriptor_header_t* header = Peek();
  if (!header) {
    return false;
  }
  offset_ += header->b_length;
  return true;
}

const void* DescriptorIter::GetStructure(size_t structure_size) const {
  const usb_descriptor_header_t* header = Peek();
  if (!header || structure_size == 0 || header->b_length < structure_size) {
    return nullptr;
  }
  return header;
}

const usb_interface_info_descriptor_t* DescriptorIter::NextInterface(
    bool skip_alt, const usb_interface_assoc_descriptor_t** assoc) {
  const usb_interface_assoc_descriptor_t* found_assoc = nullptr;
  const usb_descriptor_header_t* header;
  while ((header = Peek()) != nullptr) {
    if (header->b_descriptor_type == fdescriptor::DescriptorType::kInterfaceAssociation) {
      const auto* desc = GetStruct<usb_interface_assoc_descriptor_t>();
      if (!desc) {
        return nullptr;
      }
      if (!found_assoc) {
        found_assoc = desc;
      }
    } else if (header->b_descriptor_type == fdescriptor::DescriptorType::kInterface) {
      const auto* desc = GetStruct<usb_interface_info_descriptor_t>();
      if (!desc) {
        return nullptr;
      }
      if (!skip_alt || desc->b_alternate_setting == 0) {
        Advance();
        if (assoc && found_assoc) {
          *assoc = found_assoc;
        }
        return desc;
      }
    }
    Advance();
  }
  return nullptr;
}

const usb_endpoint_info_descriptor_t* DescriptorIter::NextEndpoint() {
  const usb_descriptor_header_t* header;
  while ((header = Peek()) != nullptr) {
    if (header->b_descriptor_type == fdescriptor::DescriptorType::kInterface ||
        header->b_descriptor_type == fdescriptor::DescriptorType::kInterfaceAssociation) {
      return nullptr;
    }
    if (header->b_descriptor_type == fdescriptor::DescriptorType::kEndpoint) {
      const auto* desc = GetStruct<usb_endpoint_info_descriptor_t>();
      if (!desc) {
        return nullptr;
      }
      Advance();
      return desc;
    }
    Advance();
  }
  return nullptr;
}

const usb_ss_ep_comp_descriptor_info_t* DescriptorIter::NextSsEpComp() {
  return NextWithinEndpoint<usb_ss_ep_comp_descriptor_info_t>(
      *this, fdescriptor::DescriptorType::kSsEpCompanion);
}

const usb_ss_isoch_ep_comp_descriptor_t* DescriptorIter::NextSsIsochEpComp() {
  return NextWithinEndpoint<usb_ss_isoch_ep_comp_descriptor_t>(
      *this, fdescriptor::DescriptorType::kSsIsochEpCompanion);
}

DescriptorList::iterator DescriptorList::begin() const {
  if (iter_.descriptors().empty()) {
    return end();
  }
  DescriptorIter iter = iter_;
  const usb_descriptor_header_t* header = iterator::ReadHeader(&iter);
  return iterator(iter, header);
}

DescriptorList::const_iterator DescriptorList::cbegin() const { return begin(); }

DescriptorList::iterator DescriptorList::end() const { return iterator(); }

DescriptorList::const_iterator DescriptorList::cend() const { return end(); }

const usb_descriptor_header_t* DescriptorList::iterator::ReadHeader(DescriptorIter* iter) {
  const usb_descriptor_header_t* ptr = iter->Peek();
  if (!ptr || ptr->b_descriptor_type == fdescriptor::DescriptorType::kInterface ||
      ptr->b_descriptor_type == fdescriptor::DescriptorType::kInterfaceAssociation) {
    return nullptr;
  }
  iter->Advance();
  return ptr;
}

EndpointList::iterator EndpointList::begin() const {
  if (iter_.descriptors().empty()) {
    return end();
  }
  DescriptorIter iter = iter_;
  Endpoint endpoint = iterator::ReadEp(&iter);
  return iterator(iter, endpoint);
}

EndpointList::const_iterator EndpointList::cbegin() const { return begin(); }

EndpointList::iterator EndpointList::end() const { return iterator(); }

EndpointList::const_iterator EndpointList::cend() const { return end(); }

Endpoint EndpointList::iterator::ReadEp(DescriptorIter* iter) {
  const usb_endpoint_info_descriptor_t* descriptor = iter->NextEndpoint();
  std::optional<const usb_ss_ep_comp_descriptor_info_t*> ss_companion = std::nullopt;
  std::optional<const usb_ss_isoch_ep_comp_descriptor_t*> ss_isoch_companion = std::nullopt;
  if (descriptor == nullptr) {
    return Endpoint(descriptor, ss_companion, ss_isoch_companion);
  }

  // SuperSpeed companion descriptors (0x30/0x31) may optionally follow in either order.
  for (int i = 0; i < 2; ++i) {
    const usb_descriptor_header_t* header = iter->Peek();
    if (!header) {
      break;
    }
    if (header->b_descriptor_type == fdescriptor::DescriptorType::kSsEpCompanion) {
      if (ss_companion.has_value()) {
        break;
      }
      const auto* comp = iter->NextSsEpComp();
      if (!comp) {
        break;
      }
      ss_companion = comp;
    } else if (header->b_descriptor_type == fdescriptor::DescriptorType::kSsIsochEpCompanion) {
      if (!usb_ep_is_isoch(descriptor) || ss_isoch_companion.has_value()) {
        break;
      }
      const auto* comp = iter->NextSsIsochEpComp();
      if (!comp) {
        break;
      }
      ss_isoch_companion = comp;
    } else {
      break;
    }
  }
  return Endpoint(descriptor, ss_companion, ss_isoch_companion);
}

Interface::Interface(const DescriptorIter& iter, const usb_interface_info_descriptor_t* descriptor,
                     const usb_interface_assoc_descriptor_t* association)
    : descriptor_(descriptor), iter_(iter) {
  if (descriptor && association && association->b_interface_count != 0) {
    uint8_t remaining = association->b_interface_count;
    if (descriptor->b_alternate_setting == 0) {
      remaining--;
    }
    assoc_.emplace(InterfaceAssociation{.assoc_desc = association, .interface_count = remaining});
  }
}

DescriptorList Interface::GetDescriptorList() const { return DescriptorList(iter_, descriptor_); }

EndpointList Interface::GetEndpointList() const { return EndpointList(iter_, descriptor_); }

size_t Interface::length(bool skip_alt) const {
  if (!descriptor_) {
    return 0;
  }
  DescriptorIter iter = iter_;
  const usb_interface_assoc_descriptor_t* assoc = nullptr;
  const usb_interface_info_descriptor_t* desc = iter.NextInterface(skip_alt, &assoc);
  const uint8_t* next = assoc  ? reinterpret_cast<const uint8_t*>(assoc)
                        : desc ? reinterpret_cast<const uint8_t*>(desc)
                               : iter_.end_ptr();
  return static_cast<size_t>(next - reinterpret_cast<const uint8_t*>(descriptor_));
}

void Interface::Next(bool skip_alt) {
  const usb_interface_assoc_descriptor_t* assoc = nullptr;
  descriptor_ = iter_.NextInterface(skip_alt, &assoc);
  if (!descriptor_) {
    assoc_.reset();
    return;
  }
  if (assoc) {
    if (assoc->b_interface_count == 0) {
      assoc_.reset();
    } else {
      assoc_.emplace(
          InterfaceAssociation{.assoc_desc = assoc, .interface_count = assoc->b_interface_count});
    }
  }
  if (descriptor_->b_alternate_setting == 0) {
    if (assoc_ && assoc_->interface_count == 0) {
      assoc_.reset();
    }
    if (assoc_) {
      assoc_->interface_count--;
    }
  }
}

UnownedInterfaceList::iterator UnownedInterfaceList::begin() const {
  if (iter_.descriptors().empty()) {
    return end();
  }
  DescriptorIter iter = iter_;
  const usb_interface_assoc_descriptor_t* assoc = nullptr;
  const usb_interface_info_descriptor_t* intf = iter.NextInterface(skip_alt_, &assoc);
  return iterator(iter, skip_alt_, intf, assoc);
}

UnownedInterfaceList::const_iterator UnownedInterfaceList::cbegin() const { return begin(); }

UnownedInterfaceList::iterator UnownedInterfaceList::end() const { return iterator(); }

UnownedInterfaceList::const_iterator UnownedInterfaceList::cend() const { return end(); }

zx::result<InterfaceList> InterfaceList::Create(
    fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> client, bool skip_alt) {
  if (!client.is_valid()) {
    return zx::error(ZX_ERR_BAD_HANDLE);
  }

  fidl::Result result = fidl::Call(client)->GetDescriptors();
  if (result.is_error()) {
    const fidl::ErrorsIn<fuchsia_hardware_usb::Usb::GetDescriptors>& err = result.error_value();
    const zx_status_t status =
        err.is_domain_error() ? err.domain_error() : err.framework_error().status();
    return zx::error(status == ZX_OK ? ZX_ERR_INTERNAL : status);
  }

  return zx::ok(InterfaceList(std::move(result->descriptors()), skip_alt));
}

}  // namespace usb_descriptors
