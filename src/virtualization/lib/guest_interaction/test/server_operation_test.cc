// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <lib/fdio/fd.h>
#include <lib/fit/function.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/socket.h>
#include <lib/zx/time.h>
#include <unistd.h>

#include <algorithm>
#include <cstring>
#include <deque>
#include <map>
#include <optional>
#include <string>
#include <thread>
#include <vector>

#include <fbl/unique_fd.h>
#include <grpc/support/log.h>
#include <gtest/gtest.h>

#include "src/virtualization/lib/grpc/fdio_util.h"
#include "src/virtualization/lib/guest_interaction/server/server_impl.h"
#include "src/virtualization/lib/guest_interaction/server/server_operation_state.h"
#include "src/virtualization/lib/guest_interaction/test/operation_test_lib.h"

#include <grpc++/grpc++.h>

// Server Get State Machine Test Cases
//
// 1. Requested file does not exist.
// 2. Server fails to open the requested file.
// 3. Requested file is below the fragmentation size.
// 4. Requested file is above the fragmentation size.
// 5. The file the server is reading from goes into a bad state.

TEST_F(AsyncEndToEndTest, ServerMissingFile) {
  // The server's call to check if the requested file exists will return false.
  GetCallData<FakePlatform>* server_call_data =
      new GetCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetFileExistsReturn(false);

  // Create components required to perform a client Get request.
  grpc::ClientContext client_ctx;
  std::unique_ptr<grpc::ClientAsyncReader<GetResponse>> reader = stub_->AsyncGet(
      &client_ctx,
      []() {
        GetRequest get_request;
        get_request.set_source("/some/bogus/path");
        return get_request;
      }(),
      client_cq_.get(), &client_ctx);

  // Wait for the request to go out, and then request to read from the server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  GetResponse get_response;
  reader->Read(&get_response, reader.get());

  // Server CompletionQueue should get the client request and reply that the
  // requested file does not exist.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should get the server's message and then wait for the server to
  // call Finish.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_EQ(get_response.status(), OperationStatus::SERVER_MISSING_FILE_FAILURE);
  ASSERT_EQ(get_response.data(), "");
  grpc::Status grpc_status;
  reader->Finish(&grpc_status, reader.get());

  // Server finishes.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

TEST_F(AsyncEndToEndTest, ServerFileOpenFailure) {
  // The server's call to check if the requested file exists will return false.
  GetCallData<FakePlatform>* server_call_data =
      new GetCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetFileExistsReturn(true);
  server_call_data->platform_interface_.SetOpenFileReturn(-1);

  // Create components required to perform a client Get request.
  grpc::ClientContext client_ctx;
  std::unique_ptr<grpc::ClientAsyncReader<GetResponse>> reader = stub_->AsyncGet(
      &client_ctx,
      []() {
        GetRequest get_request;
        get_request.set_source("/file/with/permissions/issues");
        return get_request;
      }(),
      client_cq_.get(), &client_ctx);

  // Wait for the request to go out, and then request to read from the server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  GetResponse get_response;
  reader->Read(&get_response, reader.get());

  // Server CompletionQueue should get the client request and reply that the
  // requested file does not exist.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should get the server's message and then wait for the server to
  // call Finish.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_EQ(get_response.status(), OperationStatus::SERVER_FILE_READ_FAILURE);
  ASSERT_EQ(get_response.data(), "");
  grpc::Status grpc_status;
  reader->Finish(&grpc_status, reader.get());

  // Server finishes.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

TEST_F(AsyncEndToEndTest, ServerUnfragmentedRead) {
  // The server will be told that the file exists and that it was able to open
  // open it.  It will be notified that the file is not bad, and EOF will be
  // false the first time and then true the second.  The call to read from the
  // file will return empty.
  GetCallData<FakePlatform>* server_call_data =
      new GetCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetFileExistsReturn(true);
  server_call_data->platform_interface_.SetOpenFileReturn(1);
  server_call_data->platform_interface_.SetReadFileContents("test");

  // Create components required to perform a client Get request.
  grpc::ClientContext client_ctx;
  std::unique_ptr<grpc::ClientAsyncReader<GetResponse>> reader = stub_->AsyncGet(
      &client_ctx,
      []() {
        GetRequest get_request;
        get_request.set_source("/some/test/file");
        return get_request;
      }(),
      client_cq_.get(), &client_ctx);

  // Wait for the request to go out, and then request to read from the server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  GetResponse get_response;
  reader->Read(&get_response, reader.get());

  // Server CompletionQueue should get the client request, open the file, and
  // send back the first chunk of contents.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should get the server's message and then wait for more data.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_EQ(get_response.status(), OperationStatus::OK);
  ASSERT_EQ(get_response.data(), "test");
  reader->Read(&get_response, reader.get());

  // The server should hit EOF and send an empty chunk of data back to the
  // client.
  server_call_data->platform_interface_.SetReadFileContents("");
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_EQ(get_response.status(), OperationStatus::OK);
  ASSERT_EQ(get_response.data(), "");
  reader->Read(&get_response, reader.get());

  // The server should then call Finish.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // The client read should fail and then it should finish.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), false);
  grpc::Status grpc_status;
  reader->Finish(&grpc_status, reader.get());

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

TEST_F(AsyncEndToEndTest, ServerFragmentedRead) {
  // The server will be told that the file exists and that it was able to open
  // open it.  It will be notified that the file is not bad, and EOF will be
  // false the first time and then true the second.  The call to read from the
  // file will return empty.
  GetCallData<FakePlatform>* server_call_data =
      new GetCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetFileExistsReturn(true);
  server_call_data->platform_interface_.SetOpenFileReturn(1);
  server_call_data->platform_interface_.SetReadFileContents("test");

  // Create components required to perform a client Get request.
  grpc::ClientContext client_ctx;
  std::unique_ptr<grpc::ClientAsyncReader<GetResponse>> reader = stub_->AsyncGet(
      &client_ctx,
      []() {
        GetRequest get_request;
        get_request.set_source("/some/test/file");
        return get_request;
      }(),
      client_cq_.get(), &client_ctx);

  // Wait for the request to go out, and then request to read from the server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  GetResponse get_response;
  reader->Read(&get_response, reader.get());

  // Server CompletionQueue should get the client request, open the file, and
  // send back the first chunk of contents.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should get the server's message and then wait for more data.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_EQ(get_response.status(), OperationStatus::OK);
  ASSERT_EQ(get_response.data(), "test");
  reader->Read(&get_response, reader.get());

  // Repeat the process.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_EQ(get_response.status(), OperationStatus::OK);
  ASSERT_EQ(get_response.data(), "test");
  reader->Read(&get_response, reader.get());

  // The server should hit EOF and send an empty chunk of data back to the
  // client.
  server_call_data->platform_interface_.SetReadFileContents("");
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_EQ(get_response.status(), OperationStatus::OK);
  ASSERT_EQ(get_response.data(), "");
  reader->Read(&get_response, reader.get());

  // The server should then call Finish.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // The client read should fail and then it should finish.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), false);
  grpc::Status grpc_status;
  reader->Finish(&grpc_status, reader.get());

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

TEST_F(AsyncEndToEndTest, ServerBadFile) {
  // The server will be told that the file exists and that it was able to open
  // open it.  When the server goes to read from the file, it will be informed
  // that the file is bad.
  GetCallData<FakePlatform>* server_call_data =
      new GetCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetFileExistsReturn(true);
  server_call_data->platform_interface_.SetOpenFileReturn(1);
  server_call_data->platform_interface_.SetReadFileReturn(-1);

  // Create components required to perform a client Get request.
  grpc::ClientContext client_ctx;
  std::unique_ptr<grpc::ClientAsyncReader<GetResponse>> reader = stub_->AsyncGet(
      &client_ctx,
      []() {
        GetRequest get_request;
        get_request.set_source("/some/test/file");
        return get_request;
      }(),
      client_cq_.get(), &client_ctx);

  // Wait for the request to go out and then request to read from the server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  GetResponse get_response;
  reader->Read(&get_response, reader.get());

  // Server CompletionQueue should get the client request, open the file, and
  // send back a response indicating the read failed.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should get the server's message and then wait for more data.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_EQ(get_response.status(), OperationStatus::SERVER_FILE_READ_FAILURE);
  ASSERT_EQ(get_response.data(), "");
  reader->Read(&get_response, reader.get());

  // The server should finish.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // The client will get back a bad status and finish.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), false);
  grpc::Status grpc_status;
  reader->Finish(&grpc_status, reader.get());

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, reader.get(), true);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

// Server Put State Machine Test
//
// 1. Destination is a directory.
// 2. Server fails to create destination directory.
// 3. Server fails to open destination file.
// 4. Server fails to write to the destination file.
// 5. Client sends one file fragment and then finishes.
// 6. Client sends multiple file fragments.

TEST_F(AsyncEndToEndTest, ServerPutDestinationIsDirectory) {
  // The server's call to check the destination will indicate that it is a
  // directory.
  PutCallData<FakePlatform>* server_call_data =
      new PutCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetDirectoryExistsReturn(true);

  // Create components required to perform a client Put request.
  grpc::ClientContext client_ctx;
  grpc::Status grpc_status;
  OperationStatus op_status;
  PutRequest put_request;
  PutResponse put_response;
  put_request.set_destination("/some/directory");
  put_request.clear_data();

  std::unique_ptr<grpc::ClientAsyncWriter<PutRequest>> writer =
      stub_->AsyncPut(&client_ctx, &put_response, client_cq_.get(), &client_ctx);

  // Server should get initial client connection and begin reading.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Wait for the request to go out, and then try to write more data to the
  // server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  writer->Write(put_request, writer.get());

  // Server CompletionQueue should get the client request and reply that the
  // requested file cannot be created.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client will write the entire file even if the server is not listening.
  // Call Finish to collect the final status.
  // Bug: https://github.com/grpc/grpc/issues/14812
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  writer->Finish(&grpc_status, writer.get());

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  op_status = put_response.status();

  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_EQ(op_status, OperationStatus::SERVER_CREATE_FILE_FAILURE);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

TEST_F(AsyncEndToEndTest, ServerPutCreateDirectoryFailure) {
  // The server's call to check the destination will indicate that it is a
  // directory.
  PutCallData<FakePlatform>* server_call_data =
      new PutCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetDirectoryExistsReturn(false);
  server_call_data->platform_interface_.SetCreateDirectoryReturn(false);

  // Create components required to perform a client Put request.
  grpc::ClientContext client_ctx;
  grpc::Status grpc_status;
  OperationStatus op_status;
  PutRequest put_request;
  PutResponse put_response;
  put_request.set_destination("/privilege/issues");
  put_request.clear_data();

  std::unique_ptr<grpc::ClientAsyncWriter<PutRequest>> writer =
      stub_->AsyncPut(&client_ctx, &put_response, client_cq_.get(), &client_ctx);

  // Server CompletionQueue will notify that there is a new client stub.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Wait for the request to go out, and then try to write more data to the
  // server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  writer->Write(put_request, writer.get());

  // Server CompletionQueue should get the client request and reply that the
  // requested file cannot be created.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should call finish to get final status messages for the transfer
  // and gRPC channel.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  writer->Finish(&grpc_status, writer.get());

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  op_status = put_response.status();

  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_EQ(op_status, OperationStatus::SERVER_CREATE_FILE_FAILURE);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

TEST_F(AsyncEndToEndTest, ServerPutCreateFileFailure) {
  // The server's call to check the destination will indicate that it is a
  // directory.
  PutCallData<FakePlatform>* server_call_data =
      new PutCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetDirectoryExistsReturn(false);
  server_call_data->platform_interface_.SetCreateDirectoryReturn(true);
  server_call_data->platform_interface_.SetOpenFileReturn(-1);

  // Create components required to perform a client Put request.
  grpc::ClientContext client_ctx;
  grpc::Status grpc_status;
  OperationStatus op_status;
  PutRequest put_request;
  PutResponse put_response;
  put_request.set_destination("/privilege/issues");
  put_request.clear_data();

  std::unique_ptr<grpc::ClientAsyncWriter<PutRequest>> writer =
      stub_->AsyncPut(&client_ctx, &put_response, client_cq_.get(), &client_ctx);

  // Server CompletionQueue should notify that there is a new stub.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Wait for the request to go out, and then try to write more data to the
  // server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  writer->Write(put_request, writer.get());

  // Server CompletionQueue should get the client request and reply that the
  // requested file cannot be created.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should call finish to get final status messages for the transfer
  // and gRPC channel.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  writer->Finish(&grpc_status, writer.get());

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  op_status = put_response.status();

  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_EQ(op_status, OperationStatus::SERVER_FILE_WRITE_FAILURE);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

TEST_F(AsyncEndToEndTest, ServerPutWriteFileFailure) {
  // The server's call to check the destination will indicate that it is a
  // directory.
  PutCallData<FakePlatform>* server_call_data =
      new PutCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetDirectoryExistsReturn(false);
  server_call_data->platform_interface_.SetCreateDirectoryReturn(true);
  server_call_data->platform_interface_.SetOpenFileReturn(1);
  server_call_data->platform_interface_.SetWriteFileReturn(-1);

  // Create components required to perform a client Put request.
  grpc::ClientContext client_ctx;
  grpc::Status grpc_status;
  OperationStatus op_status;
  PutRequest put_request;
  PutResponse put_response;
  put_request.set_destination("/write/fail/path");
  put_request.clear_data();

  std::unique_ptr<grpc::ClientAsyncWriter<PutRequest>> writer =
      stub_->AsyncPut(&client_ctx, &put_response, client_cq_.get(), &client_ctx);

  // Server CompletionQueue should notify that there is a new stub.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Wait for the request to go out, and then try to write more data to the
  // server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  writer->Write(put_request, writer.get());

  // Server CompletionQueue should get the client request and reply that the
  // requested file cannot be written.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should get the server's message and then call finish to get final
  // status messages for the transfer and gRPC channel.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  writer->Finish(&grpc_status, writer.get());

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  op_status = put_response.status();

  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_EQ(op_status, OperationStatus::SERVER_FILE_WRITE_FAILURE);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

TEST_F(AsyncEndToEndTest, ServerPutOneFragment) {
  // The server's call to check the destination will indicate that it is a
  // directory.
  PutCallData<FakePlatform>* server_call_data =
      new PutCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetDirectoryExistsReturn(false);
  server_call_data->platform_interface_.SetCreateDirectoryReturn(true);
  server_call_data->platform_interface_.SetOpenFileReturn(1);
  server_call_data->platform_interface_.SetWriteFileReturn(1);
  server_call_data->platform_interface_.SetCloseFileReturn(0);

  // Create components required to perform a client Put request.
  grpc::ClientContext client_ctx;
  grpc::Status grpc_status;
  OperationStatus op_status;
  PutRequest put_request;
  PutResponse put_response;
  put_request.set_destination("/destination/file");
  put_request.clear_data();

  std::unique_ptr<grpc::ClientAsyncWriter<PutRequest>> writer =
      stub_->AsyncPut(&client_ctx, &put_response, client_cq_.get(), &client_ctx);

  // Server CompletionQueue should notify that there is a new stub.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Wait for the request to go out, and then try to write a fragment to the
  // server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  writer->Write(put_request, writer.get());

  // Server CompletionQueue should get the client request, write out the
  // contents, and wait for more data.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should call WritesDone to indicate that the transfer is complete.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  writer->WritesDone(writer.get());

  // Server should get the final message from the client and report status
  // information.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, false);
  server_call_data->Proceed(false);

  // Client should get the server's message and then call finish to get final
  // status messages for the transfer and gRPC channel.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  writer->Finish(&grpc_status, writer.get());

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  op_status = put_response.status();

  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_EQ(op_status, OperationStatus::OK);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

TEST_F(AsyncEndToEndTest, ServerPutMultipleFragments) {
  // The server's call to check the destination will indicate that it is a
  // directory.
  PutCallData<FakePlatform>* server_call_data =
      new PutCallData<FakePlatform>(service_.get(), server_cq_.get());

  server_call_data->platform_interface_.SetDirectoryExistsReturn(false);
  server_call_data->platform_interface_.SetCreateDirectoryReturn(true);
  server_call_data->platform_interface_.SetOpenFileReturn(1);
  server_call_data->platform_interface_.SetWriteFileReturn(1);
  server_call_data->platform_interface_.SetCloseFileReturn(0);

  // Create components required to perform a client Put request.
  grpc::ClientContext client_ctx;
  grpc::Status grpc_status;
  OperationStatus op_status;
  PutRequest put_request;
  PutResponse put_response;
  put_request.set_destination("/destination/file");
  put_request.clear_data();

  std::unique_ptr<grpc::ClientAsyncWriter<PutRequest>> writer =
      stub_->AsyncPut(&client_ctx, &put_response, client_cq_.get(), &client_ctx);

  // Server CompletionQueue gets new client stub.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Wait for the request to go out, and then try to write a fragment to the
  // server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &client_ctx, true);
  writer->Write(put_request, writer.get());

  // Server CompletionQueue should get the client request, write out the
  // contents, and wait for more data.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Write a second fragment to the server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  writer->Write(put_request, writer.get());

  // Server processes the second fragment.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should get the server's message and then call WritesDone to
  // indicate that the transfer is complete.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  writer->WritesDone(writer.get());

  // Server should get the final message from the client and report status
  // information.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, false);
  server_call_data->Proceed(false);

  // Client should get the server's message and then call finish to get final
  // status information.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  writer->Finish(&grpc_status, writer.get());

  // Client gets final status from server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, writer.get(), true);
  op_status = put_response.status();

  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_EQ(op_status, OperationStatus::OK);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

// Server Exec State Machine Test Cases
// 1. Server fails to create subprocess.
// 2. Exec Read fails to write to subprocess stdin.
// 3. Exec Read finishes when client is done writing to stdin.
// 4. Exec Read finishes when child process has exited.
// 5. Exec Write sends stdin/stderr to client until subprocess exits.

TEST_F(AsyncEndToEndTest, Server_Exec_ForkFail) {
  // The server's call to Exec should fail.
  ExecCallData<FakePlatform>* server_call_data =
      new ExecCallData<FakePlatform>(service_.get(), server_cq_.get());
  server_call_data->platform_interface_.SetExecReturn(-1);

  // Client creates a new stub.
  std::unique_ptr<grpc::ClientContext> cli_ctx = std::make_unique<grpc::ClientContext>();
  std::unique_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw;

  cli_rw = stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());

  // Queue up a read to be populated eventually when the server finishes.  Use
  // the address of the exec response so we can enforce that the read operation
  // has been performed later in the test.
  ExecResponse exec_response;
  cli_rw->Read(&exec_response, &exec_response);

  // Server should get the new stub request and issue a read.
  server_call_data->platform_interface_.SetParseCommandReturn({"echo", "hello"});
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client should be notified that its stub has been created.
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  ExecRequest exec_request;
  exec_request.clear_argv();
  exec_request.clear_env_vars();
  exec_request.clear_std_in();
  cli_rw->Write(exec_request, &exec_request);

  // Server should get the write first
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Flush the write operation completion notification.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_request, true);

  // Ensure that the client queue has a new entry and that it is the response
  // to the read request.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_response, true);

  // The client calls Finish to get final status.
  grpc::Status grpc_status;
  cli_rw->Finish(&grpc_status, cli_rw.get());

  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_rw.get(), true);

  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
  ASSERT_EQ(exec_response.status(), OperationStatus::SERVER_EXEC_FORK_FAILURE);
}

TEST_F(AsyncEndToEndTest, Server_ExecRead_StdinEof) {
  // Exec service boilerplate.
  std::shared_ptr<grpc::ServerContext> srv_ctx = std::make_shared<grpc::ServerContext>();
  std::shared_ptr<grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest>> srv_rw =
      std::make_shared<grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest>>(srv_ctx.get());

  service_->RequestExec(srv_ctx.get(), srv_rw.get(), server_cq_.get(), server_cq_.get(),
                        srv_ctx.get());

  // Client creates a new stub.
  std::unique_ptr<grpc::ClientContext> cli_ctx = std::make_unique<grpc::ClientContext>();
  std::unique_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw;

  cli_rw = stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());

  // The read side of the server exec routine should see that the subprocess
  // is still alive, but should fail to write to its stdin and then delete
  // itself.
  ASSERT_GRPC_CQ_NEXT(server_cq_, srv_ctx.get(), true);

  ExecReadCallData<FakePlatform>* server_call_data =
      new ExecReadCallData<FakePlatform>(srv_ctx, srv_rw, 0, 0);
  server_call_data->platform_interface_.SetKillPidReturn(0);
  server_call_data->platform_interface_.SetWriteFileReturn(-1);

  // Client sends something to subprocess stdin.
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  ExecRequest exec_request;
  exec_request.clear_argv();
  exec_request.clear_env_vars();
  exec_request.clear_std_in();

  cli_rw->Write(exec_request, &exec_request);
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_request, true);

  // The server will get the request, attempt to write to the subprocess stdin,
  // fail, and delete itself.  The only indication of the failure will be that
  // the reference count to the ServerAsyncReaderWriter decrements.
  size_t initial_use_count = srv_rw.use_count();
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);
  size_t final_use_count = srv_rw.use_count();

  ASSERT_LT(final_use_count, initial_use_count);
}

TEST_F(AsyncEndToEndTest, Server_ExecRead_ClientDone) {
  // Exec service boilerplate.
  std::shared_ptr<grpc::ServerContext> srv_ctx = std::make_shared<grpc::ServerContext>();
  std::shared_ptr<grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest>> srv_rw =
      std::make_shared<grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest>>(srv_ctx.get());

  service_->RequestExec(srv_ctx.get(), srv_rw.get(), server_cq_.get(), server_cq_.get(),
                        srv_ctx.get());

  // Client creates a new stub.
  std::unique_ptr<grpc::ClientContext> cli_ctx = std::make_unique<grpc::ClientContext>();
  std::unique_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw;

  cli_rw = stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());

  // The read side of the server exec routine should see that the subprocess
  // is still alive and succeed in writing to it.
  ASSERT_GRPC_CQ_NEXT(server_cq_, srv_ctx.get(), true);

  ExecReadCallData<FakePlatform>* server_call_data =
      new ExecReadCallData<FakePlatform>(srv_ctx, srv_rw, 0, 0);
  server_call_data->platform_interface_.SetKillPidReturn(0);
  server_call_data->platform_interface_.SetWriteFileReturn(1);

  // Client sends something to subprocess stdin.
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  ExecRequest exec_request;
  exec_request.clear_argv();
  exec_request.clear_env_vars();
  exec_request.clear_std_in();

  cli_rw->Write(exec_request, &exec_request);

  // Server writes it into the subprocess.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // Client indicates that it is done writing.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_request, true);
  cli_rw->WritesDone(&exec_request);

  // The server will get a false status from the completion queue and delete
  // itself.  The only indication of the failure will be that the reference
  // count to the ServerAsyncReaderWriter decrements.
  size_t initial_use_count = srv_rw.use_count();

  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, false);
  server_call_data->Proceed(false);

  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_request, true);

  size_t final_use_count = srv_rw.use_count();

  ASSERT_LT(final_use_count, initial_use_count);
}

TEST_F(AsyncEndToEndTest, Server_ExecRead_SubprocessExits) {
  // Exec service boilerplate.
  std::shared_ptr<grpc::ServerContext> srv_ctx = std::make_shared<grpc::ServerContext>();
  std::shared_ptr<grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest>> srv_rw =
      std::make_shared<grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest>>(srv_ctx.get());

  service_->RequestExec(srv_ctx.get(), srv_rw.get(), server_cq_.get(), server_cq_.get(),
                        srv_ctx.get());

  // Client creates a new stub.
  std::unique_ptr<grpc::ClientContext> cli_ctx = std::make_unique<grpc::ClientContext>();
  std::unique_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw;

  cli_rw = stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());

  // The read side of the server exec routine should see that the subprocess
  // has exited.
  ASSERT_GRPC_CQ_NEXT(server_cq_, srv_ctx.get(), true);

  ExecReadCallData<FakePlatform>* server_call_data =
      new ExecReadCallData<FakePlatform>(srv_ctx, srv_rw, 0, 0);
  server_call_data->platform_interface_.SetKillPidReturn(-1);

  // Client sends something to subprocess stdin.
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  ExecRequest exec_request;
  exec_request.clear_argv();
  exec_request.clear_env_vars();
  exec_request.clear_std_in();

  cli_rw->Write(exec_request, &exec_request);

  // The server will get the request, realize the subprocess has exited, and
  // delete itself.  The only indication of the failure will be that the
  // reference count to the ServerAsyncReaderWriter decrements.
  size_t initial_use_count = srv_rw.use_count();
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);
  size_t final_use_count = srv_rw.use_count();

  ASSERT_LT(final_use_count, initial_use_count);

  // Issue a finish on behalf of the server.
  srv_rw->Finish(grpc::Status::OK, srv_rw.get());
  ASSERT_GRPC_CQ_NEXT(server_cq_, srv_rw.get(), true);

  // Cleanup the client reader-writer.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_request, true);
  cli_rw->WritesDone(&exec_request);

  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_request, true);
  grpc::Status grpc_status;
  cli_rw->Finish(&grpc_status, &exec_request);

  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_request, true);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

