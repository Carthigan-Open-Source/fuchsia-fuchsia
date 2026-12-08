// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/syslog/cpp/macros.h>
#include <zircon/types.h>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "log_decoder.h"
#include "log_decoder_api.h"

namespace log_decoder {
namespace {

struct ScopedLogMessages {
  LogMessages messages;
  explicit ScopedLogMessages(LogMessages m) : messages(m) {}
  ScopedLogMessages(const ScopedLogMessages&) = delete;
  ScopedLogMessages& operator=(const ScopedLogMessages&) = delete;
  ~ScopedLogMessages() { fuchsia_free_log_messages(messages); }
};

fuchsia_logger::LogMessage DecodeBuffer(fuchsia_logging::LogBuffer& buffer) {
  std::span<const uint8_t> span = buffer.EndRecord();
  ZX_ASSERT(!span.empty() && span.data() != nullptr);
  ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
      span.data(), span.size(), /*expect_extended_attribution=*/false, nullptr));
  EXPECT_EQ(decoded.messages.error_str, nullptr);
  EXPECT_EQ(decoded.messages.messages.len, 1u);
  auto fidl_res = ToFidlLogMessage(*decoded.messages.messages.ptr[0]);
  EXPECT_TRUE(fidl_res.is_ok());
  return fidl_res.take_value();
}

TEST(LogDecoder, DecodesCorrectly) {
  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg("test message").WithFile(__FILE__, __LINE__).Build();
  buffer.WriteKeyValue("tag", "some tag");
  buffer.WriteKeyValue("tag", "some other tag");
  buffer.WriteKeyValue("user property", 5.2);
  std::span<const uint8_t> span = buffer.EndRecord();
  ASSERT_FALSE(span.empty());
  ASSERT_NE(span.data(), nullptr);
  ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
      span.data(), span.size(), /*expect_extended_attribution=*/false, nullptr));
  ASSERT_EQ(decoded.messages.error_str, nullptr);
  ASSERT_EQ(decoded.messages.messages.len, 1u);
  const LogMessage* raw_msg = decoded.messages.messages.ptr[0];
  ASSERT_EQ(raw_msg->tags.len, 2u);
  EXPECT_EQ(std::string_view(reinterpret_cast<const char*>(raw_msg->tags.ptr[0].ptr),
                             raw_msg->tags.ptr[0].len),
            "some tag");
  EXPECT_EQ(std::string_view(reinterpret_cast<const char*>(raw_msg->tags.ptr[1].ptr),
                             raw_msg->tags.ptr[1].len),
            "some other tag");
  ASSERT_EQ(raw_msg->kvps.len, 1u);
  EXPECT_EQ(std::string_view(reinterpret_cast<const char*>(raw_msg->kvps.ptr[0].key.ptr),
                             raw_msg->kvps.ptr[0].key.len),
            "user property");
  EXPECT_EQ(raw_msg->kvps.ptr[0].value.tag, CppValue::Tag::CPP_VALUE_FLOATING);
  EXPECT_DOUBLE_EQ(raw_msg->kvps.ptr[0].value.FLOATING._0, 5.2);
  EXPECT_EQ(
      std::string_view(reinterpret_cast<const char*>(raw_msg->message.ptr), raw_msg->message.len),
      "test message");
}

TEST(LogDecoder, DecodeInvalidBytesReturnsError) {
  const uint8_t invalid_bytes[] = {0x01, 0x02, 0x03, 0x04};
  ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
      invalid_bytes, sizeof(invalid_bytes), /*expect_extended_attribution=*/false, nullptr));
  EXPECT_NE(decoded.messages.error_str, nullptr);
  EXPECT_EQ(decoded.messages.messages.len, 0u);
}

