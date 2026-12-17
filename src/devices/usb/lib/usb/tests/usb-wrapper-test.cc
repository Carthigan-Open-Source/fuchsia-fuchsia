// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fuchsia/hardware/usb/descriptor/c/banjo.h>

#include <cstring>
#include <span>
#include <type_traits>
#include <vector>

#include <usb/hid.h>
#include <usb/interface-list.h>
#include <usb/usb.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/testing/descriptor-builder/descriptor-builder.h"

namespace usb {
namespace fdescriptor = fuchsia_hardware_usb_descriptor;

struct usb_hid_descriptor_for_test_t {
  uint8_t bLength;
  uint8_t bDescriptorType;
  uint16_t bcdHID;
  uint8_t bCountryCode;
  uint8_t bNumDescriptors;
} __attribute__((packed));

// The interface configuration corresponding to a HighSpeed device having one alt-interface.
struct alt_hs_config {
  usb_interface_descriptor_t interface;
  usb_endpoint_descriptor_t ep1;
  usb_endpoint_descriptor_t ep2;
  usb_hid_descriptor_for_test_t hid_descriptor;
  usb_interface_descriptor_t alt_interface;
};

struct ss_isoch_config {
  usb_interface_descriptor_t interface;
  usb_endpoint_descriptor_t ep;
  usb_ss_ep_comp_descriptor_t ss_comp;
  usb_ss_isoch_ep_comp_descriptor_t ss_isoch_comp;
};

struct malformed_ss_isoch_config {
  usb_interface_descriptor_t interface;
  usb_endpoint_descriptor_t ep;
  usb_ss_isoch_ep_comp_descriptor_t ss_isoch_comp;
  usb_ss_ep_comp_descriptor_t ss_comp;
};

// The interface configuration corresponding to a SuperSpeed device having one alt-interface.
struct alt_ss_config {
  usb_interface_descriptor_t interface;
  usb_endpoint_descriptor_t ep1;
  usb_ss_ep_comp_descriptor_t ss_companion1;
  usb_endpoint_descriptor_t ep2;
  usb_ss_ep_comp_descriptor_t ss_companion2;
  usb_interface_descriptor_t alt_interface;
};

// The interface configuration corresponding to a device with one interface association made up of
// two interfaces (each with one alt-interface) and an interface not in the interface association.
struct assoc_config {
  usb_interface_assoc_descriptor_t association;
  usb_interface_descriptor_t interface1;
  usb_endpoint_descriptor_t ep1;
  usb_endpoint_descriptor_t ep2;
  usb_hid_descriptor_for_test_t hid_descriptor;
  usb_interface_descriptor_t alt_interface1;
  usb_interface_descriptor_t interface2;
  usb_endpoint_descriptor_t ep3;
  usb_interface_descriptor_t alt_interface2;
  usb_interface_descriptor_t interface3;
};

static void EXPECT_INTERFACE_EQ(usb_interface_descriptor_t a, usb_interface_descriptor_t b) {
  EXPECT_BYTES_EQ(&a, &b, sizeof(a));
}

static void EXPECT_INTERFACE_ASSOCIATION_EQ(usb_interface_assoc_descriptor_t a,
                                            usb_interface_assoc_descriptor_t b) {
  EXPECT_BYTES_EQ(&a, &b, sizeof(a));
}

static void EXPECT_ENDPOINT_EQ(const usb_endpoint_descriptor_t a,
                               const usb_endpoint_descriptor_t b) {
  EXPECT_BYTES_EQ(&a, &b, sizeof(a));
}

static void EXPECT_SS_EP_COMP_EQ(const usb_ss_ep_comp_descriptor_t a,
                                 const usb_ss_ep_comp_descriptor_t b) {
  EXPECT_BYTES_EQ(&a, &b, sizeof(a));
}

static void EXPECT_SS_ISOCH_EP_COMP_EQ(const usb_ss_isoch_ep_comp_descriptor_t a,
                                       const usb_ss_isoch_ep_comp_descriptor_t b) {
  EXPECT_BYTES_EQ(&a, &b, sizeof(a));
}

static void EXPECT_DESCRIPTOR_EQ(const usb_descriptor_header_t* a,
                                 const usb_descriptor_header_t* b) {
  ASSERT_NOT_NULL(a);
  ASSERT_NOT_NULL(b);
  EXPECT_BYTES_EQ(a, b, sizeof(*a));
}

// WrapperTest is templated on the descriptor data used for the test, WrapperTest<&kDescriptors>
// will set up a test fixture with a USB protocol client that implements GetDescriptors and
// GetDescriptorsLength for the provided kDescriptors.
template <auto* descriptors>
class WrapperTest : public zxtest::Test {
 protected:
  void SetUp() {
    usb_protocol_t proto{&ops_, this};
    ops_.get_descriptors_length = UsbGetDescriptorsLength;
    ops_.get_descriptors = UsbGetDescriptors;
    usb_ = ddk::UsbProtocolClient(&proto);
  }