TEST_F(AsyncEndToEndTest, Server_ExecWrite_WriteUntilChildExits) {
  // Exec service boilerplate.
  std::shared_ptr<grpc::ServerContext> srv_ctx = std::make_shared<grpc::ServerContext>();
  std::shared_ptr<grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest>> srv_rw =
      std::make_shared<grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest>>(srv_ctx.get());

  service_->RequestExec(srv_ctx.get(), srv_rw.get(), server_cq_.get(), server_cq_.get(),
                        srv_ctx.get());

  // Client creates a new stub.
  std::unique_ptr<grpc::ClientContext> cli_ctx = std::make_unique<grpc::ClientContext>();
  std::unique_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw;

  cli_rw = stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());

  // The write side of the server exec routine will poll the child pid and see
  // that it has exited.
  ASSERT_GRPC_CQ_NEXT(server_cq_, srv_ctx.get(), true);

  ExecWriteCallData<FakePlatform>* server_call_data =
      new ExecWriteCallData<FakePlatform>(srv_ctx, srv_rw, 0, 0, 0);

  // Client reads from the server.
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  ExecResponse exec_response;
  cli_rw->Read(&exec_response, &exec_response);

  // The server will finish and delete itself.
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  // The client will get the initial server write and issue another read.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_response, true);
  cli_rw->Read(&exec_response, &exec_response);

  // The client should see that the server has finished and request the finish
  // status.
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_response, false);

  grpc::Status grpc_status;

  cli_rw->Finish(&grpc_status, &exec_response);
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_response, true);

  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