TEST(LogDecoder, DecodesArchivistArguments) {
  constexpr char kTestMoniker[] = "some_moniker";
  constexpr char kTestUrl[] = "fuchsia-pkg://fuchsia.com/test#test.cm";
  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg("test message").WithFile("test_file", 42).Build();
  std::span<const uint8_t> span = buffer.EndRecord();
  std::vector<uint8_t> new_buffer(span.size() + 4 + 4 + 8 + ((sizeof(kTestMoniker) - 1 + 7) & ~7) +
                                  ((sizeof(kTestUrl) - 1 + 7) & ~7));
  memcpy(new_buffer.data(), span.data(), span.size());
  size_t current_offset = span.size();
  uint32_t moniker_len = sizeof(kTestMoniker) - 1;
  uint32_t url_len = sizeof(kTestUrl) - 1;
  uint64_t rolled_out_logs = 1;
  memcpy(new_buffer.data() + current_offset, &moniker_len, 4);
  current_offset += 4;
  memcpy(new_buffer.data() + current_offset, &url_len, 4);
  current_offset += 4;
  memcpy(new_buffer.data() + current_offset, &rolled_out_logs, 8);
  current_offset += 8;
  memcpy(new_buffer.data() + current_offset, kTestMoniker, moniker_len);
  current_offset += (moniker_len + 7) & ~7;
  memcpy(new_buffer.data() + current_offset, kTestUrl, url_len);
  current_offset += (url_len + 7) & ~7;

  auto messages =
      fuchsia_decode_log_messages_to_struct(new_buffer.data(), current_offset, true, nullptr);
  ASSERT_EQ(messages.messages.len, static_cast<size_t>(1));
  ASSERT_EQ(messages.messages.ptr[0]->tags.len, static_cast<size_t>(0));
  auto fidl_res = ToFidlLogMessage(*messages.messages.ptr[0]);
  ASSERT_TRUE(fidl_res.is_ok());
  auto fidl_msg = fidl_res.take_value();
  ASSERT_EQ(fidl_msg.tags().size(), 1u);
  EXPECT_EQ(fidl_msg.tags()[0], kTestMoniker);
  EXPECT_EQ(fidl_msg.msg(), "[test_file(42)] test message");
  fuchsia_free_log_messages(messages);
}

TEST(LogDecoderApi, ToFidlLogMessageMonikerTag) {
  constexpr char kTestMoniker[] = "core/network/netstack";
  constexpr char kTestUrl[] = "fuchsia-pkg://fuchsia.com/netstack#meta/netstack.cm";
  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg("hello network").WithFile("net.cc", 100).Build();
  buffer.WriteKeyValue("tag", "custom_tag");
  std::span<const uint8_t> span = buffer.EndRecord();
  std::vector<uint8_t> new_buffer(span.size() + 4 + 4 + 8 + ((sizeof(kTestMoniker) - 1 + 7) & ~7) +
                                  ((sizeof(kTestUrl) - 1 + 7) & ~7));
  memcpy(new_buffer.data(), span.data(), span.size());
  size_t current_offset = span.size();
  uint32_t moniker_len = sizeof(kTestMoniker) - 1;
  uint32_t url_len = sizeof(kTestUrl) - 1;
  uint64_t rolled_out_logs = 0;
  memcpy(new_buffer.data() + current_offset, &moniker_len, 4);
  current_offset += 4;
  memcpy(new_buffer.data() + current_offset, &url_len, 4);
  current_offset += 4;
  memcpy(new_buffer.data() + current_offset, &rolled_out_logs, 8);
  current_offset += 8;
  memcpy(new_buffer.data() + current_offset, kTestMoniker, moniker_len);
  current_offset += (moniker_len + 7) & ~7;
  memcpy(new_buffer.data() + current_offset, kTestUrl, url_len);
  current_offset += (url_len + 7) & ~7;

  auto messages =
      fuchsia_decode_log_messages_to_struct(new_buffer.data(), current_offset, true, nullptr);
  ASSERT_EQ(messages.messages.len, 1u);
  const LogMessage* raw_msg = messages.messages.ptr[0];
  EXPECT_EQ(raw_msg->tags.len, 1u);
  auto fidl_res = ToFidlLogMessage(*raw_msg);
  ASSERT_TRUE(fidl_res.is_ok());
  auto fidl_msg = fidl_res.take_value();
  ASSERT_EQ(fidl_msg.tags().size(), 2u);
  EXPECT_EQ(fidl_msg.tags()[0], "netstack");
  EXPECT_EQ(fidl_msg.tags()[1], "custom_tag");
  EXPECT_EQ(fidl_msg.msg(), "[net.cc(100)] hello network");
  fuchsia_free_log_messages(messages);
}