  static void UsbGetDescriptors(void* ctx, uint8_t* out_descs_buffer, size_t descs_size,
                                size_t* out_descs_actual) {
    memcpy(out_descs_buffer, descriptors, descs_size);
    *out_descs_actual = descs_size;
  }

  static size_t UsbGetDescriptorsLength(void* ctx) { return sizeof(*descriptors); }

  usb_protocol_ops_t ops_{};
  ddk::UsbProtocolClient usb_;
};

constexpr alt_hs_config kTestHSInterface = {
    .interface = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ep2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 2,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .hid_descriptor = {
        .bLength = sizeof(usb_hid_descriptor_for_test_t),
        .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kHid),
        .bcdHID = 0,
        .bCountryCode = 0,
        .bNumDescriptors = 0,
    },
    .alt_interface = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 1,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
};

// Taken from a real UMS-class device.
constexpr alt_ss_config kTestSSInterface = {
    .interface = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ss_companion1 = {
        .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
        .b_max_burst = 3,
        .bm_attributes = 0,
        .w_bytes_per_interval = 0,
    },
    .ep2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 2,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ss_companion2 = {
        .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
        .b_max_burst = 3,
        .bm_attributes = 0,
        .w_bytes_per_interval = 0,
    },
    .alt_interface = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 1,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
};

constexpr ss_isoch_config kTestSSIsochInterface = {
    .interface = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 1,
        .b_interface_class = 0,
        .b_interface_sub_class = 0,
        .b_interface_protocol = 0,
        .i_interface = 0,
    },
    .ep = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = 0x01,  // Isochronous
        .w_max_packet_size = 1024,
        .b_interval = 1,
    },
    .ss_comp = {
        .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
        .b_max_burst = 3,
        .bm_attributes = 0,
        .w_bytes_per_interval = 1024,
    },
    .ss_isoch_comp = {
        .b_length = sizeof(usb_ss_isoch_ep_comp_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsIsochEpCompanion),
        .w_reserved = 0,
        .dw_bytes_per_interval = 3072,
    },
};

constexpr malformed_ss_isoch_config kTestMalformedSSIsochInterface = {
    .interface = kTestSSIsochInterface.interface,
    .ep = kTestSSIsochInterface.ep,
    .ss_isoch_comp = kTestSSIsochInterface.ss_isoch_comp,
    .ss_comp = kTestSSIsochInterface.ss_comp,
};

// HighSpeedWrapperTest tests an InterfaceList's ability to process interface descriptors
// corresponding to a HighSpeed device structure (i.e. no SS-COMPANION descriptors).
using HighSpeedWrapperTest = WrapperTest<&kTestHSInterface>;

TEST_F(HighSpeedWrapperTest, TestInterfaceRangeIterationSkippingAlt) {
  // This tests that for(x : y) syntax produces the correct interface descriptors.
  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  int count = 0;
  const auto interface = ilist->begin();
  EXPECT_INTERFACE_EQ(kTestHSInterface.interface, *interface->descriptor());
  for (auto& interface : *ilist) {
    EXPECT_TRUE(count++ < 1);
    EXPECT_INTERFACE_EQ(kTestHSInterface.interface, *interface.descriptor());
  };
  EXPECT_EQ(count, 1);
}

TEST_F(HighSpeedWrapperTest, TestInterfaceRangeIterationNotSkippingAlt) {
  // This tests that for(x : y) syntax produces the correct interface descriptors.
  const usb_interface_descriptor_t wants[2] = {
      kTestHSInterface.interface,
      kTestHSInterface.alt_interface,
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, false, &ilist));

  size_t count = 0;
  for (auto& interface : *ilist) {
    ASSERT_LT(count, std::size(wants));
    EXPECT_INTERFACE_EQ(wants[count++], *interface.descriptor());
  }
  EXPECT_EQ(count, std::size(wants));
}