namespace {

// PlatformInterface fake serving queued binary read chunks per file descriptor
// until EOF (returning 0), allowing multi-chunk ReadFd and DrainFd testing.
class QueuedReadPlatform final : public PlatformInterface {
 public:
  int OpenFile(std::string file_path, FileOpenMode mode) override { return -1; }
  int CloseFile(int fd) override { return 0; }
  ssize_t WriteFile(int fd, const char* file_contents, size_t write_size) override { return -1; }

  ssize_t ReadFile(int fd, char* file_buf, size_t read_size) override {
    auto it = fd_chunks_.find(fd);
    if (it == fd_chunks_.end() || it->second.empty()) {
      return 0;
    }

    std::string& front = it->second.front();
    const size_t bytes_to_copy = std::min(front.size(), read_size);
    memcpy(file_buf, front.data(), bytes_to_copy);
    if (bytes_to_copy == front.size()) {
      it->second.pop_front();
    } else {
      front.erase(0, bytes_to_copy);
    }
    return static_cast<ssize_t>(bytes_to_copy);
  }

  bool FileExists(std::string file_path) override { return false; }
  bool DirectoryExists(std::string dir_path) override { return false; }
  bool CreateDirectory(std::string dir_path) override { return false; }
  int GetStubFD(uint32_t cid, uint32_t port) override { return -1; }
  int32_t Exec(char** args, char** env, int32_t* std_in, int32_t* std_out,
               int32_t* std_err) override {
    return -1;
  }

