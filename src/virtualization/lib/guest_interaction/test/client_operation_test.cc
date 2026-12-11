// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.virtualization.guest.interaction/cpp/fidl.h>
#include <lib/fit/defer.h>
#include <lib/syslog/cpp/macros.h>
#include <unistd.h>

#include <optional>
#include <thread>

#include <gtest/gtest.h>

#include "src/lib/testing/predicates/status.h"
#include "src/virtualization/lib/guest_interaction/client/client_operation_state.h"
#include "src/virtualization/lib/guest_interaction/test/operation_test_lib.h"

#include <grpc++/grpc++.h>

// Client Get State Machine Test Cases
//
// 1. Client requests a file that does not exist on the server.
// 2. Client requests a file that is sent unfragmented.
// 3. Client requests a file that is sent as multiple fragments.
// 4. Client fails to open the copy of the file.
// 5. Client fails to write to the copy of the file.
// 6. Server immediately hangs up on client at start of transfer.
// 7. Server finishes the transfer with a non-OK gRPC status.

TEST_F(AsyncEndToEndTest, GetMissingFile) {
  // Create a service that can accept incoming Get requests.
  GetRequest incoming_request;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncWriter<GetResponse> response_writer(&srv_ctx);

  service_->RequestGet(&srv_ctx, &incoming_request, &response_writer, server_cq_.get(),
                       server_cq_.get(), &srv_ctx);

  // Create components required to perform a client Get request.
  zx_status_t operation_status = ZX_OK;
  GetRequest get_request;
  get_request.set_source("/some/bogus/path");

  uint32_t fake_fd = 0;
  GetCallData<FakePlatform>* client_call_data = new GetCallData<FakePlatform>(
      fake_fd, [&operation_status](zx_status_t status) { operation_status = status; });

  client_call_data->reader_ =
      stub_->AsyncGet(&(client_call_data->ctx_), get_request, client_cq_.get(), client_call_data);

  // Wait for the request to go out.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server CompletionQueue should get the client request.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);

  GetResponse outgoing_response;
  outgoing_response.clear_data();
  outgoing_response.set_status(OperationStatus::SERVER_MISSING_FILE_FAILURE);
  response_writer.Write(outgoing_response, &outgoing_response);

  // Client should get the server's message and then wait for the server to
  // call Finish.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server finishes.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &outgoing_response, true);
  response_writer.Finish(grpc::Status::OK, &outgoing_response);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &outgoing_response, true);

  // Client gets final status from server, runs the callback, and then
  // deletes itself.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // The client sets the operation status in the callback.
  ASSERT_STATUS(operation_status, ZX_ERR_NOT_FOUND);
}

TEST_F(AsyncEndToEndTest, SmallFile) {
  // Create a service that can accept incoming Get requests.
  GetRequest incoming_request;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncWriter<GetResponse> response_writer(&srv_ctx);

  service_->RequestGet(&srv_ctx, &incoming_request, &response_writer, server_cq_.get(),
                       server_cq_.get(), &srv_ctx);

  // Create components required to perform a client Get request.
  zx_status_t operation_status = ZX_ERR_PEER_CLOSED;
  GetRequest get_request;
  get_request.set_source("/some/small/file");

  uint32_t fake_fd = 0;
  GetCallData<FakePlatform>* client_call_data = new GetCallData<FakePlatform>(
      fake_fd, [&operation_status](zx_status_t status) { operation_status = status; });
  client_call_data->reader_ =
      stub_->AsyncGet(&(client_call_data->ctx_), get_request, client_cq_.get(), client_call_data);

  // Wait for the request to go out.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // The mock will notify the client that all writes are successful.
  client_call_data->platform_interface_.SetOpenFileReturn(1);
  client_call_data->platform_interface_.SetWriteFileReturn(1);

  // Server CompletionQueue should get the client request.
  // Send back a short message.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);

  GetResponse outgoing_response;
  outgoing_response.set_data("Small file contents");
  outgoing_response.set_status(OperationStatus::OK);
  response_writer.Write(outgoing_response, &response_writer);

  // Client should get the server's message and then wait for the server to
  // send more data.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server finishes, indicating that there is no more data.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);
  response_writer.Finish(grpc::Status::OK, &response_writer);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);

  // Client should get a bad status from the queue and then wait for the query
  // of the finish status.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, false);
  client_call_data->Proceed(false);

  // Client gets final status, runs the callback, and then deletes itself.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // The client sets the operation status in the callback.
  ASSERT_OK(operation_status);
}