TEST_F(HighSpeedWrapperTest, TestEndpointRangeIteration) {
  // This tests that for(x : y) syntax produces the correct endpoint descriptors.
  const usb_endpoint_descriptor_t wants[2] = {
      kTestHSInterface.ep1,
      kTestHSInterface.ep2,
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  size_t count = 0;
  for (auto& interface : *ilist) {
    for (auto ep : interface.GetEndpointList()) {
      ASSERT_LT(count, std::size(wants));
      EXPECT_ENDPOINT_EQ(wants[count++], *ep.descriptor());
      EXPECT_FALSE(ep.has_companion());
    }
  }
  EXPECT_EQ(count, std::size(wants));
}

TEST_F(HighSpeedWrapperTest, TestInterfaceAccessOps) {
  // This tests the various Interface access ops of a InterfaceList::iterator.
  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  auto itr = ilist->begin();
  int count = 0;
  do {
    EXPECT_TRUE(count++ < 1);
    auto& want = kTestHSInterface.interface;

    // operator->()
    const usb_interface_descriptor_t* ptr = itr->descriptor();
    EXPECT_INTERFACE_EQ(want, *ptr);

    // operator*()
    ptr = (*itr).descriptor();
    EXPECT_INTERFACE_EQ(want, *ptr);

    // .get()
    ptr = itr.get()->descriptor();
    EXPECT_INTERFACE_EQ(want, *ptr);
  } while (++itr != ilist->end());
  EXPECT_EQ(count, 1);
}

TEST_F(HighSpeedWrapperTest, TestEndpointAccessOps) {
  // This tests the various endpoint descriptor ops of an Interface::iterator.
  const usb_endpoint_descriptor_t wants[2] = {
      kTestHSInterface.ep1,
      kTestHSInterface.ep2,
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  size_t count = 0;
  for (auto& interface : *ilist) {
    auto ep_itr = interface.GetEndpointList().begin();
    do {
      ASSERT_LT(count, std::size(wants));
      auto& want = wants[count++];

      // operator->()
      EXPECT_ENDPOINT_EQ(want, *ep_itr->descriptor());

      // operator*()
      EXPECT_ENDPOINT_EQ(want, *(*ep_itr).descriptor());
    } while (++ep_itr != interface.GetEndpointList().end());
  }
  EXPECT_EQ(count, std::size(wants));
}

TEST_F(HighSpeedWrapperTest, TestInterfaceIterationSkippingAlt) {
  // This tests that the iterator syntax produces the correct interface descriptors.
  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  auto itr = ilist->begin();
  int count = 0;
  do {
    EXPECT_TRUE(count++ < 1);
    EXPECT_INTERFACE_EQ(kTestHSInterface.interface, *itr->descriptor());
  } while (++itr != ilist->end());
  EXPECT_EQ(count, 1);
}

TEST_F(HighSpeedWrapperTest, TestInterfaceIterationNotSkippingAlt) {
  // This tests that the iterator syntax produces the correct interface descriptors.
  const usb_interface_descriptor_t wants[2] = {
      kTestHSInterface.interface,
      kTestHSInterface.alt_interface,
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, false, &ilist));

  auto itr = ilist->begin();
  size_t count = 0;
  do {
    ASSERT_LT(count, std::size(wants));
    EXPECT_INTERFACE_EQ(wants[count++], *itr->descriptor());
  } while (++itr != ilist->end());
  EXPECT_EQ(count, std::size(wants));
}

TEST_F(HighSpeedWrapperTest, TestEndpointIteration) {
  // This tests that the iterator syntax produces the correct endpoint descriptors.
  const usb_endpoint_descriptor_t wants[2] = {
      kTestHSInterface.ep1,
      kTestHSInterface.ep2,
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  size_t count = 0;
  for (auto& interface : *ilist) {
    auto ep_itr = interface.GetEndpointList().begin();
    do {
      ASSERT_LT(count, std::size(wants));
      EXPECT_ENDPOINT_EQ(wants[count++], *ep_itr->descriptor());
      EXPECT_FALSE(ep_itr->has_companion());
    } while (++ep_itr != interface.GetEndpointList().end());
  }
  EXPECT_EQ(count, std::size(wants));
}

TEST_F(HighSpeedWrapperTest, TestInterfaceConstIterationSkippingAlt) {
  // This tests that the const_iterator syntax produces the correct interface descriptors.
  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  auto itr = ilist->cbegin();
  int count = 0;
  do {
    EXPECT_TRUE(count++ < 1);
    EXPECT_INTERFACE_EQ(kTestHSInterface.interface, *itr->descriptor());
  } while (++itr != ilist->cend());
  EXPECT_EQ(count, 1);
}

TEST_F(HighSpeedWrapperTest, TestInterfaceConstIterationNotSkippingAlt) {
  // This tests that the const_iterator syntax produces the correct interface descriptors.
  const usb_interface_descriptor_t wants[2] = {
      kTestHSInterface.interface,
      kTestHSInterface.alt_interface,
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, false, &ilist));

  auto itr = ilist->cbegin();
  size_t count = 0;
  do {
    ASSERT_LT(count, std::size(wants));
    EXPECT_INTERFACE_EQ(wants[count++], *itr->descriptor());
  } while (++itr != ilist->cend());
  EXPECT_EQ(count, std::size(wants));
}

TEST_F(HighSpeedWrapperTest, TestEndpointConstIteration) {
  // This tests that the const_iterator syntax produces the correct endpoint descriptors.
  const usb_endpoint_descriptor_t wants[2] = {
      kTestHSInterface.ep1,
      kTestHSInterface.ep2,
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  size_t count = 0;
  for (auto& interface : *ilist) {
    auto ep_itr = interface.GetEndpointList().cbegin();
    do {
      ASSERT_LT(count, std::size(wants));
      EXPECT_ENDPOINT_EQ(wants[count++], *ep_itr->descriptor());
      EXPECT_FALSE(ep_itr->has_companion());
    } while (++ep_itr != interface.GetEndpointList().cend());
  }
  EXPECT_EQ(count, std::size(wants));
}

TEST_F(HighSpeedWrapperTest, TestDescriptorRangeIterationSkippingAlt) {
  // This tests that for(x : y) syntax produces the correct descriptors.
  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  for (auto& interface : *ilist) {
    auto descriptor_list_itr = interface.GetDescriptorList().cbegin();
    EXPECT_DESCRIPTOR_EQ(reinterpret_cast<const usb_descriptor_header_t*>(&kTestHSInterface.ep1),
                         descriptor_list_itr.header());
    ++descriptor_list_itr;
    EXPECT_DESCRIPTOR_EQ(reinterpret_cast<const usb_descriptor_header_t*>(&kTestHSInterface.ep2),
                         descriptor_list_itr.header());
    ++descriptor_list_itr;
    EXPECT_DESCRIPTOR_EQ(
        reinterpret_cast<const usb_descriptor_header_t*>(&kTestHSInterface.hid_descriptor),
        descriptor_list_itr.header());
    ++descriptor_list_itr;
    EXPECT_EQ(descriptor_list_itr, interface.GetDescriptorList().cend());
  }
}

// SuperSpeedWrapperTest tests an InterfaceList's ability to process interface descriptors
// corresponding to a SuperSpeed device structure.
using SuperSpeedWrapperTest = WrapperTest<&kTestSSInterface>;

TEST_F(SuperSpeedWrapperTest, TestEndpointRangeIteration) {
  // This tests that for(x : y) syntax produces the correct endpoint descriptors.
  const Endpoint wants[2] = {
      Endpoint(&kTestSSInterface.ep1, &kTestSSInterface.ss_companion1),
      Endpoint(&kTestSSInterface.ep2, &kTestSSInterface.ss_companion2),
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  size_t count = 0;
  for (auto& interface : *ilist) {
    auto ep = interface.GetEndpointList().cbegin();
    do {
      ASSERT_LT(count, std::size(wants));
      EXPECT_ENDPOINT_EQ(*wants[count].descriptor(), *ep->descriptor());
      ASSERT_TRUE(ep->has_companion());
      EXPECT_FALSE(ep->ss_isoch_companion().has_value());
      EXPECT_SS_EP_COMP_EQ(*wants[count++].ss_companion().value(), *ep->ss_companion().value());
    } while (++ep != interface.GetEndpointList().cend());
  }
  EXPECT_EQ(count, std::size(wants));
}

TEST_F(SuperSpeedWrapperTest, TestEndpointIteration) {
  // This tests that the iterator syntax produces the correct endpoint descriptors.
  const Endpoint wants[2] = {
      Endpoint(&kTestSSInterface.ep1, &kTestSSInterface.ss_companion1),
      Endpoint(&kTestSSInterface.ep2, &kTestSSInterface.ss_companion2),
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  size_t count = 0;
  for (auto& interface : *ilist) {
    auto ep_itr = interface.GetEndpointList().cbegin();
    do {
      ASSERT_LT(count, std::size(wants));
      EXPECT_ENDPOINT_EQ(*wants[count].descriptor(), *ep_itr->descriptor());
      ASSERT_TRUE(ep_itr->has_companion());
      EXPECT_FALSE(ep_itr->ss_isoch_companion().has_value());
      EXPECT_SS_EP_COMP_EQ(*wants[count++].ss_companion().value(), *ep_itr->ss_companion().value());
    } while (++ep_itr != interface.GetEndpointList().cend());
  }
  EXPECT_EQ(count, std::size(wants));
}

TEST_F(SuperSpeedWrapperTest, TestEndpointConstIteration) {
  // This tests that the const_iterator syntax produces the correct endpoint descriptors.
  const Endpoint wants[2] = {
      Endpoint(&kTestSSInterface.ep1, &kTestSSInterface.ss_companion1),
      Endpoint(&kTestSSInterface.ep2, &kTestSSInterface.ss_companion2),
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  size_t count = 0;
  for (auto& interface : *ilist) {
    auto ep_itr = interface.GetEndpointList().cbegin();
    do {
      ASSERT_LT(count, std::size(wants));
      EXPECT_ENDPOINT_EQ(*wants[count].descriptor(), *ep_itr->descriptor());
      ASSERT_TRUE(ep_itr->has_companion());
      EXPECT_FALSE(ep_itr->ss_isoch_companion().has_value());
      EXPECT_SS_EP_COMP_EQ(*wants[count++].ss_companion().value(), *ep_itr->ss_companion().value());
    } while (++ep_itr != interface.GetEndpointList().end());
  }
  EXPECT_EQ(count, std::size(wants));
}

using SuperSpeedIsochWrapperTest = WrapperTest<&kTestSSIsochInterface>;

TEST_F(SuperSpeedIsochWrapperTest, TestSsIsochCompanionCapture) {
  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));
  for (auto& interface : *ilist) {
    for (auto& ep : interface.GetEndpointList()) {
      ASSERT_TRUE(ep.has_companion());
      ASSERT_TRUE(ep.ss_isoch_companion().has_value());
      EXPECT_SS_ISOCH_EP_COMP_EQ(kTestSSIsochInterface.ss_isoch_comp,
                                 *ep.ss_isoch_companion().value());
    }
  }
}

using MalformedSsIsochWrapperTest = WrapperTest<&kTestMalformedSSIsochInterface>;

TEST_F(MalformedSsIsochWrapperTest, TestReadEpMalformedSsCompanionOrder) {
  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));
  for (auto& interface : *ilist) {
    for (auto& ep : interface.GetEndpointList()) {
      ASSERT_TRUE(ep.has_companion());
      ASSERT_TRUE(ep.ss_companion().has_value());
      EXPECT_SS_EP_COMP_EQ(kTestMalformedSSIsochInterface.ss_comp, *ep.ss_companion().value());
      ASSERT_TRUE(ep.ss_isoch_companion().has_value());
      EXPECT_SS_ISOCH_EP_COMP_EQ(kTestMalformedSSIsochInterface.ss_isoch_comp,
                                 *ep.ss_isoch_companion().value());
    }
  }
}

constexpr usb_endpoint_descriptor_t kInvalidEnpdoint = {
    .b_length = sizeof(usb_endpoint_descriptor_t),
    .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
};

constexpr alt_hs_config kTestInvalidInterface = []() -> alt_hs_config {
  auto config = kTestHSInterface;
  config.ep1 = kInvalidEnpdoint;
  return config;
}();

// InvalidDataWrapperTest tests that the iterator syntax produces the correct endpoint descriptors
// despite invalid data, i.e. a zeroed out endpoint. This tests for a regression where iterator
// equality assumed that endpoint addresses were unique and nonzero, which may not be the case for
// test data.
using InvalidDataWrapperTest = WrapperTest<&kTestInvalidInterface>;

TEST_F(InvalidDataWrapperTest, TestEndpointIterationInvalidData) {
  const usb_endpoint_descriptor_t wants[2] = {
      kInvalidEnpdoint,
      kTestHSInterface.ep2,
  };

  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  size_t count = 0;
  for (auto& interface : *ilist) {
    auto ep_itr = interface.GetEndpointList().begin();
    do {
      ASSERT_LT(count, std::size(wants));
      EXPECT_ENDPOINT_EQ(wants[count++], *ep_itr->descriptor());
      EXPECT_FALSE(ep_itr->has_companion());
    } while (++ep_itr != interface.GetEndpointList().end());
  }
  EXPECT_EQ(count, std::size(wants));
}

constexpr uint8_t kBinaryArrayDescriptor[] = {9, 4, 1,  0,   1, 3, 0, 0,   0, 9, 33, 16, 1,
                                              0, 1, 34, 106, 0, 7, 5, 130, 3, 8, 0,  48};

// BinaryHidDescriptorTest tests an InterfaceList's ability to process interface descriptors
// created from binary data. In this case, a USB keyboard descriptor containing an interface, HID
// descriptor, and endpoint.
using BinaryHidDescriptorTest = WrapperTest<&kBinaryArrayDescriptor>;

TEST_F(BinaryHidDescriptorTest, TestBinaryHidDescriptor) {
  // This tests that for(x : y) syntax produces the correct descriptors.
  std::optional<InterfaceList> ilist;
  ASSERT_OK(InterfaceList::Create(usb_, true, &ilist));

  const usb_hid_descriptor_t* hid_desc = nullptr;
  const usb_endpoint_descriptor_t* endpoint_desc = nullptr;
  size_t count = 0;
  for (auto interface : *ilist) {
    ASSERT_LT(count, 1);
    count++;

    for (auto& descriptor : interface.GetDescriptorList()) {
      EXPECT_TRUE(descriptor.b_descriptor_type ==
                      fidl::ToUnderlying(fdescriptor::DescriptorType::kHid) ||
                  descriptor.b_descriptor_type ==
                      fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint));

      if (descriptor.b_descriptor_type == fidl::ToUnderlying(fdescriptor::DescriptorType::kHid)) {
        hid_desc = reinterpret_cast<const usb_hid_descriptor_t*>(&descriptor);
      } else if (descriptor.b_descriptor_type ==
                 fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint)) {
        endpoint_desc = reinterpret_cast<const usb_endpoint_descriptor_t*>(&descriptor);
        EXPECT_EQ(usb_ep_direction(endpoint_desc), fdescriptor::EndpointDirection::kIn);
        EXPECT_EQ(usb_ep_type(endpoint_desc), fdescriptor::EndpointType::kInterrupt);
      }
    }
  }
  EXPECT_EQ(count, 1);
  EXPECT_NOT_NULL(hid_desc);
  EXPECT_NOT_NULL(endpoint_desc);
}