TEST(LogDecoderApi, ToFidlLogMessageRootMonikerOmitsDotTag) {
  constexpr char kTestMoniker[] = ".";
  constexpr char kTestUrl[] = "fuchsia-pkg://fuchsia.com/root#meta/root.cm";
  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg("hello root").WithFile("root.cc", 10).Build();
  buffer.WriteKeyValue("tag", "integration_test");
  std::span<const uint8_t> span = buffer.EndRecord();
  // Allocate a buffer large enough for the FXT log record followed by the extended attribution
  // metadata appended by Archivist: a 16-byte header (4-byte moniker length, 4-byte component URL
  // length, and 8-byte rolled-out logs count) plus the 8-byte aligned moniker and URL strings.
  std::vector<uint8_t> new_buffer(span.size() + 4 + 4 + 8 + ((sizeof(kTestMoniker) - 1 + 7) & ~7) +
                                  ((sizeof(kTestUrl) - 1 + 7) & ~7));
  // Copy the encoded FXT log record into the start of the buffer.
  memcpy(new_buffer.data(), span.data(), span.size());
  size_t current_offset = span.size();
  uint32_t moniker_len = sizeof(kTestMoniker) - 1;
  uint32_t url_len = sizeof(kTestUrl) - 1;
  uint64_t rolled_out_logs = 0;
  // Append the 16-byte extended metadata header: moniker_len, url_len, and rolled_out_logs.
  memcpy(new_buffer.data() + current_offset, &moniker_len, 4);
  current_offset += 4;
  memcpy(new_buffer.data() + current_offset, &url_len, 4);
  current_offset += 4;
  memcpy(new_buffer.data() + current_offset, &rolled_out_logs, 8);
  current_offset += 8;
  // Append the moniker and component URL strings, each padded to an 8-byte boundary.
  memcpy(new_buffer.data() + current_offset, kTestMoniker, moniker_len);
  current_offset += (moniker_len + 7) & ~7;
  memcpy(new_buffer.data() + current_offset, kTestUrl, url_len);
  current_offset += (url_len + 7) & ~7;

  auto messages =
      fuchsia_decode_log_messages_to_struct(new_buffer.data(), current_offset, true, nullptr);
  ASSERT_EQ(messages.messages.len, 1u);
  const LogMessage* raw_msg = messages.messages.ptr[0];
  auto fidl_res = ToFidlLogMessage(*raw_msg);
  ASSERT_TRUE(fidl_res.is_ok());
  auto fidl_msg = fidl_res.take_value();
  ASSERT_EQ(fidl_msg.tags().size(), 1u);
  EXPECT_EQ(fidl_msg.tags()[0], "integration_test");
  EXPECT_EQ(fidl_msg.msg(), "[root.cc(10)] hello root");
  fuchsia_free_log_messages(messages);
}

TEST(LogDecoder, HandlesInvalidInput) {
  // A simple invalid byte sequence. A valid log message would have a different structure.
  const uint8_t invalid_data[] = {0xDE, 0xAD, 0xBE, 0xEF};
  ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
      invalid_data, sizeof(invalid_data), /*expect_extended_attribution=*/true, nullptr));
  ASSERT_NE(decoded.messages.error_str, nullptr);
  ASSERT_EQ(std::string(decoded.messages.error_str),
            std::string("couldn't parse message: InvalidHeader"));
}

TEST(LogDecoderApi, ToFidlLogMessageMultipleArguments) {
  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg("test message").WithFile("test_file", 42).Build();
  buffer.WriteKeyValue("tag", "my_tag");
  buffer.WriteKeyValue("int_key", int64_t{-123});
  buffer.WriteKeyValue("uint_key", uint64_t{456});
  buffer.WriteKeyValue("double_key", 3.14);
  buffer.WriteKeyValue("neg_double", -2.5);
  buffer.WriteKeyValue("zero_double", 0.0);
  buffer.WriteKeyValue("bool_key", true);
  buffer.WriteKeyValue("bool_false", false);
  buffer.WriteKeyValue("text_key", "hello \"world\" \\ test");
  buffer.WriteKeyValue("empty_text", "");

  auto fidl_msg = DecodeBuffer(buffer);
  EXPECT_EQ(fidl_msg.severity(), static_cast<int32_t>(fuchsia_logging::LogSeverity::Info));
  ASSERT_EQ(fidl_msg.tags().size(), 1u);
  EXPECT_EQ(fidl_msg.tags()[0], "my_tag");
  EXPECT_EQ(fidl_msg.msg(),
            "[test_file(42)] test message int_key=-123 uint_key=456 double_key=3.140000 "
            "neg_double=-2.500000 zero_double=0.000000 bool_key=true bool_false=false "
            "text_key=\"hello \\\"world\\\" \\\\ test\" empty_text=\"\"");
}