  int32_t WaitPid(int32_t pid, int32_t* status, int32_t flags) override {
    if (status != nullptr) {
      *status = waitpid_status_;
    }
    return waitpid_return_;
  }

  int KillPid(int32_t pid, int32_t signal) override { return 0; }
  void SetFileNonblocking(int fd) override {}
  std::vector<std::string> ParseCommand(std::string command) override { return {}; }

  void QueueReadChunk(int fd, std::string chunk) { fd_chunks_[fd].push_back(std::move(chunk)); }

  void SetWaitPidReturn(int32_t pid, int32_t status = 0) {
    waitpid_return_ = pid;
    waitpid_status_ = status;
  }

 private:
  std::map<int, std::deque<std::string>> fd_chunks_;
  int32_t waitpid_return_ = 0;
  int32_t waitpid_status_ = 0;
};

}  // namespace

TEST_F(AsyncEndToEndTest, Server_ExecWrite_PreservesEmbeddedNuls) {
  constexpr int kChildPid = 42;
  constexpr int kStdoutFd = 10;
  constexpr int kStderrFd = 11;

  std::shared_ptr<grpc::ServerContext> srv_ctx = std::make_shared<grpc::ServerContext>();
  std::shared_ptr<grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest>> srv_rw =
      std::make_shared<grpc::ServerAsyncReaderWriter<ExecResponse, ExecRequest>>(srv_ctx.get());

  service_->RequestExec(srv_ctx.get(), srv_rw.get(), server_cq_.get(), server_cq_.get(),
                        srv_ctx.get());

  std::unique_ptr<grpc::ClientContext> cli_ctx = std::make_unique<grpc::ClientContext>();
  std::unique_ptr<grpc::ClientAsyncReaderWriter<ExecRequest, ExecResponse>> cli_rw =
      stub_->AsyncExec(cli_ctx.get(), client_cq_.get(), cli_ctx.get());

  ASSERT_GRPC_CQ_NEXT(server_cq_, srv_ctx.get(), true);
  ASSERT_GRPC_CQ_NEXT(client_cq_, cli_ctx.get(), true);

  // Constructor invokes Proceed(true) while the child is still running (WaitPid == 0),
  // issuing an initial empty Write so the test can queue chunks before subsequent writes.
  ExecWriteCallData<QueuedReadPlatform>* server_call_data =
      new ExecWriteCallData<QueuedReadPlatform>(srv_ctx, srv_rw, kChildPid, kStdoutFd, kStderrFd);

  ExecResponse exec_response;
  cli_rw->Read(&exec_response, &exec_response);
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_response, true);
  ASSERT_TRUE(exec_response.std_out().empty());
  ASSERT_TRUE(exec_response.std_err().empty());

  // While running, ReadFd must read the full CHUNK_SIZE / 2 buffer and preserve leading,
  // embedded, and trailing NUL bytes.
  std::string running_stdout(CHUNK_SIZE / 2, 'x');
  running_stdout[0] = '\0';
  running_stdout[16] = '\0';
  running_stdout[CHUNK_SIZE / 2 - 1] = '\0';
  const std::string running_stderr("\0err\0mid\0", 9);

  server_call_data->platform_interface_.QueueReadChunk(kStdoutFd, running_stdout);
  server_call_data->platform_interface_.QueueReadChunk(kStderrFd, running_stderr);
  server_call_data->Proceed(true);

  cli_rw->Read(&exec_response, &exec_response);
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_response, true);
  EXPECT_EQ(exec_response.std_out(), running_stdout);
  EXPECT_EQ(exec_response.std_err(), running_stderr);

  // On child exit, DrainFd must keep draining after a chunk starting with NUL and
  // concatenate all remaining binary chunks without truncation.
  const std::string drain_stdout_1("\0leading\0mid", 12);
  const std::string drain_stdout_2("tail\0end\0", 9);
  const std::string drain_stderr_1("\0err1\0", 6);
  const std::string drain_stderr_2("err2\0", 5);

  server_call_data->platform_interface_.QueueReadChunk(kStdoutFd, drain_stdout_1);
  server_call_data->platform_interface_.QueueReadChunk(kStdoutFd, drain_stdout_2);
  server_call_data->platform_interface_.QueueReadChunk(kStderrFd, drain_stderr_1);
  server_call_data->platform_interface_.QueueReadChunk(kStderrFd, drain_stderr_2);
  server_call_data->platform_interface_.SetWaitPidReturn(kChildPid, /*status=*/0);
  server_call_data->Proceed(true);

  cli_rw->Read(&exec_response, &exec_response);
  ASSERT_GRPC_CQ_NEXT(server_cq_, server_call_data, true);
  server_call_data->Proceed(true);

  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_response, true);
  EXPECT_EQ(exec_response.std_out(), drain_stdout_1 + drain_stdout_2);
  EXPECT_EQ(exec_response.std_err(), drain_stderr_1 + drain_stderr_2);
  EXPECT_EQ(exec_response.status(), OperationStatus::OK);
  EXPECT_EQ(exec_response.ret_code(), 0);

  cli_rw->Read(&exec_response, &exec_response);
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_response, false);

  grpc::Status grpc_status;
  cli_rw->Finish(&grpc_status, &exec_response);
  ASSERT_GRPC_CQ_NEXT(client_cq_, &exec_response, true);
  ASSERT_TRUE(grpc_status.ok()) << grpc_status.error_message();
}