constexpr assoc_config kTestInterfaceAssociation = {
    .association = {
        .b_length = sizeof(usb_interface_assoc_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        .b_first_interface = 0,
        .b_interface_count = 2,
        .b_function_class = 1,
        .b_function_sub_class = 1,
        .b_function_protocol = 1,
        .i_function = 1,
    },
    .interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ep2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 2,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .hid_descriptor = {
        .bLength = sizeof(usb_hid_descriptor_for_test_t),
        .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kHid),
        .bcdHID = 0,
        .bCountryCode = 0,
        .bNumDescriptors = 0,
    },
    .alt_interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 1,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 0,
        .b_num_endpoints = 1,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep3 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .alt_interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 2,
        .b_alternate_setting = 1,
        .b_num_endpoints = 0,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .interface3 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 2,
        .b_alternate_setting = 0,
        .b_num_endpoints = 0,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
};

// InterfaceAssociationListTest tests an InterfaceAssociation's ability to process descriptors.
using InterfaceAssociationTest = WrapperTest<&kTestInterfaceAssociation>;

struct expected_interface_values_t {
  const usb_interface_descriptor_t& interface;
  size_t length;
  const usb_interface_assoc_descriptor_t* association;
};

void VerifyInterface(const Interface& interface, const expected_interface_values_t& expected,
                     bool skip_alt) {
  ASSERT_NOT_NULL(interface.descriptor());
  EXPECT_EQ(interface.length(skip_alt), expected.length);
  EXPECT_INTERFACE_EQ(*interface.descriptor(), expected.interface);

  ASSERT_EQ(interface.association() != nullptr, expected.association != nullptr);
  if (interface.association()) {
    EXPECT_INTERFACE_ASSOCIATION_EQ(*interface.association(), *expected.association);
  }
}