TEST(LogDecoderApi, ToFidlLogMessageMessageNoFile) {
  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg("test message").Build();
  buffer.WriteKeyValue("foo", "bar");
  buffer.WriteKeyValue("num", int64_t{10});
  auto fidl_msg = DecodeBuffer(buffer);
  EXPECT_EQ(fidl_msg.msg(), "test message foo=\"bar\" num=10");
}

TEST(LogDecoderApi, ToFidlLogMessageNoArguments) {
  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg("test message").WithFile("test_file", 42).Build();
  auto fidl_msg = DecodeBuffer(buffer);
  EXPECT_EQ(fidl_msg.msg(), "[test_file(42)] test message");
}

TEST(LogDecoderApi, ToFidlLogMessageOneArgument) {
  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg("test message").WithFile("test_file", 42).Build();
  buffer.WriteKeyValue("foo", "bar");
  auto fidl_msg = DecodeBuffer(buffer);
  EXPECT_EQ(fidl_msg.msg(), "[test_file(42)] test message foo=\"bar\"");
}

TEST(LogDecoderApi, ToFidlLogMessageNoMessage) {
  fuchsia_logging::LogBufferBuilder builder0(fuchsia_logging::LogSeverity::Info);
  auto buffer0 = builder0.WithMsg("").WithFile("test_file", 42).Build();
  EXPECT_EQ(DecodeBuffer(buffer0).msg(), "[test_file(42)]");

  fuchsia_logging::LogBufferBuilder builder1(fuchsia_logging::LogSeverity::Info);
  auto buffer1 = builder1.WithMsg("").WithFile("test_file", 42).Build();
  buffer1.WriteKeyValue("key", int64_t{100});
  EXPECT_EQ(DecodeBuffer(buffer1).msg(), "[test_file(42)] key=100");

  fuchsia_logging::LogBufferBuilder builder2(fuchsia_logging::LogSeverity::Info);
  auto buffer2 = builder2.WithMsg("").WithFile("test_file", 42).Build();
  buffer2.WriteKeyValue("k1", int64_t{1});
  buffer2.WriteKeyValue("k2", int64_t{2});
  EXPECT_EQ(DecodeBuffer(buffer2).msg(), "[test_file(42)] k1=1 k2=2");
}

TEST(LogDecoderApi, ToFidlLogMessageNoMessageNoFile) {
  fuchsia_logging::LogBufferBuilder builder0(fuchsia_logging::LogSeverity::Info);
  auto buffer0 = builder0.WithMsg("").Build();
  EXPECT_EQ(DecodeBuffer(buffer0).msg(), "");

  fuchsia_logging::LogBufferBuilder builder1(fuchsia_logging::LogSeverity::Info);
  auto buffer1 = builder1.WithMsg("").Build();
  buffer1.WriteKeyValue("only_key", "val");
  EXPECT_EQ(DecodeBuffer(buffer1).msg(), "only_key=\"val\"");

  fuchsia_logging::LogBufferBuilder builder2(fuchsia_logging::LogSeverity::Info);
  auto buffer2 = builder2.WithMsg("").Build();
  buffer2.WriteKeyValue("a", int64_t{10});
  buffer2.WriteKeyValue("b", int64_t{20});
  EXPECT_EQ(DecodeBuffer(buffer2).msg(), "a=10 b=20");
}

struct ScopedMessageParser final {
  MessageParser* parser;
  ScopedMessageParser() : parser(fuchsia_new_message_parser()) {}
  ScopedMessageParser(const ScopedMessageParser&) = delete;
  ScopedMessageParser& operator=(const ScopedMessageParser&) = delete;
  ~ScopedMessageParser() { fuchsia_free_message_parser(parser); }
};

std::vector<uint8_t> WithHeaderTag(std::span<const uint8_t> span, uint32_t tag, bool is_control) {
  std::vector<uint8_t> raw(span.begin(), span.end());
  ZX_ASSERT(raw.size() >= sizeof(uint64_t));
  uint64_t header = 0;
  memcpy(&header, raw.data(), sizeof(header));
  constexpr uint64_t kTagMask = 0xFFFFFFFFULL << 16;
  uint32_t full_tag = is_control ? (tag | (1u << 31)) : (tag & ~(1u << 31));
  header = (header & ~kTagMask) | (static_cast<uint64_t>(full_tag) << 16);
  memcpy(raw.data(), &header, sizeof(header));
  return raw;
}