namespace {

class HostDialFakePlatform final : public PlatformInterface {
 public:
  void set_stub_fd(fbl::unique_fd fd) { stub_fd_ = std::move(fd); }
  void set_on_get_stub_fd(fit::function<void()> callback) { on_get_stub_fd_ = std::move(callback); }
  int get_stub_fd_calls() const { return get_stub_fd_calls_; }
  std::optional<uint32_t> dialed_cid() const { return dialed_cid_; }
  std::optional<uint32_t> dialed_port() const { return dialed_port_; }
  const std::vector<int>& closed_fds() const { return closed_fds_; }

  int OpenFile(std::string file_path, FileOpenMode mode) override { return -1; }
  int CloseFile(int fd) override {
    closed_fds_.push_back(fd);
    return close(fd) < 0 ? -errno : 0;
  }
  ssize_t WriteFile(int fd, const char* file_contents, size_t write_size) override { return -1; }
  ssize_t ReadFile(int fd, char* file_buf, size_t read_size) override { return 0; }
  bool FileExists(std::string file_path) override { return false; }
  bool DirectoryExists(std::string dir_path) override { return false; }
  bool CreateDirectory(std::string dir_path) override { return false; }

  int GetStubFD(uint32_t cid, uint32_t port) override {
    ++get_stub_fd_calls_;
    dialed_cid_ = cid;
    dialed_port_ = port;
    if (on_get_stub_fd_) {
      on_get_stub_fd_();
    }
    return stub_fd_.is_valid() ? stub_fd_.release() : -ECONNREFUSED;
  }