TEST_F(InterfaceAssociationTest, TestUnownedInterfaceListSkipAlt) {
  auto length = usb_.GetDescriptorsLength();
  std::vector<uint8_t> descriptor(length);
  size_t actual;
  usb_.GetDescriptors(descriptor.data(), length, &actual);
  EXPECT_EQ(actual, length);
  EXPECT_BYTES_EQ(descriptor.data(), &kTestInterfaceAssociation, length);

  const expected_interface_values_t expected[] = {
      expected_interface_values_t{
          .interface = kTestInterfaceAssociation.interface1,
          .length = reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.interface2) -
                    reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.interface1),
          .association = &kTestInterfaceAssociation.association,
      },
      expected_interface_values_t{
          .interface = kTestInterfaceAssociation.interface2,
          .length = reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.interface3) -
                    reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.interface2),
          .association = &kTestInterfaceAssociation.association,
      },
      expected_interface_values_t{
          .interface = kTestInterfaceAssociation.interface3,
          .length = sizeof(kTestInterfaceAssociation.interface3),
          .association = nullptr,
      },
  };
  UnownedInterfaceList ilist(descriptor.data(), length, true);
  uint32_t i = 0;
  for (const auto& interface : ilist) {
    VerifyInterface(interface, expected[i], true);
    i++;
  }
}