TEST(LogDecoderApi, MessageParserCachesMonikerTagAcrossMessages) {
  ScopedMessageParser parser;
  constexpr uint32_t kTagId = 7;

  fuchsia_logging::LogBufferBuilder manifest_builder(fuchsia_logging::LogSeverity::Info);
  auto manifest_buffer = manifest_builder.Build();
  manifest_buffer.WriteKeyValue("moniker", "core/network/netstack");
  manifest_buffer.WriteKeyValue("url", "fuchsia-pkg://fuchsia.com/netstack#meta/netstack.cm");
  std::vector<uint8_t> manifest_raw =
      WithHeaderTag(manifest_buffer.EndRecord(), kTagId, /*is_control=*/true);

  {
    ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
        manifest_raw.data(), manifest_raw.size(), /*expect_extended_attribution=*/false,
        parser.parser));
    ASSERT_EQ(decoded.messages.error_str, nullptr);
    ASSERT_EQ(decoded.messages.messages.len, 0u);
  }

  fuchsia_logging::LogBufferBuilder log_builder1(fuchsia_logging::LogSeverity::Info);
  auto log_buffer1 = log_builder1.WithMsg("first message").Build();
  log_buffer1.WriteKeyValue("tag", "custom_tag");
  std::vector<uint8_t> log_raw1 =
      WithHeaderTag(log_buffer1.EndRecord(), kTagId, /*is_control=*/false);

  {
    ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
        log_raw1.data(), log_raw1.size(), /*expect_extended_attribution=*/false, parser.parser));
    ASSERT_EQ(decoded.messages.error_str, nullptr);
    ASSERT_EQ(decoded.messages.messages.len, 1u);
    const LogMessage* raw_msg = decoded.messages.messages.ptr[0];
    EXPECT_EQ(std::string_view(reinterpret_cast<const char*>(raw_msg->moniker_tag.ptr),
                               raw_msg->moniker_tag.len),
              "netstack");
    auto fidl_res = ToFidlLogMessage(*raw_msg);
    ASSERT_TRUE(fidl_res.is_ok());
    auto fidl_msg = fidl_res.take_value();
    ASSERT_EQ(fidl_msg.tags().size(), 2u);
    EXPECT_EQ(fidl_msg.tags()[0], "netstack");
    EXPECT_EQ(fidl_msg.tags()[1], "custom_tag");
  }

  fuchsia_logging::LogBufferBuilder log_builder2(fuchsia_logging::LogSeverity::Info);
  auto log_buffer2 = log_builder2.WithMsg("second message").Build();
  log_buffer2.WriteKeyValue("tag", "netstack");
  std::vector<uint8_t> log_raw2 =
      WithHeaderTag(log_buffer2.EndRecord(), kTagId, /*is_control=*/false);

  {
    ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
        log_raw2.data(), log_raw2.size(), /*expect_extended_attribution=*/false, parser.parser));
    ASSERT_EQ(decoded.messages.error_str, nullptr);
    ASSERT_EQ(decoded.messages.messages.len, 1u);
    const LogMessage* raw_msg = decoded.messages.messages.ptr[0];
    EXPECT_EQ(std::string_view(reinterpret_cast<const char*>(raw_msg->moniker_tag.ptr),
                               raw_msg->moniker_tag.len),
              "netstack");
    auto fidl_res = ToFidlLogMessage(*raw_msg);
    ASSERT_TRUE(fidl_res.is_ok());
    auto fidl_msg = fidl_res.take_value();
    ASSERT_EQ(fidl_msg.tags().size(), 1u);
    EXPECT_EQ(fidl_msg.tags()[0], "netstack");
  }
}