TEST_F(AsyncEndToEndTest, LargeFile) {
  // Create a service that can accept incoming Get requests.
  GetRequest incoming_request;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncWriter<GetResponse> response_writer(&srv_ctx);

  service_->RequestGet(&srv_ctx, &incoming_request, &response_writer, server_cq_.get(),
                       server_cq_.get(), &response_writer);

  // Create components required to perform a client Get request.
  zx_status_t operation_status = ZX_ERR_PEER_CLOSED;
  GetRequest get_request;
  get_request.set_source("/some/small/file");

  uint32_t fake_fd = 0;
  GetCallData<FakePlatform>* client_call_data = new GetCallData<FakePlatform>(
      fake_fd, [&operation_status](zx_status_t status) { operation_status = status; });
  client_call_data->reader_ =
      stub_->AsyncGet(&(client_call_data->ctx_), get_request, client_cq_.get(), client_call_data);

  // Wait for the request to go out.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // The mock will notify the client that all writes are successful.
  client_call_data->platform_interface_.SetOpenFileReturn(1);
  client_call_data->platform_interface_.SetWriteFileReturn(1);

  // Server CompletionQueue should get the client request.
  // Send back a short message.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);

  GetResponse outgoing_response;
  outgoing_response.set_data("large file contents");
  outgoing_response.set_status(OperationStatus::OK);
  response_writer.Write(outgoing_response, &response_writer);

  // Client should get the server's message and then wait for the server to
  // send more data.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server CompletionQueue should get the client request.
  // Send back a short message.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);

  outgoing_response.set_data("large file contents");
  outgoing_response.set_status(OperationStatus::OK);
  response_writer.Write(outgoing_response, &response_writer);

  // Client should get the server's message and then wait for the server to
  // send more data.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server finishes, indicating that there is no more data.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);
  response_writer.Finish(grpc::Status::OK, &response_writer);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);

  // Client should get a bad status from the queue and then wait for the query
  // the finish status.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, false);
  client_call_data->Proceed(false);

  // Client gets final status, runs the callback, and then deletes itself.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // The client sets the operation status in the callback.
  ASSERT_OK(operation_status);
}

TEST_F(AsyncEndToEndTest, BrokenWrite) {
  // Create a service that can accept incoming Get requests.
  GetRequest incoming_request;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncWriter<GetResponse> response_writer(&srv_ctx);

  service_->RequestGet(&srv_ctx, &incoming_request, &response_writer, server_cq_.get(),
                       server_cq_.get(), &response_writer);

  // Create components required to perform a client Get request.
  zx_status_t operation_status = ZX_ERR_PEER_CLOSED;
  GetRequest get_request;
  get_request.set_source("/some/small/file");

  uint32_t fake_fd = 0;
  GetCallData<FakePlatform>* client_call_data = new GetCallData<FakePlatform>(
      fake_fd, [&operation_status](zx_status_t status) { operation_status = status; });
  client_call_data->reader_ =
      stub_->AsyncGet(&(client_call_data->ctx_), get_request, client_cq_.get(), client_call_data);

  // Wait for the request to go out.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // The mock will notify the client that write has failed.
  client_call_data->platform_interface_.SetOpenFileReturn(1);
  client_call_data->platform_interface_.SetOpenFileReturn(1);
  client_call_data->platform_interface_.SetWriteFileReturn(-1);

  // Server CompletionQueue should get the client request.
  // Send back a short message.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);

  GetResponse outgoing_response;
  outgoing_response.set_data("Small file contents");
  outgoing_response.set_status(OperationStatus::OK);
  response_writer.Write(outgoing_response, &response_writer);

  // Client should get the server's message, fail to write, and then finish.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server finishes, indicating that there is no more data.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);
  response_writer.Finish(grpc::Status::OK, &response_writer);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);

  // Client finishes and deletes itself.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // The client sets the operation status in the callback.
  ASSERT_STATUS(operation_status, ZX_ERR_IO);
}

