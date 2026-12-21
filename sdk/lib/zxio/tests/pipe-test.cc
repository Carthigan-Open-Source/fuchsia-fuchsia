// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.io/cpp/wire_types.h>
#include <lib/zx/socket.h>
#include <lib/zxio/bsdsocket.h>
#include <lib/zxio/cpp/inception.h>
#include <lib/zxio/cpp/transitional.h>
#include <lib/zxio/ops.h>
#include <lib/zxio/zxio.h>
#include <limits.h>
#include <sys/socket.h>
#include <zircon/rights.h>

#include <memory>
#include <vector>

#include <zxtest/zxtest.h>

namespace {

TEST(Pipe, Create) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(socket0.release(), &storage));
  zxio_t* io = &storage.io;

  zxio_node_attributes_t attr = {.has = {.object_type = true}};
  ASSERT_OK(zxio_attr_get(io, &attr));
  EXPECT_EQ(ZXIO_OBJECT_TYPE_PIPE, attr.object_type);
  ASSERT_STATUS(ZX_ERR_NOT_SUPPORTED, zxio_attr_set(io, &attr));

  zxio_destroy(io);
}

TEST(Pipe, CreateWithAllocator) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  auto zxio_allocator = [](zxio_object_type_t type, zxio_storage_t** out_storage,
                           void** out_context) {
    EXPECT_EQ(type, ZXIO_OBJECT_TYPE_PIPE);
    *out_storage = new zxio_storage_t;
    *out_context = *out_storage;
    return ZX_OK;
  };
  void* context = nullptr;
  ASSERT_OK(zxio_create_with_allocator(std::move(socket0), zxio_allocator, &context));
  std::unique_ptr<zxio_storage_t> storage(static_cast<zxio_storage_t*>(context));
  zxio_t* io = &storage->io;

  zxio_destroy(io);
}

TEST(Pipe, FlagsGetDefault) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(socket0.release(), &storage));
  zxio_t* io = &storage.io;

  // By default, socket supports IO (Read + Write).
  uint64_t raw_flags{};
  ASSERT_OK(zxio_flags_get(io, &raw_flags));
  fuchsia_io::wire::Flags flags{raw_flags};
  EXPECT_TRUE(flags & fuchsia_io::wire::Flags::kPermReadBytes);
  EXPECT_TRUE(flags & fuchsia_io::wire::Flags::kPermWriteBytes);
}

TEST(Pipe, FlagsGetReadOnly) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));
  zx::socket duplicate_readonly_socket;
  ASSERT_OK(socket0.duplicate(ZX_RIGHTS_BASIC | ZX_RIGHT_READ, &duplicate_readonly_socket));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(duplicate_readonly_socket.release(), &storage));
  zxio_t* io = &storage.io;

  uint64_t raw_flags{};
  ASSERT_OK(zxio_flags_get(io, &raw_flags));
  fuchsia_io::wire::Flags flags{raw_flags};
  EXPECT_TRUE(flags & fuchsia_io::wire::Flags::kPermReadBytes);
  EXPECT_FALSE(flags & fuchsia_io::wire::Flags::kPermWriteBytes);
}

TEST(Pipe, FlagsGetNoIO) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));
  zx::socket duplicate_socket;
  ASSERT_OK(socket0.duplicate(ZX_RIGHTS_BASIC, &duplicate_socket));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(duplicate_socket.release(), &storage));
  zxio_t* io = &storage.io;

  uint64_t raw_flags{};
  ASSERT_OK(zxio_flags_get(io, &raw_flags));
  fuchsia_io::wire::Flags flags{raw_flags};
  EXPECT_FALSE(flags & fuchsia_io::wire::Flags::kPermReadBytes);
  EXPECT_FALSE(flags & fuchsia_io::wire::Flags::kPermWriteBytes);
}

TEST(Pipe, FlagsSetWithValidInputFlags) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(socket0.release(), &storage));
  zxio_t* io = &storage.io;

  fuchsia_io::wire::Flags flags =
      fuchsia_io::wire::Flags::kPermReadBytes | fuchsia_io::wire::Flags::kPermWriteBytes;
  ASSERT_OK(zxio_flags_set(io, uint64_t{flags}));
}

TEST(Pipe, FlagsSetWithInvalidInputFlagsIsError) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));
  zx::socket duplicate_socket;
  ASSERT_OK(socket0.duplicate(ZX_RIGHTS_BASIC | ZX_RIGHT_WRITE, &duplicate_socket));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(duplicate_socket.release(), &storage));
  zxio_t* io = &storage.io;

  fuchsia_io::wire::Flags flags =
      fuchsia_io::wire::Flags::kPermReadBytes | fuchsia_io::wire::Flags::kPermWriteBytes;
  EXPECT_STATUS(zxio_flags_set(io, uint64_t{flags}), ZX_ERR_NOT_SUPPORTED);
}