TEST(LogDecoderApi, MessageParserRootMonikerOmitsDotTag) {
  ScopedMessageParser parser;
  constexpr uint32_t kTagId = 3;

  fuchsia_logging::LogBufferBuilder manifest_builder(fuchsia_logging::LogSeverity::Info);
  auto manifest_buffer = manifest_builder.Build();
  manifest_buffer.WriteKeyValue("moniker", ".");
  manifest_buffer.WriteKeyValue("url", "fuchsia-pkg://fuchsia.com/root#meta/root.cm");
  std::vector<uint8_t> manifest_raw =
      WithHeaderTag(manifest_buffer.EndRecord(), kTagId, /*is_control=*/true);

  {
    ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
        manifest_raw.data(), manifest_raw.size(), /*expect_extended_attribution=*/false,
        parser.parser));
    ASSERT_EQ(decoded.messages.error_str, nullptr);
    ASSERT_EQ(decoded.messages.messages.len, 0u);
  }

  fuchsia_logging::LogBufferBuilder log_builder(fuchsia_logging::LogSeverity::Info);
  auto log_buffer = log_builder.WithMsg("hello root").Build();
  log_buffer.WriteKeyValue("tag", "integration_test");
  std::vector<uint8_t> log_raw =
      WithHeaderTag(log_buffer.EndRecord(), kTagId, /*is_control=*/false);

  ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
      log_raw.data(), log_raw.size(), /*expect_extended_attribution=*/false, parser.parser));
  ASSERT_EQ(decoded.messages.error_str, nullptr);
  ASSERT_EQ(decoded.messages.messages.len, 1u);
  const LogMessage* raw_msg = decoded.messages.messages.ptr[0];
  EXPECT_EQ(raw_msg->moniker_tag.len, 0u);
  auto fidl_res = ToFidlLogMessage(*raw_msg);
  ASSERT_TRUE(fidl_res.is_ok());
  auto fidl_msg = fidl_res.take_value();
  ASSERT_EQ(fidl_msg.tags().size(), 1u);
  EXPECT_EQ(fidl_msg.tags()[0], "integration_test");
}

// Builds an INFO FXT log record containing `tags`, appends an extended-attribution trailer
// (`[u32 moniker_len][u32 url_len][u64 rolled_out_logs][padded moniker][padded url]`, with
// 8-byte-padded strings matching `ffi_from_extended_record`), decodes it via
// `fuchsia_decode_log_messages_to_struct`, and converts the result with `ToFidlLogMessage`.
fuchsia_logger::LogMessage DecodeWithExtendedAttribution(std::string_view moniker,
                                                         std::string_view url,
                                                         const std::vector<std::string>& tags) {
  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg("test message").Build();
  for (const auto& tag : tags) {
    buffer.WriteKeyValue("tag", tag);
  }
  std::span<const uint8_t> span = buffer.EndRecord();
  const size_t moniker_padded = (moniker.size() + 7) & ~size_t{7};
  const size_t url_padded = (url.size() + 7) & ~size_t{7};
  std::vector<uint8_t> raw(span.size() + 4 + 4 + 8 + moniker_padded + url_padded);
  memcpy(raw.data(), span.data(), span.size());
  size_t offset = span.size();
  uint32_t moniker_len = static_cast<uint32_t>(moniker.size());
  uint32_t url_len = static_cast<uint32_t>(url.size());
  uint64_t rolled_out_logs = 0;
  memcpy(raw.data() + offset, &moniker_len, sizeof(moniker_len));
  offset += sizeof(moniker_len);
  memcpy(raw.data() + offset, &url_len, sizeof(url_len));
  offset += sizeof(url_len);
  memcpy(raw.data() + offset, &rolled_out_logs, sizeof(rolled_out_logs));
  offset += sizeof(rolled_out_logs);
  if (!moniker.empty()) {
    memcpy(raw.data() + offset, moniker.data(), moniker.size());
  }
  offset += moniker_padded;
  if (!url.empty()) {
    memcpy(raw.data() + offset, url.data(), url.size());
  }
  offset += url_padded;

  ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
      raw.data(), offset, /*expect_extended_attribution=*/true, nullptr));
  EXPECT_EQ(decoded.messages.error_str, nullptr);
  EXPECT_EQ(decoded.messages.messages.len, 1u);
  ZX_ASSERT(decoded.messages.error_str == nullptr && decoded.messages.messages.len == 1u);
  auto fidl_res = ToFidlLogMessage(*decoded.messages.messages.ptr[0]);
  EXPECT_TRUE(fidl_res.is_ok());
  return fidl_res.take_value();
}

CppString MakeCppString(std::string_view s) {
  return CppString{
      .len = s.size(),
      .ptr = reinterpret_cast<const uint8_t*>(s.data()),
  };
}