TEST_F(AsyncEndToEndTest, GrpcFailure) {
  // Create a service that can accept incoming Get requests.
  GetRequest incoming_request;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncWriter<GetResponse> response_writer(&srv_ctx);

  service_->RequestGet(&srv_ctx, &incoming_request, &response_writer, server_cq_.get(),
                       server_cq_.get(), &response_writer);

  // Create components required to perform a client Get request.
  zx_status_t operation_status = ZX_OK;
  GetRequest get_request;
  get_request.set_source("/some/small/file");

  uint32_t fake_fd = 0;
  GetCallData<FakePlatform>* client_call_data = new GetCallData<FakePlatform>(
      fake_fd, [&operation_status](zx_status_t status) { operation_status = status; });
  client_call_data->reader_ =
      stub_->AsyncGet(&(client_call_data->ctx_), get_request, client_cq_.get(), client_call_data);

  // Wait for the request to go out and then tell the client that it was
  // unsuccessful.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(false);

  // Server finishes, indicating that there is no more data.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);
  response_writer.Finish(grpc::Status::OK, &response_writer);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);

  // Client finishes and deletes itself.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // The client sets the operation status in the callback.
  ASSERT_STATUS(operation_status, ZX_ERR_PEER_CLOSED);
}

TEST_F(AsyncEndToEndTest, GetFinishError) {
  GetRequest incoming_request;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncWriter<GetResponse> response_writer(&srv_ctx);

  service_->RequestGet(&srv_ctx, &incoming_request, &response_writer, server_cq_.get(),
                       server_cq_.get(), &srv_ctx);

  zx_status_t operation_status = ZX_OK;
  GetRequest get_request;
  get_request.set_source("/some/small/file");

  uint32_t fake_fd = 0;
  GetCallData<FakePlatform>* client_call_data = new GetCallData<FakePlatform>(
      fake_fd, [&operation_status](zx_status_t status) { operation_status = status; });
  client_call_data->reader_ =
      stub_->AsyncGet(&(client_call_data->ctx_), get_request, client_cq_.get(), client_call_data);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  response_writer.Finish(grpc::Status(grpc::StatusCode::UNAVAILABLE, "transport failure"),
                         &response_writer);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &response_writer, true);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, false);
  client_call_data->Proceed(false);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_STATUS(operation_status, ZX_ERR_PEER_CLOSED);
}

// Client Put State Machine Test Cases
//
// 1. Client fails to read from the open file.
// 2. The file to be pushed is sent in a single fragment.
// 3. The file to be pushed is sent in multiple fragments.
// 4. gRPC fails while the client is transferring the file.
// 5. Server ends the transfer early with an operation failure.
// 6. Server finishes the transfer with a non-OK gRPC status.

TEST_F(AsyncEndToEndTest, PutReadFails) {
  // Create a service that can accept incoming Get requests.
  zx_status_t operation_status = ZX_OK;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncReader<PutResponse, PutRequest> request_reader(&srv_ctx);

  service_->RequestPut(&srv_ctx, &request_reader, server_cq_.get(), server_cq_.get(), &srv_ctx);

  // Create components required to perform a client Put request.
  int32_t fake_fd = 0;
  PutCallData<FakePlatform>* client_call_data = new PutCallData<FakePlatform>(
      fake_fd, "/some/dest",
      [&operation_status](zx_status_t status) { operation_status = status; });

  client_call_data->writer_ =
      stub_->AsyncPut(&(client_call_data->ctx_), &(client_call_data->response_), client_cq_.get(),
                      client_call_data);

  // Server should get the client request.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  PutRequest put_request;
  request_reader.Read(&put_request, &request_reader);

  // Set the mock up to inform the client that the source file exists but
  // fails to open.
  client_call_data->platform_interface_.SetFileExistsReturn(true);
  client_call_data->platform_interface_.SetOpenFileReturn(1);
  client_call_data->platform_interface_.SetReadFileReturn(-1);

  // Wait for the request to go out.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server CompletionQueue should get the client's finish message.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, false);

  PutResponse put_response;
  put_response.set_status(OperationStatus::OK);
  request_reader.Finish(put_response, grpc::Status::OK, &request_reader);

  // Client should get the server's finish message and delete itself.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);

  // The client sets the operation status in the callback.
  ASSERT_STATUS(operation_status, ZX_ERR_IO);
}