TEST_F(InterfaceAssociationTest, TestUnownedInterfaceList) {
  auto length = usb_.GetDescriptorsLength();
  std::vector<uint8_t> descriptor(length);
  size_t actual;
  usb_.GetDescriptors(descriptor.data(), length, &actual);
  EXPECT_EQ(actual, length);
  EXPECT_BYTES_EQ(descriptor.data(), &kTestInterfaceAssociation, length);

  const expected_interface_values_t expected[] = {
      expected_interface_values_t{
          .interface = kTestInterfaceAssociation.interface1,
          .length = reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.alt_interface1) -
                    reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.interface1),
          .association = &kTestInterfaceAssociation.association,
      },
      expected_interface_values_t{
          .interface = kTestInterfaceAssociation.alt_interface1,
          .length = reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.interface2) -
                    reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.alt_interface1),
          .association = &kTestInterfaceAssociation.association,
      },
      expected_interface_values_t{
          .interface = kTestInterfaceAssociation.interface2,
          .length = reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.alt_interface2) -
                    reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.interface2),
          .association = &kTestInterfaceAssociation.association,
      },
      expected_interface_values_t{
          .interface = kTestInterfaceAssociation.alt_interface2,
          .length = reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.interface3) -
                    reinterpret_cast<uintptr_t>(&kTestInterfaceAssociation.alt_interface2),
          .association = &kTestInterfaceAssociation.association,
      },
      expected_interface_values_t{
          .interface = kTestInterfaceAssociation.interface3,
          .length = sizeof(kTestInterfaceAssociation.interface3),
          .association = nullptr,
      },
  };
  UnownedInterfaceList ilist(descriptor.data(), length, false);
  uint32_t i = 0;
  for (const auto& interface : ilist) {
    VerifyInterface(interface, expected[i], false);
    i++;
  }
}