TEST(LogDecoderApi, ToFidlLogMessageDeduplicatesMonikerCmTag) {
  constexpr std::string_view kMoniker = "bootstrap/driver_manager";
  constexpr std::string_view kUrl = "fuchsia-boot:///driver_manager#meta/driver_manager.cm";

  EXPECT_EQ(DecodeWithExtendedAttribution(kMoniker, kUrl, {"driver_manager.cm"}).tags(),
            (std::vector<std::string>{"driver_manager"}));
  EXPECT_EQ(
      DecodeWithExtendedAttribution(kMoniker, kUrl, {"driver_manager.cm", "usb", "hid"}).tags(),
      (std::vector<std::string>{"driver_manager", "usb", "hid"}));
  EXPECT_EQ(
      DecodeWithExtendedAttribution(kMoniker, kUrl, {"usb", "driver_manager.cm", "hid"}).tags(),
      (std::vector<std::string>{"driver_manager", "usb", "hid"}));
  EXPECT_EQ(
      DecodeWithExtendedAttribution(kMoniker, kUrl, {"driver_manager", "driver_manager.cm"}).tags(),
      (std::vector<std::string>{"driver_manager"}));
  EXPECT_EQ(
      DecodeWithExtendedAttribution(kMoniker, kUrl, {"driver_manager.cm", "driver_manager"}).tags(),
      (std::vector<std::string>{"driver_manager"}));
  EXPECT_EQ(
      DecodeWithExtendedAttribution(kMoniker, kUrl, {"usb", "driver_manager", "driver_manager.cm"})
          .tags(),
      (std::vector<std::string>{"usb", "driver_manager"}));
}

TEST(LogDecoderApi, ToFidlLogMessagePreservesNonMatchingCmTags) {
  EXPECT_EQ(DecodeWithExtendedAttribution("bootstrap/other", "fuchsia-boot:///other#meta/other.cm",
                                          {"driver_manager.cm"})
                .tags(),
            (std::vector<std::string>{"other", "driver_manager.cm"}));

  EXPECT_EQ(DecodeWithExtendedAttribution(
                "bootstrap/driver_manager", "fuchsia-boot:///driver_manager#meta/driver_manager.cm",
                {"driver_manager.cm.cm", "my_driver_manager.cm", "driver_manager_v2.cm"})
                .tags(),
            (std::vector<std::string>{"driver_manager", "driver_manager.cm.cm",
                                      "my_driver_manager.cm", "driver_manager_v2.cm"}));

  EXPECT_EQ(DecodeWithExtendedAttribution(".", "fuchsia-pkg://fuchsia.com/root#meta/root.cm",
                                          {"driver_manager.cm"})
                .tags(),
            (std::vector<std::string>{"driver_manager.cm"}));

  {
    fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
    auto buffer = builder.WithMsg("unattributed").Build();
    buffer.WriteKeyValue("tag", "driver_manager.cm");
    EXPECT_EQ(DecodeBuffer(buffer).tags(), (std::vector<std::string>{"driver_manager.cm"}));
  }

  {
    fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
    auto buffer = builder.WithMsg("unattributed dot cm").Build();
    buffer.WriteKeyValue("tag", ".cm");
    EXPECT_EQ(DecodeBuffer(buffer).tags(), (std::vector<std::string>{".cm"}));
  }

  {
    const CppString dot_tags[] = {MakeCppString("..cm"), MakeCppString("driver_manager.cm")};
    LogMessage raw_dot_msg{
        .severity = static_cast<uint8_t>(fuchsia_logging::LogSeverity::Info),
        .tags = {.len = std::size(dot_tags), .ptr = dot_tags},
        .pid = 0,
        .tid = 0,
        .dropped = 0,
        .message = MakeCppString("root dot"),
        .file = {.len = 0, .ptr = nullptr},
        .line = 0,
        .moniker_tag = MakeCppString("."),
        .kvps = {.len = 0, .ptr = nullptr},
        .timestamp = 0,
    };
    auto fidl_res = ToFidlLogMessage(raw_dot_msg);
    ASSERT_TRUE(fidl_res.is_ok());
    EXPECT_EQ(fidl_res.take_value().tags(),
              (std::vector<std::string>{"..cm", "driver_manager.cm"}));
  }
}