TEST_F(AsyncEndToEndTest, PutReadFailsAndFinishFailsPreservesLocalError) {
  zx_status_t operation_status = ZX_OK;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncReader<PutResponse, PutRequest> request_reader(&srv_ctx);

  service_->RequestPut(&srv_ctx, &request_reader, server_cq_.get(), server_cq_.get(), &srv_ctx);

  int32_t fake_fd = 0;
  PutCallData<FakePlatform>* client_call_data = new PutCallData<FakePlatform>(
      fake_fd, "/some/dest",
      [&operation_status](zx_status_t status) { operation_status = status; });

  client_call_data->writer_ =
      stub_->AsyncPut(&(client_call_data->ctx_), &(client_call_data->response_), client_cq_.get(),
                      client_call_data);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  PutRequest put_request;
  request_reader.Read(&put_request, &request_reader);

  client_call_data->platform_interface_.SetReadFileReturn(-1);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, false);

  PutResponse put_response;
  put_response.set_status(OperationStatus::OK);
  request_reader.Finish(put_response, grpc::Status::OK, &request_reader);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Even if Finish() itself completes with !ok, the earlier local read failure must be preserved.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(false);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);

  ASSERT_STATUS(operation_status, ZX_ERR_IO);
}

TEST_F(AsyncEndToEndTest, PutOneFragment) {
  // Create a service that can accept incoming Get requests.
  zx_status_t operation_status = ZX_ERR_IO;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncReader<PutResponse, PutRequest> request_reader(&srv_ctx);

  service_->RequestPut(&srv_ctx, &request_reader, server_cq_.get(), server_cq_.get(), &srv_ctx);

  // Create components required to perform a client Put request.
  int32_t fake_fd = 0;
  PutCallData<FakePlatform>* client_call_data = new PutCallData<FakePlatform>(
      fake_fd, "/some/dest",
      [&operation_status](zx_status_t status) { operation_status = status; });

  client_call_data->writer_ =
      stub_->AsyncPut(&(client_call_data->ctx_), &(client_call_data->response_), client_cq_.get(),
                      client_call_data);

  // Server should get the client request.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  PutRequest put_request;
  request_reader.Read(&put_request, &request_reader);

  // Set the mock up to inform the client that the source file exists but
  // fails to open.
  client_call_data->platform_interface_.SetFileExistsReturn(true);
  client_call_data->platform_interface_.SetOpenFileReturn(1);
  client_call_data->platform_interface_.SetReadFileContents("test");

  // Wait for the request to go out.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server CompletionQueue should get the client's message and request another
  // file fragment.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);
  request_reader.Read(&put_request, &request_reader);

  // Client hits the end of the file and finishes.
  client_call_data->platform_interface_.SetReadFileContents("");
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server gets the finish and finishes with the client.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, false);
  PutResponse put_response;
  put_response.set_status(OperationStatus::OK);
  request_reader.Finish(put_response, grpc::Status::OK, &request_reader);

  // Client should get the server's finish message and delete itself.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);

  // The client sets the operation status in the callback.
  ASSERT_OK(operation_status);
}

TEST_F(AsyncEndToEndTest, PutMultipleFragments) {
  // Create a service that can accept incoming Get requests.
  zx_status_t operation_status = ZX_ERR_IO;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncReader<PutResponse, PutRequest> request_reader(&srv_ctx);

  service_->RequestPut(&srv_ctx, &request_reader, server_cq_.get(), server_cq_.get(), &srv_ctx);

  // Create components required to perform a client Put request.
  int32_t fake_fd = 0;
  PutCallData<FakePlatform>* client_call_data = new PutCallData<FakePlatform>(
      fake_fd, "/some/dest",
      [&operation_status](zx_status_t status) { operation_status = status; });

  client_call_data->writer_ =
      stub_->AsyncPut(&(client_call_data->ctx_), &(client_call_data->response_), client_cq_.get(),
                      client_call_data);

  // Server should get the client request.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  PutRequest put_request;
  request_reader.Read(&put_request, &request_reader);

  // Set the mock up to inform the client that the source file exists but
  // fails to open.
  client_call_data->platform_interface_.SetFileExistsReturn(true);
  client_call_data->platform_interface_.SetOpenFileReturn(1);
  client_call_data->platform_interface_.SetReadFileContents("test");

  // Wait for the request to go out.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server CompletionQueue should get the client's message and request another
  // file fragment.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);
  request_reader.Read(&put_request, &request_reader);

  // Send a second file fragment.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server CompletionQueue should get the client's message and request another
  // file fragment.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);
  request_reader.Read(&put_request, &request_reader);

  // Client hits the end of the file and writes done.
  client_call_data->platform_interface_.SetReadFileContents("");
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server gets the finish and finishes with the client.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, false);
  PutResponse put_response;
  put_response.set_status(OperationStatus::OK);
  request_reader.Finish(put_response, grpc::Status::OK, &request_reader);

  // Client should get the server's finish message and delete itself.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);

  // The client sets the operation status in the callback.
  ASSERT_OK(operation_status);
}