TEST(Pipe, Basic) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(socket0.release(), &storage));
  zxio_t* io = &storage.io;

  const uint32_t data = 0x41424344;

  size_t actual = 0u;
  ASSERT_OK(socket1.write(0u, &data, sizeof(data), &actual));
  EXPECT_EQ(actual, sizeof(data));

  uint32_t buffer = 0u;
  ASSERT_OK(zxio_read(io, &buffer, sizeof(buffer), 0u, &actual));
  EXPECT_EQ(actual, sizeof(buffer));
  EXPECT_EQ(buffer, data);

  zxio_destroy(io);
}

TEST(Pipe, GetReadBufferAvailable) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(socket0.release(), &storage));
  zxio_t* io = &storage.io;

  size_t available = 0;
  ASSERT_OK(zxio_get_read_buffer_available(io, &available));
  EXPECT_EQ(0u, available);

  const uint32_t data = 0x41424344;

  size_t actual = 0u;
  ASSERT_OK(socket1.write(0u, &data, sizeof(data), &actual));
  EXPECT_EQ(actual, sizeof(data));

  ASSERT_OK(zxio_get_read_buffer_available(io, &available));
  EXPECT_EQ(sizeof(data), available);

  uint32_t buffer = 0u;
  ASSERT_OK(zxio_read(io, &buffer, sizeof(buffer), 0u, &actual));
  EXPECT_EQ(actual, sizeof(buffer));

  ASSERT_OK(zxio_get_read_buffer_available(io, &available));
  EXPECT_EQ(0u, available);

  zxio_destroy(io);
}

// Test that after shutting a pipe endpoint down for reading that reading from
// that endpoint and writing to the peer endpoint fail.
TEST(Pipe, ShutdownRead) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(socket0.release(), &storage));
  zxio_t* io = &storage.io;

  const uint32_t data = 0x41424344;

  // Write some data before shutting down reading on the peer. Should succeed.
  size_t actual = 0u;
  EXPECT_OK(socket1.write(0u, &data, sizeof(data), &actual));
  EXPECT_EQ(actual, 4u);
  actual = 0u;

  int16_t out_code;
  EXPECT_OK(zxio_shutdown(io, ZXIO_SHUTDOWN_OPTIONS_READ, &out_code));
  EXPECT_EQ(out_code, 0);

  // We shouldn't be able to write any more data into the peer.
  EXPECT_STATUS(socket1.write(0u, &data, sizeof(data), &actual), ZX_ERR_BAD_STATE);
  EXPECT_EQ(actual, 0u);
  actual = 0u;

  char buf[4] = {};
  // We should be able to read data written into the pipe before reading was
  // disabled.
  EXPECT_OK(zxio_read(io, buf, sizeof(buf), 0u, &actual));
  EXPECT_EQ(actual, 4u);
  actual = 0u;

  EXPECT_STATUS(zxio_read(io, buf, sizeof(buf), 0u, &actual), ZX_ERR_BAD_STATE);
  EXPECT_EQ(actual, 0u);
  actual = 0u;

  zxio_destroy(io);
}

// Test that after shutting a pipe endpoint down for writing that writing to
// that endpoint and reading from the peer endpoint fail.
TEST(Pipe, ShutdownWrite) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(socket0.release(), &storage));
  zxio_t* io = &storage.io;

  int16_t out_code;
  EXPECT_OK(zxio_shutdown(io, ZXIO_SHUTDOWN_OPTIONS_WRITE, &out_code));
  EXPECT_EQ(out_code, 0);

  size_t actual = 0u;

  char buf[4] = {};
  EXPECT_STATUS(socket1.read(0u, &buf, sizeof(buf), &actual), ZX_ERR_BAD_STATE);
  EXPECT_EQ(actual, 0u);
  actual = 0u;

  const uint32_t data = 0x41424344;

  EXPECT_STATUS(zxio_write(io, &data, sizeof(data), 0u, &actual), ZX_ERR_BAD_STATE);
  EXPECT_EQ(actual, 0u);

  zxio_destroy(io);
}

// Test that after shutting a pipe endpoint down for reading and writing that
// reading or writing to either endpoint fails.
TEST(Pipe, ShutdownReadWrite) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(socket0.release(), &storage));
  zxio_t* io = &storage.io;

  const uint32_t data = 0x41424344;

  // Write some data before shutting down the peer. Should succeed.
  size_t actual = 0u;
  EXPECT_OK(socket1.write(0u, &data, sizeof(data), &actual));
  EXPECT_EQ(actual, 4u);
  actual = 0u;

  int16_t out_code;
  EXPECT_OK(zxio_shutdown(io, ZXIO_SHUTDOWN_OPTIONS_READ | ZXIO_SHUTDOWN_OPTIONS_WRITE, &out_code));
  EXPECT_EQ(out_code, 0);

  char buf[4] = {};
  EXPECT_STATUS(socket1.read(0u, &buf, sizeof(buf), &actual), ZX_ERR_BAD_STATE);
  EXPECT_EQ(actual, 0u);
  actual = 0u;

  EXPECT_STATUS(socket1.write(0u, &data, sizeof(data), &actual), ZX_ERR_BAD_STATE);
  EXPECT_EQ(actual, 0u);
  actual = 0u;

  // We should be able to read data written into the pipe before reading was
  // disabled.
  EXPECT_OK(zxio_read(io, buf, sizeof(buf), 0u, &actual));
  EXPECT_EQ(actual, 4u);
  actual = 0u;

  EXPECT_STATUS(zxio_read(io, buf, sizeof(buf), 0u, &actual), ZX_ERR_BAD_STATE);
  EXPECT_EQ(actual, 0u);
  actual = 0u;

  EXPECT_STATUS(zxio_write(io, &data, sizeof(data), 0u, &actual), ZX_ERR_BAD_STATE);
  EXPECT_EQ(actual, 0u);

  zxio_destroy(io);
}