TEST(LogDecoderApi, ToFidlLogMessageDeduplicatesRepeatedTags) {
  EXPECT_EQ(DecodeWithExtendedAttribution("core/network/netstack",
                                          "fuchsia-pkg://fuchsia.com/netstack#meta/netstack.cm",
                                          {"netstack", "custom", "netstack", "custom"})
                .tags(),
            (std::vector<std::string>{"netstack", "custom"}));

  EXPECT_EQ(
      DecodeWithExtendedAttribution("core/comp", "fuchsia-pkg://fuchsia.com/comp#meta/comp.cm",
                                    {"alpha", "beta", "alpha"})
          .tags(),
      (std::vector<std::string>{"comp", "alpha", "beta"}));

  fuchsia_logging::LogBufferBuilder builder(fuchsia_logging::LogSeverity::Info);
  auto buffer = builder.WithMsg("unattributed duplicates").Build();
  buffer.WriteKeyValue("tag", "dup");
  buffer.WriteKeyValue("tag", "other");
  buffer.WriteKeyValue("tag", "dup");
  EXPECT_EQ(DecodeBuffer(buffer).tags(), (std::vector<std::string>{"dup", "other"}));
}

TEST(LogDecoderApi, MessageParserDeduplicatesMonikerCmTagAcrossMessages) {
  ScopedMessageParser parser;
  constexpr uint32_t kTagId = 9;

  fuchsia_logging::LogBufferBuilder manifest_builder(fuchsia_logging::LogSeverity::Info);
  auto manifest_buffer = manifest_builder.Build();
  manifest_buffer.WriteKeyValue("moniker", "bootstrap/driver_manager");
  manifest_buffer.WriteKeyValue("url", "fuchsia-boot:///driver_manager#meta/driver_manager.cm");
  std::vector<uint8_t> manifest_raw =
      WithHeaderTag(manifest_buffer.EndRecord(), kTagId, /*is_control=*/true);

  {
    ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
        manifest_raw.data(), manifest_raw.size(), /*expect_extended_attribution=*/false,
        parser.parser));
    ASSERT_EQ(decoded.messages.error_str, nullptr);
    ASSERT_EQ(decoded.messages.messages.len, 0u);
  }

  fuchsia_logging::LogBufferBuilder log_builder1(fuchsia_logging::LogSeverity::Info);
  auto log_buffer1 = log_builder1.WithMsg("driver_manager log").Build();
  log_buffer1.WriteKeyValue("tag", "driver_manager.cm");
  std::vector<uint8_t> log_raw1 =
      WithHeaderTag(log_buffer1.EndRecord(), kTagId, /*is_control=*/false);

  {
    ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
        log_raw1.data(), log_raw1.size(), /*expect_extended_attribution=*/false, parser.parser));
    ASSERT_EQ(decoded.messages.error_str, nullptr);
    ASSERT_EQ(decoded.messages.messages.len, 1u);
    const LogMessage* raw_msg = decoded.messages.messages.ptr[0];
    EXPECT_EQ(std::string_view(reinterpret_cast<const char*>(raw_msg->moniker_tag.ptr),
                               raw_msg->moniker_tag.len),
              "driver_manager");
    auto fidl_res = ToFidlLogMessage(*raw_msg);
    ASSERT_TRUE(fidl_res.is_ok());
    EXPECT_EQ(fidl_res.take_value().tags(), (std::vector<std::string>{"driver_manager"}));
  }

  fuchsia_logging::LogBufferBuilder log_builder2(fuchsia_logging::LogSeverity::Info);
  auto log_buffer2 = log_builder2.WithMsg("driver_manager extra tags").Build();
  log_buffer2.WriteKeyValue("tag", "driver_manager.cm");
  log_buffer2.WriteKeyValue("tag", "usb");
  log_buffer2.WriteKeyValue("tag", "usb");
  std::vector<uint8_t> log_raw2 =
      WithHeaderTag(log_buffer2.EndRecord(), kTagId, /*is_control=*/false);

  {
    ScopedLogMessages decoded(fuchsia_decode_log_messages_to_struct(
        log_raw2.data(), log_raw2.size(), /*expect_extended_attribution=*/false, parser.parser));
    ASSERT_EQ(decoded.messages.error_str, nullptr);
    ASSERT_EQ(decoded.messages.messages.len, 1u);
    auto fidl_res = ToFidlLogMessage(*decoded.messages.messages.ptr[0]);
    ASSERT_TRUE(fidl_res.is_ok());
    EXPECT_EQ(fidl_res.take_value().tags(), (std::vector<std::string>{"driver_manager", "usb"}));
  }
}

}  // namespace
}  // namespace log_decoder