TEST_F(AsyncEndToEndTest, PutGrpcFailure) {
  // Create a service that can accept incoming Get requests.
  std::optional<zx_status_t> operation_status;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncReader<PutResponse, PutRequest> request_reader(&srv_ctx);

  service_->RequestPut(&srv_ctx, &request_reader, server_cq_.get(), server_cq_.get(), &srv_ctx);

  // Create components required to perform a client Put request.
  int32_t fake_fd = 0;
  PutCallData<FakePlatform>* client_call_data = new PutCallData<FakePlatform>(
      fake_fd, "/some/dest",
      [&operation_status](zx_status_t status) { operation_status = status; });

  client_call_data->writer_ =
      stub_->AsyncPut(&(client_call_data->ctx_), &(client_call_data->response_), client_cq_.get(),
                      client_call_data);

  // Server should get the client request.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  PutRequest put_request;
  request_reader.Read(&put_request, &request_reader);

  // Set the mock up to inform the client that the source file exists but
  // fails to open.
  client_call_data->platform_interface_.SetFileExistsReturn(true);
  client_call_data->platform_interface_.SetOpenFileReturn(1);
  client_call_data->platform_interface_.SetReadFileContents("test");

  // Wait for the request to go out.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server CompletionQueue should get the client's message.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);
  request_reader.Read(&put_request, &request_reader);

  // Break the call mid-transfer. The client must still read the final status and then report a
  // transport failure.
  client_call_data->ctx_.TryCancel();
  while (!operation_status.has_value()) {
    void* tag;
    bool ok;
    ASSERT_TRUE(client_cq_->Next(&tag, &ok));
    ASSERT_EQ(tag, client_call_data);
    client_call_data->Proceed(ok);
  }

  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, false);

  // The client sets the operation status in the callback.
  ASSERT_TRUE(operation_status.has_value());
  ASSERT_STATUS(*operation_status, ZX_ERR_PEER_CLOSED);
}

TEST_F(AsyncEndToEndTest, PutServerFailsMidTransfer) {
  std::optional<zx_status_t> operation_status;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncReader<PutResponse, PutRequest> request_reader(&srv_ctx);

  service_->RequestPut(&srv_ctx, &request_reader, server_cq_.get(), server_cq_.get(), &srv_ctx);

  int32_t fake_fd = 0;
  PutCallData<FakePlatform>* client_call_data = new PutCallData<FakePlatform>(
      fake_fd, "/some/dest",
      [&operation_status](zx_status_t status) { operation_status = status; });

  client_call_data->writer_ =
      stub_->AsyncPut(&(client_call_data->ctx_), &(client_call_data->response_), client_cq_.get(),
                      client_call_data);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  PutRequest put_request;
  request_reader.Read(&put_request, &request_reader);

  client_call_data->platform_interface_.SetReadFileContents("test");
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // The server fails to create the destination file after the first chunk and ends the call.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);
  PutResponse put_response;
  put_response.set_status(OperationStatus::SERVER_CREATE_FILE_FAILURE);
  request_reader.Finish(put_response, grpc::Status::OK, &request_reader);

  // The in-process transport still reports this write as successful even though the server has
  // finished, so inject the write failure a real transport would return. The client must then read
  // the final status instead of reporting a transport failure.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(false);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // The server's Finish completes once the client has received the final status.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);

  // The server's reason is reported rather than a transport failure.
  ASSERT_TRUE(operation_status.has_value());
  ASSERT_STATUS(*operation_status, ZX_ERR_ACCESS_DENIED);
}