  int32_t Exec(char** args, char** env, int32_t* std_in, int32_t* std_out,
               int32_t* std_err) override {
    return -1;
  }
  int32_t WaitPid(int32_t pid, int32_t* status, int32_t flags) override { return -1; }
  int KillPid(int32_t pid, int32_t signal) override { return 0; }
  void SetFileNonblocking(int fd) override {}
  std::vector<std::string> ParseCommand(std::string command) override { return {}; }

 private:
  fbl::unique_fd stub_fd_;
  fit::function<void()> on_get_stub_fd_;
  int get_stub_fd_calls_ = 0;
  std::optional<uint32_t> dialed_cid_;
  std::optional<uint32_t> dialed_port_;
  std::vector<int> closed_fds_;
};

TEST(ServerImplHostDialTest, DialsHostListenerAndServesRpc) {
  zx::socket host_socket, guest_socket;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &host_socket, &guest_socket), ZX_OK);

  fbl::unique_fd host_fd, guest_fd;
  ASSERT_EQ(fdio_fd_create(host_socket.release(), host_fd.reset_and_get_address()), ZX_OK);
  ASSERT_EQ(fdio_fd_create(guest_socket.release(), guest_fd.reset_and_get_address()), ZX_OK);
  ASSERT_EQ(SetNonBlocking(host_fd), 0);
  ASSERT_EQ(SetNonBlocking(guest_fd), 0);

  ServerImpl<HostDialFakePlatform> server;
  server.platform_interface().set_stub_fd(std::move(guest_fd));
  std::thread server_thread([&] { server.Run(); });

  {
    std::unique_ptr<GuestInteractionService::Stub> stub = GuestInteractionService::NewStub(
        grpc::CreateInsecureChannelFromFd("vsock", host_fd.release()));
    grpc::ClientContext ctx;
    GetRequest request;
    request.set_source("/nonexistent");
    std::unique_ptr<grpc::ClientReader<GetResponse>> reader = stub->Get(&ctx, request);

    GetResponse response;
    EXPECT_TRUE(reader->Read(&response));
    EXPECT_EQ(response.status(), OperationStatus::SERVER_MISSING_FILE_FAILURE);
    EXPECT_FALSE(reader->Read(&response));
    grpc::Status status = reader->Finish();
    EXPECT_TRUE(status.ok()) << status.error_message();
  }

  server.Shutdown();
  server_thread.join();

  const HostDialFakePlatform& platform = server.platform_interface();
  EXPECT_EQ(platform.get_stub_fd_calls(), 1);
  EXPECT_EQ(platform.dialed_cid(), VMADDR_CID_HOST);
  EXPECT_EQ(platform.dialed_port(), static_cast<uint32_t>(GUEST_INTERACTION_PORT));
}