TEST(Pipe, SendRecvMsgEmptyIov) {
  zxio_ops_t ops = {
      .destroy = [](zxio_t*) {},
      .readv = [](zxio_t*, const zx_iovec_t* vector, size_t vector_count, zxio_flags_t,
                  size_t* out_actual) {
        EXPECT_NOT_NULL(vector);
        EXPECT_EQ(vector_count, 0u);
        *out_actual = 0;
        return ZX_OK;
      },
      .writev = [](zxio_t*, const zx_iovec_t* vector, size_t vector_count, zxio_flags_t,
                   size_t* out_actual) {
        EXPECT_NOT_NULL(vector);
        EXPECT_EQ(vector_count, 0u);
        *out_actual = 0;
        return ZX_OK;
      },
  };
  zxio_t io = {};
  zxio_init(&io, &ops);

  struct msghdr msg = {};
  size_t actual = 123;
  EXPECT_OK(zxio_sendmsg_inner(&io, &msg, 0, &actual));
  EXPECT_EQ(actual, 0u);

  actual = 123;
  EXPECT_OK(zxio_recvmsg_inner(&io, &msg, 0, &actual));
  EXPECT_EQ(actual, 0u);

  zxio_destroy(&io);
}

TEST(Pipe, SendRecvMsgScatterGather) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  zxio_storage_t storage0, storage1;
  ASSERT_OK(zxio_create(socket0.release(), &storage0));
  ASSERT_OK(zxio_create(socket1.release(), &storage1));
  zxio_t* io0 = &storage0.io;
  zxio_t* io1 = &storage1.io;

  // Test both inline (<= 16) and heap-allocated (up to IOV_MAX) iovec counts.
  for (int count : {2, IOV_MAX}) {
    std::vector<uint8_t> send_data(static_cast<size_t>(count));
    std::vector<iovec> send_iov(static_cast<size_t>(count));
    for (int i = 0; i < count; ++i) {
      send_data[i] = static_cast<uint8_t>(i & 0xff);
      send_iov[i] = {.iov_base = &send_data[i], .iov_len = 1};
    }

    struct msghdr send_msg = {
        .msg_iov = send_iov.data(),
        .msg_iovlen = count,
    };
    size_t actual = 0;
    int16_t out_code = -1;
    ASSERT_OK(zxio_sendmsg(io0, &send_msg, 0, &actual, &out_code));
    EXPECT_EQ(out_code, 0);
    EXPECT_EQ(actual, static_cast<size_t>(count));

    std::vector<uint8_t> recv_data(static_cast<size_t>(count), 0);
    std::vector<iovec> recv_iov(static_cast<size_t>(count));
    for (int i = 0; i < count; ++i) {
      recv_iov[i] = {.iov_base = &recv_data[i], .iov_len = 1};
    }

    struct msghdr recv_msg = {
        .msg_iov = recv_iov.data(),
        .msg_iovlen = count,
    };
    actual = 0;
    out_code = -1;
    ASSERT_OK(zxio_recvmsg(io1, &recv_msg, 0, &actual, &out_code));
    EXPECT_EQ(out_code, 0);
    EXPECT_EQ(actual, static_cast<size_t>(count));
    EXPECT_BYTES_EQ(send_data.data(), recv_data.data(), static_cast<size_t>(count));
  }

  zxio_destroy(io0);
  zxio_destroy(io1);
}

TEST(Pipe, SendRecvMsgInvalidIovLen) {
  zx::socket socket0, socket1;
  ASSERT_OK(zx::socket::create(0u, &socket0, &socket1));

  zxio_storage_t storage;
  ASSERT_OK(zxio_create(socket0.release(), &storage));
  zxio_t* io = &storage.io;

  for (int bad_len : {-1, IOV_MAX + 1}) {
    struct msghdr msg = {
        .msg_iovlen = bad_len,
    };
    size_t actual = 0;
    int16_t out_code = -1;
    EXPECT_STATUS(zxio_sendmsg(io, &msg, 0, &actual, &out_code), ZX_ERR_INVALID_ARGS);
    EXPECT_STATUS(zxio_recvmsg(io, &msg, 0, &actual, &out_code), ZX_ERR_INVALID_ARGS);
  }

  zxio_destroy(io);
}

}  // namespace