TEST_F(AsyncEndToEndTest, PutFinishError) {
  zx_status_t operation_status = ZX_OK;
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncReader<PutResponse, PutRequest> request_reader(&srv_ctx);

  service_->RequestPut(&srv_ctx, &request_reader, server_cq_.get(), server_cq_.get(), &srv_ctx);

  int32_t fake_fd = 0;
  PutCallData<FakePlatform>* client_call_data = new PutCallData<FakePlatform>(
      fake_fd, "/some/dest",
      [&operation_status](zx_status_t status) { operation_status = status; });

  client_call_data->writer_ =
      stub_->AsyncPut(&(client_call_data->ctx_), &(client_call_data->response_), client_cq_.get(),
                      client_call_data);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  PutRequest put_request;
  request_reader.Read(&put_request, &request_reader);

  client_call_data->platform_interface_.SetReadFileContents("");
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, false);
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  request_reader.FinishWithError(grpc::Status(grpc::StatusCode::UNAVAILABLE, "transport failure"),
                                 &request_reader);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &request_reader, true);
  ASSERT_STATUS(operation_status, ZX_ERR_PEER_CLOSED);
}

namespace {

struct RecordingCommandListener
    : public fidl::AsyncEventHandler<fuchsia_virtualization_guest_interaction::CommandListener> {
  explicit RecordingCommandListener(async_dispatcher_t* dispatcher) {
    auto [client_end, server_end_out] =
        fidl::Endpoints<fuchsia_virtualization_guest_interaction::CommandListener>::Create();
    server_end = std::move(server_end_out);
    client.Bind(std::move(client_end), dispatcher, this);
  }

  fidl::ServerEnd<fuchsia_virtualization_guest_interaction::CommandListener> TakeServerEnd() {
    return std::move(server_end);
  }

  void OnStarted(fidl::Event<fuchsia_virtualization_guest_interaction::CommandListener::OnStarted>&
                     event) override {
    started_status = event.status();
  }

  void OnTerminated(
      fidl::Event<fuchsia_virtualization_guest_interaction::CommandListener::OnTerminated>& event)
      override {
    terminated_status = event.status();
    terminated_return_code = event.return_code();
  }

  void on_fidl_error(fidl::UnbindInfo info) override {
    EXPECT_TRUE(info.is_peer_closed()) << info.FormatDescription();
    peer_closed = true;
  }

  std::optional<zx_status_t> started_status;
  std::optional<zx_status_t> terminated_status;
  std::optional<int32_t> terminated_return_code;
  bool peer_closed = false;
  fidl::ServerEnd<fuchsia_virtualization_guest_interaction::CommandListener> server_end;
  // Declared last so it unbinds before the recorded fields are destroyed.
  fidl::Client<fuchsia_virtualization_guest_interaction::CommandListener> client;
};

}  // namespace

// Client Exec State Machine Tests
//
// 1. gRPC connection immediately fails (events emitted and state destroyed on a worker thread).
// 2. stdin is successfully sent to the child until the stdin source is
//    exhausted.
// 3. Server sends stdout/stderr and then terminates the transfer.
// 4. Server finishes the stream with a non-OK gRPC status.
// 5. The reader's Finish() operation itself fails.

TEST_F(AsyncEndToEndTest, Client_Exec_ImmediateFailure) {
  // Create a service that can accept incoming Exec requests.
  grpc::ServerContext srv_ctx;
  grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest> rw(&srv_ctx);

  service_->RequestExec(&srv_ctx, &rw, server_cq_.get(), server_cq_.get(), &srv_ctx);

  RecordingCommandListener listener(loop_.dispatcher());

  std::string test_argv = "echo hello";
  std::map<std::string, std::string> empty_env;
  ExecCallData<FakePlatform>* client_call_data =
      new ExecCallData<FakePlatform>(test_argv, empty_env, 0, 1, 2, listener.TakeServerEnd());
  client_call_data->rw_ =
      stub_->AsyncExec(client_call_data->ctx_.get(), client_cq_.get(), client_call_data);

  // Server should get the new stub request.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  // Drive and destroy the call state on a worker thread to match the production gRPC thread.
  std::thread grpc_worker([client_call_data]() { client_call_data->Proceed(false); });
  auto join_worker = fit::defer([&grpc_worker]() { grpc_worker.join(); });

  ASSERT_NO_FATAL_FAILURE(RunLoopUntil([&listener]() {
    return listener.started_status.has_value() && listener.terminated_status.has_value() &&
           listener.peer_closed;
  }));

  ASSERT_TRUE(listener.started_status.has_value());
  EXPECT_STATUS(*listener.started_status, ZX_ERR_INTERNAL);
  ASSERT_TRUE(listener.terminated_status.has_value());
  EXPECT_STATUS(*listener.terminated_status, ZX_ERR_PEER_CLOSED);
  ASSERT_TRUE(listener.terminated_return_code.has_value());
  EXPECT_EQ(*listener.terminated_return_code, 0);
}