TEST(ServerImplHostDialTest, RunReturnsImmediatelyAfterShutdown) {
  ServerImpl<HostDialFakePlatform> server;
  server.Shutdown();
  server.Run();

  EXPECT_EQ(server.platform_interface().get_stub_fd_calls(), 0);
}

TEST(ServerImplHostDialTest, RunReturnsWhenGetStubFDFails) {
  ServerImpl<HostDialFakePlatform> server;
  server.Run();

  const HostDialFakePlatform& platform = server.platform_interface();
  EXPECT_EQ(platform.get_stub_fd_calls(), 1);
  EXPECT_EQ(platform.dialed_cid(), VMADDR_CID_HOST);
  EXPECT_EQ(platform.dialed_port(), static_cast<uint32_t>(GUEST_INTERACTION_PORT));
  EXPECT_TRUE(platform.closed_fds().empty());
}

TEST(ServerImplHostDialTest, RunClosesStubFDWhenShutdownDuringGetStubFD) {
  zx::socket host_socket, guest_socket;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &host_socket, &guest_socket), ZX_OK);

  fbl::unique_fd guest_fd;
  ASSERT_EQ(fdio_fd_create(guest_socket.release(), guest_fd.reset_and_get_address()), ZX_OK);
  const int expected_fd = guest_fd.get();

  ServerImpl<HostDialFakePlatform> server;
  server.platform_interface().set_stub_fd(std::move(guest_fd));
  server.platform_interface().set_on_get_stub_fd([&server] { server.Shutdown(); });
  server.Run();

  const HostDialFakePlatform& platform = server.platform_interface();
  EXPECT_EQ(platform.get_stub_fd_calls(), 1);
  EXPECT_EQ(platform.closed_fds(), std::vector<int>{expected_fd});
  EXPECT_EQ(host_socket.wait_one(ZX_SOCKET_PEER_CLOSED, zx::time::infinite_past(), nullptr), ZX_OK);
}

}  // namespace