TEST(UsbWrapperTest, TestTruncatedSsCompanionDescriptors) {
  for (uint8_t len = 0; len <= 2; len++) {
    EndpointBuilder ep_builder(0, fdescriptor::EndpointType::kIsochronous, 1,
                               fdescriptor::EndpointDirection::kIn);
    usb_ss_ep_comp_descriptor_t trunc_comp = {
        .b_length = len,
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
    };
    usb_ss_isoch_ep_comp_descriptor_t trunc_isoch = {
        .b_length = len,
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsIsochEpCompanion),
    };
    ep_builder.AddSsCompanion(&trunc_comp, sizeof(trunc_comp));
    ep_builder.AddSsIsochCompanion(&trunc_isoch, sizeof(trunc_isoch));

    InterfaceBuilder intf_builder(0);
    intf_builder.AddEndpoint(ep_builder);
    auto intf_data = intf_builder.Generate();

    UnownedInterfaceList ilist(intf_data.data(), intf_data.size(), true);
    for (auto& interface : ilist) {
      for (auto& ep : interface.GetEndpointList()) {
        EXPECT_FALSE(ep.has_companion());
        EXPECT_FALSE(ep.ss_companion().has_value());
        EXPECT_FALSE(ep.ss_isoch_companion().has_value());
      }
    }
  }
}