TEST_F(AsyncEndToEndTest, Client_ExecWrite_Test) {
  // Create a service that can accept incoming Exec requests.
  grpc::ServerContext srv_ctx;
  std::shared_ptr<grpc::ClientContext> cli_ctx = std::make_shared<grpc::ClientContext>();
  grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest> srv_rw(&srv_ctx);
  std::shared_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw;

  service_->RequestExec(&srv_ctx, &srv_rw, server_cq_.get(), server_cq_.get(), &srv_ctx);

  // Create components required to perform a client Exec request.
  std::string empty_argv = "echo hello";
  std::vector<ExecEnv> empty_env;
  ExecWriteCallData<FakePlatform>* client_call_data;
  cli_rw = stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());

  // Clear the initial event that is generated by the stub creation.  This
  // would normally be handled by the top-level ExecCallData.
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  client_call_data = new ExecWriteCallData<FakePlatform>(empty_argv, empty_env, 0, cli_ctx, cli_rw);

  // Server should get the new stub request and begin reading.
  ExecRequest exec_request;
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  srv_rw.Read(&exec_request, &exec_request);

  // Client should read successfully from stdin and send a message to the
  // server.
  client_call_data->platform_interface_.SetReadFileContents("test");
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server should continue reading.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &exec_request, true);
  srv_rw.Read(&exec_request, &exec_request);

  // Client should hit end of file on stdin.
  client_call_data->platform_interface_.SetReadFileContents("");
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Server should finish.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &exec_request, true);
  srv_rw.Finish(grpc::Status::OK, &exec_request);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &exec_request, true);

  // Client should get the finish message and delete itself.
  size_t initial_use_count = cli_rw.use_count();

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  size_t final_use_count = cli_rw.use_count();

  // The component that writes stdin silently deletes itself.  The read
  // component is responsible for reporting final status.  Check the shared_ptr
  // reference count to ensure that the client has deleted itself.
  ASSERT_LT(final_use_count, initial_use_count);
}

TEST_F(AsyncEndToEndTest, Client_ExecWrite_PreservesEmbeddedNuls) {
  grpc::ServerContext srv_ctx;
  std::shared_ptr<grpc::ClientContext> cli_ctx = std::make_shared<grpc::ClientContext>();
  grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest> srv_rw(&srv_ctx);
  std::shared_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw;

  service_->RequestExec(&srv_ctx, &srv_rw, server_cq_.get(), server_cq_.get(), &srv_ctx);

  std::string argv = "cat";
  std::vector<ExecEnv> empty_env;
  cli_rw = stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  auto* client_call_data =
      new ExecWriteCallData<FakePlatform>(argv, empty_env, /*std_in=*/0, cli_ctx, cli_rw);

  ExecRequest exec_request;
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  srv_rw.Read(&exec_request, &exec_request);

  const std::string expected_stdin("\0stdin\0mid\0", 11);
  client_call_data->platform_interface_.SetReadFileContents(expected_stdin);
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &exec_request, true);
  srv_rw.Read(&exec_request, &exec_request);

  client_call_data->platform_interface_.SetReadFileContents("");
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(server_cq_, &exec_request, true);
  EXPECT_EQ(exec_request.std_in(), expected_stdin);

  srv_rw.Finish(grpc::Status::OK, &exec_request);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &exec_request, true);

  const long initial_use_count = cli_rw.use_count();
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);
  ASSERT_LT(cli_rw.use_count(), initial_use_count);
}

TEST_F(AsyncEndToEndTest, Client_ExecRead_Test) {
  static constexpr int32_t kReturnCode = 1234;

  RecordingCommandListener listener(loop_.dispatcher());

  grpc::ServerContext srv_ctx;
  std::shared_ptr<grpc::ClientContext> cli_ctx = std::make_shared<grpc::ClientContext>();
  grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest> srv_rw(&srv_ctx);
  std::shared_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw;

  service_->RequestExec(&srv_ctx, &srv_rw, server_cq_.get(), server_cq_.get(), &srv_ctx);

  // Create components required to perform a client Exec request.
  ExecReadCallData<FakePlatform>* client_call_data;
  cli_rw = stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());

  // Clear the initial event that is generated by the stub creation.  This would
  // normally be handled by the top-level ExecCallData.
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  client_call_data =
      new ExecReadCallData<FakePlatform>(0, 0, cli_ctx, cli_rw, listener.TakeServerEnd());

  // Server should get the new stub request and immediately finish.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);

  ExecResponse exec_response;
  exec_response.clear_std_out();
  exec_response.clear_std_err();
  exec_response.set_ret_code(kReturnCode);
  srv_rw.WriteAndFinish(exec_response, grpc::WriteOptions(), grpc::Status::OK, &exec_response);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &exec_response, true);

  // Client should get the message.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  // Client should get the finish message.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, false);
  client_call_data->Proceed(false);

  // Client should run the callback and clean up.
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_NO_FATAL_FAILURE(RunLoopUntil(
      [&listener]() { return listener.terminated_status.has_value() && listener.peer_closed; }));

  ASSERT_TRUE(listener.terminated_status.has_value());
  EXPECT_OK(*listener.terminated_status);
  ASSERT_TRUE(listener.terminated_return_code.has_value());
  EXPECT_EQ(*listener.terminated_return_code, kReturnCode);
}

TEST_F(AsyncEndToEndTest, Client_ExecRead_FinishError) {
  RecordingCommandListener listener(loop_.dispatcher());

  grpc::ServerContext srv_ctx;
  std::shared_ptr<grpc::ClientContext> cli_ctx = std::make_shared<grpc::ClientContext>();
  grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest> srv_rw(&srv_ctx);
  std::shared_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw;

  service_->RequestExec(&srv_ctx, &srv_rw, server_cq_.get(), server_cq_.get(), &srv_ctx);

  cli_rw = stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  ExecReadCallData<FakePlatform>* client_call_data =
      new ExecReadCallData<FakePlatform>(0, 0, cli_ctx, cli_rw, listener.TakeServerEnd());

  // Server finishes with a transport error without sending any response.
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  srv_rw.Finish(grpc::Status(grpc::StatusCode::UNAVAILABLE, "transport failure"), &srv_rw);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_rw, true);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, false);
  client_call_data->Proceed(false);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(true);

  ASSERT_NO_FATAL_FAILURE(RunLoopUntil(
      [&listener]() { return listener.terminated_status.has_value() && listener.peer_closed; }));

  ASSERT_TRUE(listener.terminated_status.has_value());
  EXPECT_STATUS(*listener.terminated_status, ZX_ERR_PEER_CLOSED);
  ASSERT_TRUE(listener.terminated_return_code.has_value());
  EXPECT_EQ(*listener.terminated_return_code, 0);
}

TEST_F(AsyncEndToEndTest, Client_ExecRead_FailedFinishTerminates) {
  RecordingCommandListener listener(loop_.dispatcher());

  grpc::ServerContext srv_ctx;
  std::shared_ptr<grpc::ClientContext> cli_ctx = std::make_shared<grpc::ClientContext>();
  grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest> srv_rw(&srv_ctx);
  std::shared_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw;

  service_->RequestExec(&srv_ctx, &srv_rw, server_cq_.get(), server_cq_.get(), &srv_ctx);

  cli_rw = stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  ExecReadCallData<FakePlatform>* client_call_data =
      new ExecReadCallData<FakePlatform>(0, 0, cli_ctx, cli_rw, listener.TakeServerEnd());

  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_ctx, true);
  srv_rw.Finish(grpc::Status::OK, &srv_rw);
  ASSERT_GRPC_CQ_NEXT(server_cq_, &srv_rw, true);

  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, false);
  client_call_data->Proceed(false);

  // Report the Finish() operation itself as failed. The command must terminate with a transport
  // error rather than issue a second Finish().
  ASSERT_GRPC_CQ_NEXT(client_cq_, client_call_data, true);
  client_call_data->Proceed(false);

  ASSERT_NO_FATAL_FAILURE(RunLoopUntil(
      [&listener]() { return listener.terminated_status.has_value() && listener.peer_closed; }));

  ASSERT_TRUE(listener.terminated_status.has_value());
  EXPECT_STATUS(*listener.terminated_status, ZX_ERR_PEER_CLOSED);
  ASSERT_TRUE(listener.terminated_return_code.has_value());
  EXPECT_EQ(*listener.terminated_return_code, 0);
}