TEST(UsbWrapperTest, TestNonIsochEndpointDoesNotAttachSsIsochCompanion) {
  EndpointBuilder ep_builder(0, fdescriptor::EndpointType::kBulk, 1,
                             fdescriptor::EndpointDirection::kIn);
  usb_ss_ep_comp_descriptor_t ss_comp = {
      .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
      .b_max_burst = 0,
      .bm_attributes = 0,
      .w_bytes_per_interval = 0,
  };
  usb_ss_isoch_ep_comp_descriptor_t ss_isoch = {
      .b_length = sizeof(usb_ss_isoch_ep_comp_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsIsochEpCompanion),
      .w_reserved = 0,
      .dw_bytes_per_interval = 0,
  };
  ep_builder.AddSsCompanion(&ss_comp, sizeof(ss_comp));
  ep_builder.AddSsIsochCompanion(&ss_isoch, sizeof(ss_isoch));

  InterfaceBuilder intf_builder(0);
  intf_builder.AddEndpoint(ep_builder);
  auto intf_data = intf_builder.Generate();

  UnownedInterfaceList ilist(intf_data.data(), intf_data.size(), true);
  for (auto& interface : ilist) {
    for (auto& ep : interface.GetEndpointList()) {
      EXPECT_TRUE(ep.has_companion());
      EXPECT_TRUE(ep.ss_companion().has_value());
      EXPECT_FALSE(ep.ss_isoch_companion().has_value());
    }
  }
}

TEST(UsbWrapperTest, CoexistsWithDescriptorsInterfaceList) {
  static_assert(!std::is_same_v<usb::InterfaceList, usb_descriptors::InterfaceList>);
  static_assert(!std::is_same_v<usb::UnownedInterfaceList, usb_descriptors::UnownedInterfaceList>);

  std::vector<uint8_t> buffer(sizeof(kTestInterfaceAssociation));
  memcpy(buffer.data(), &kTestInterfaceAssociation, sizeof(kTestInterfaceAssociation));

  for (bool skip_alt : {true, false}) {
    usb::UnownedInterfaceList legacy_list(buffer.data(), buffer.size(), skip_alt);
    usb_descriptors::UnownedInterfaceList fidl_list(std::span<const uint8_t>(buffer), skip_alt);

    auto legacy_it = legacy_list.begin();
    auto fidl_it = fidl_list.begin();
    size_t iface_count = 0;

    while (legacy_it != legacy_list.end() && fidl_it != fidl_list.end()) {
      iface_count++;
      static_assert(sizeof(*legacy_it->descriptor()) == sizeof(*fidl_it->descriptor()));
      EXPECT_EQ(reinterpret_cast<const void*>(legacy_it->descriptor()),
                reinterpret_cast<const void*>(fidl_it->descriptor()));
      EXPECT_BYTES_EQ(legacy_it->descriptor(), fidl_it->descriptor(),
                      sizeof(*fidl_it->descriptor()));
      EXPECT_EQ(legacy_it->length(skip_alt), fidl_it->length(skip_alt));
      EXPECT_EQ(reinterpret_cast<const void*>(legacy_it->association()),
                reinterpret_cast<const void*>(fidl_it->association()));

      auto legacy_ep = legacy_it->GetEndpointList().begin();
      auto fidl_ep = fidl_it->GetEndpointList().begin();
      while (legacy_ep != legacy_it->GetEndpointList().end() &&
             fidl_ep != fidl_it->GetEndpointList().end()) {
        EXPECT_EQ(reinterpret_cast<const void*>(legacy_ep->descriptor()),
                  reinterpret_cast<const void*>(fidl_ep->descriptor()));
        EXPECT_EQ(legacy_ep->has_companion(), fidl_ep->has_companion());
        ++legacy_ep;
        ++fidl_ep;
      }
      EXPECT_EQ(legacy_ep, legacy_it->GetEndpointList().end());
      EXPECT_EQ(fidl_ep, fidl_it->GetEndpointList().end());

      auto legacy_desc = legacy_it->GetDescriptorList().begin();
      auto fidl_desc = fidl_it->GetDescriptorList().begin();
      while (legacy_desc != legacy_it->GetDescriptorList().end() &&
             fidl_desc != fidl_it->GetDescriptorList().end()) {
        EXPECT_EQ(legacy_desc.header(), fidl_desc.header());
        ++legacy_desc;
        ++fidl_desc;
      }
      EXPECT_EQ(legacy_desc, legacy_it->GetDescriptorList().end());
      EXPECT_EQ(fidl_desc, fidl_it->GetDescriptorList().end());

      ++legacy_it;
      ++fidl_it;
    }

    EXPECT_EQ(legacy_it, legacy_list.end());
    EXPECT_EQ(fidl_it, fidl_list.end());
    EXPECT_EQ(iface_count, skip_alt ? 3u : 5u);
  }
}

}  // namespace usb

int main(int argc, char* argv[]) { return RUN_ALL_TESTS(argc, argv); }
