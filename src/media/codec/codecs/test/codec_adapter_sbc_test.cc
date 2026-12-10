// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.media/cpp/fidl.h>
#include <oi_codec_sbc.h>
#include <oi_status.h>

#include <array>
#include <cstdint>
#include <cstring>
#include <memory>
#include <mutex>
#include <span>
#include <string>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/media/codec/codecs/sw/sbc/codec_adapter_sbc_decoder.h"
#include "src/media/codec/codecs/sw/sbc/codec_adapter_sbc_encoder.h"
#include "src/media/codec/codecs/test/test_codec_packets.h"
#include "src/media/codec/codecs/test/test_fake_codec_adapter_events.h"

namespace {

constexpr size_t kUnpaddedMsbcFrameBytes = 57;
constexpr size_t kScoPaddedMsbcFrameBytes = 58;
constexpr size_t kH2ScoPacketBytes = 60;
constexpr size_t kMsbcPcmBatchBytes = 240;  // 15 blocks * 8 subbands * 2 bytes/sample
constexpr uint8_t kMsbcSyncword = 0xAD;

fuchsia_media::FormatDetails MakeValidSbcDecoderFormatDetails() {
  SbcCodecInfo codec_info = {
      .sampling_frequency = kSbcSamplingFrequency44100Hz,
      .channel_mode = kSbcChannelModeJointStereo,
      .block_length = 0b0001,     // 16 blocks
      .subbands = 0b01,           // 8 subbands
      .allocation_method = 0b01,  // Loudness
      .min_bitpool_value = 2,
      .max_bitpool_value = 53,
  };
  std::vector<uint8_t> oob_bytes(sizeof(SbcCodecInfo));
  std::memcpy(oob_bytes.data(), &codec_info, sizeof(SbcCodecInfo));

  fuchsia_media::FormatDetails format_details;
  format_details.format_details_version_ordinal() = 0;
  format_details.mime_type() = "audio/sbc";
  format_details.oob_bytes() = std::move(oob_bytes);
  return format_details;
}

fuchsia_media::FormatDetails MakeValidMsbcDecoderFormatDetails() {
  // Matches bt-hfp CodecId::MSBC::oob_bytes(): 16 kHz, Mono, 16 blocks, 8 subbands, Loudness,
  // bitpool 26.
  SbcCodecInfo codec_info = {
      .sampling_frequency = kSbcSamplingFrequency16000Hz,
      .channel_mode = kSbcChannelModeMono,
      .block_length = 0b0001,     // 16 blocks
      .subbands = 0b01,           // 8 subbands
      .allocation_method = 0b01,  // Loudness
      .min_bitpool_value = 26,
      .max_bitpool_value = 26,
  };
  std::vector<uint8_t> oob_bytes(sizeof(SbcCodecInfo));
  std::memcpy(oob_bytes.data(), &codec_info, sizeof(SbcCodecInfo));

  fuchsia_media::FormatDetails format_details;
  format_details.format_details_version_ordinal() = 0;
  format_details.mime_type() = "audio/msbc";
  format_details.oob_bytes() = std::move(oob_bytes);
  return format_details;
}

fuchsia_media::FormatDetails MakeValidMsbcEncoderFormatDetails() {
  fuchsia_media::PcmFormat2 pcm;
  pcm.pcm_mode() = fuchsia_media::AudioPcmMode2::kLinear;
  pcm.bits_per_sample() = 16;
  pcm.frames_per_second() = 16000;
  pcm.channel_map() = {fuchsia_media::AudioChannelId2::kFl};

  fuchsia_media::FormatDetails format_details;
  format_details.format_details_version_ordinal() = 0;
  format_details.pcm_format() = std::move(pcm);
  format_details.encoder_settings() =
      fuchsia_media::EncoderSettings::WithMsbc(fuchsia_media::MSbcEncoderSettings{});
  return format_details;
}

// Encodes one 15-block * 8-subband = 120-sample (240-byte) 16 kHz mono PCM frame into a 57-byte
// mSBC frame (starting with OI_SBC_MSBC_SYNCWORD = 0xAD).
std::vector<uint8_t> EncodeSingleMsbcFrame() {
  std::mutex lock;
  FakeCodecAdapterEvents events;
  CodecAdapterSbcEncoder encoder(lock, &events);

  auto format_details = MakeValidMsbcEncoderFormatDetails();
  encoder.CoreCodecInit(std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  ZX_ASSERT(events.fail_codec_count() == 0u);

  auto output_buffers = Buffers({512});
  auto output_packets = Packets(1);
  encoder.CoreCodecAddBuffer(kOutputPort, output_buffers.ptr(0));
  output_packets.ptr(0)->SetIsNew(false);
  encoder.CoreCodecRecycleOutputPacket(output_packets.ptr(0));

  encoder.CoreCodecStartStream();
  encoder.CoreCodecQueueInputFormatDetails(
      std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  events.WaitForOutputConstraintsChangeCount(1);
  encoder.CoreCodecMidStreamOutputBufferReConfigFinish();

  auto input_buffers = Buffers({kMsbcPcmBatchBytes});
  std::memset(input_buffers.ptr(0)->base(), 0, kMsbcPcmBatchBytes);
  auto input_packets = Packets(1);
  CodecPacket* input_packet = input_packets.ptr(0);
  input_packet->SetBuffer(input_buffers.ptr(0));
  input_packet->SetStartOffset(0);
  input_packet->SetValidLengthBytes(kMsbcPcmBatchBytes);

  encoder.CoreCodecQueueInputPacket(input_packet);
  encoder.CoreCodecQueueInputEndOfStream();
  events.WaitForOutputEosCount(1);
  ZX_ASSERT(events.fail_codec_count() == 0u);
  ZX_ASSERT(events.output_packet_count() == 1u);

  CodecPacket* out_packet = output_packets.ptr(0);
  ZX_ASSERT(out_packet->valid_length_bytes() == kUnpaddedMsbcFrameBytes);
  const uint8_t* begin = out_packet->buffer()->base() + out_packet->start_offset();
  std::vector<uint8_t> msbc_frame(begin, begin + out_packet->valid_length_bytes());
  ZX_ASSERT(msbc_frame[0] == kMsbcSyncword);
  encoder.CoreCodecStopStream();
  return msbc_frame;
}

OI_STATUS InitMsbcDecoder(OI_CODEC_SBC_DECODER_CONTEXT* context,
                          OI_CODEC_SBC_CODEC_DATA_MONO* context_data) {
  // `OI_CODEC_SBC_DecoderReset` zeroes `*context` and sets `context->common.filterBuffer` pointers
  // into `context_data->data`, but does not zero `context_data->data` itself. Zero the synthesis
  // history buffer before resetting so the first synthesis window does not read uninitialized stack
  // bytes (`0xAA` under `-ftrivial-auto-var-init=pattern`).
  std::memset(context_data, 0, sizeof(*context_data));
  OI_STATUS status =
      OI_CODEC_SBC_DecoderReset(context, context_data->data, sizeof(context_data->data),
                                /*maxChannels=*/1, /*pcmStride=*/1, /*enhanced=*/false);
  if (!OI_SUCCESS(status)) {
    return status;
  }
  return OI_CODEC_SBC_DecoderConfigureMSbc(context);
}

void ExpectMsbcStreamDecodesCleanly(std::span<const uint8_t> stream, size_t expected_frames) {
  OI_CODEC_SBC_DECODER_CONTEXT context{};
  OI_CODEC_SBC_CODEC_DATA_MONO context_data{};
  ASSERT_EQ(InitMsbcDecoder(&context, &context_data), OI_OK);

  // Copy into an exact-sized heap vector so ASan enforces a tight upper redzone at `stream.size()`.
  std::vector<uint8_t> exact_buffer(stream.begin(), stream.end());
  const OI_BYTE* frame_ptr = exact_buffer.data();
  uint32_t bytes_left = static_cast<uint32_t>(exact_buffer.size());
  int16_t pcm_out[SBC_MAX_SAMPLES_PER_FRAME * SBC_MAX_CHANNELS];

  size_t decoded_frames = 0;
  while (bytes_left > 0) {
    const OI_BYTE* const prev_ptr = frame_ptr;
    uint32_t pcm_bytes = sizeof(pcm_out);
    ASSERT_EQ(OI_CODEC_SBC_DecodeFrame(&context, &frame_ptr, &bytes_left, pcm_out, &pcm_bytes),
              OI_OK);
    EXPECT_EQ(pcm_bytes, kMsbcPcmBatchBytes);
    ASSERT_GT(frame_ptr, prev_ptr);
    ASSERT_LE(frame_ptr, exact_buffer.data() + exact_buffer.size());
    ASSERT_EQ(static_cast<size_t>(frame_ptr - exact_buffer.data()) + bytes_left,
              exact_buffer.size());
    ++decoded_frames;
  }
  EXPECT_EQ(decoded_frames, expected_frames);
  EXPECT_EQ(frame_ptr, exact_buffer.data() + exact_buffer.size());
  EXPECT_EQ(bytes_left, 0u);
}

fuchsia_media::FormatDetails MakeValidSbcEncoderFormatDetails() {
  fuchsia_media::PcmFormat2 pcm;
  pcm.pcm_mode() = fuchsia_media::AudioPcmMode2::kLinear;
  pcm.bits_per_sample() = 16;
  pcm.frames_per_second() = 44100;
  pcm.channel_map() = {fuchsia_media::AudioChannelId2::kFl, fuchsia_media::AudioChannelId2::kFr};

  fuchsia_media::SbcEncoderSettings sbc_settings;
  sbc_settings.sub_bands() = fuchsia_media::SbcSubBands::kSubBands8;
  sbc_settings.block_count() = fuchsia_media::SbcBlockCount::kBlockCount16;
  sbc_settings.allocation() = fuchsia_media::SbcAllocation::kAllocLoudness;
  sbc_settings.channel_mode() = fuchsia_media::SbcChannelMode::kJointStereo;
  sbc_settings.bit_pool() = 53;

  fuchsia_media::FormatDetails format_details;
  format_details.format_details_version_ordinal() = 0;
  format_details.pcm_format() = std::move(pcm);
  format_details.encoder_settings() = fuchsia_media::EncoderSettings::WithSbc(sbc_settings);
  return format_details;
}

TEST(CodecAdapterSbcDecoderTest, EmptyStreamEndOfStreamAndPostStopOutputConstraints) {
  std::mutex lock;
  FakeCodecAdapterEvents events;
  CodecAdapterSbcDecoder decoder(lock, &events);

  auto format_details = MakeValidSbcDecoderFormatDetails();
  decoder.CoreCodecInit(std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  ASSERT_EQ(events.fail_codec_count(), 0u);

  // Stream 1: Queue EndOfStream immediately without any FormatDetails or Packet.
  decoder.CoreCodecStartStream();
  decoder.CoreCodecQueueInputEndOfStream();
  events.WaitForOutputEosCount(1);
  EXPECT_EQ(events.fail_codec_count(), 0u);
  EXPECT_EQ(events.output_eos_count(), 1u);
  decoder.CoreCodecStopStream();

  // Stream 2: Queue FormatDetails so CreateContext caches min_output_buffer_size_, then stop
  // stream (which resets context_ in CleanUpAfterStream()).
  decoder.CoreCodecStartStream();
  decoder.CoreCodecQueueInputFormatDetails(
      std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  events.WaitForOutputConstraintsChangeCount(1);
  decoder.CoreCodecMidStreamOutputBufferReConfigFinish();
  EXPECT_EQ(events.fail_codec_count(), 0u);
  decoder.CoreCodecStopStream();

  // Between streams: CoreCodecGetBufferCollectionConstraints3(kOutputPort) must succeed even
  // though context_ was reset by CleanUpAfterStream().
  auto constraints_result = decoder.CoreCodecGetBufferCollectionConstraints3(kOutputPort);
  ASSERT_TRUE(constraints_result.has_value());
  const auto& constraints = constraints_result->constraints;
  ASSERT_TRUE(constraints.buffer_memory_constraints().has_value());
  // (16 bits / 8) * SBC_MAX_SAMPLES_PER_FRAME (128) * SBC_MAX_CHANNELS (2) = 512 bytes.
  EXPECT_EQ(constraints.buffer_memory_constraints()->min_size_bytes(), 512u);

  // Stream 3: Queue EndOfStream without FormatDetails or Packet after a configured stream.
  decoder.CoreCodecStartStream();
  decoder.CoreCodecQueueInputEndOfStream();
  events.WaitForOutputEosCount(2);
  EXPECT_EQ(events.fail_codec_count(), 0u);
  EXPECT_EQ(events.output_eos_count(), 2u);
  EXPECT_EQ(events.output_packet_count(), 0u);
  decoder.CoreCodecStopStream();
}

TEST(CodecAdapterSbcDecoderTest, MsbcEmptyStreamEndOfStreamDecodeAndPostStopOutputConstraints) {
  std::vector<uint8_t> msbc_frame = EncodeSingleMsbcFrame();
  ASSERT_EQ(msbc_frame.size(), kUnpaddedMsbcFrameBytes);
  ASSERT_EQ(msbc_frame[0], kMsbcSyncword);

  std::mutex lock;
  FakeCodecAdapterEvents events;
  CodecAdapterSbcDecoder decoder(lock, &events);

  auto format_details = MakeValidMsbcDecoderFormatDetails();
  decoder.CoreCodecInit(std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  ASSERT_EQ(events.fail_codec_count(), 0u);

  // Stream 1: Queue EndOfStream immediately without any FormatDetails or Packet.
  decoder.CoreCodecStartStream();
  decoder.CoreCodecQueueInputEndOfStream();
  events.WaitForOutputEosCount(1);
  EXPECT_EQ(events.fail_codec_count(), 0u);
  EXPECT_EQ(events.output_eos_count(), 1u);
  decoder.CoreCodecStopStream();

  // Stream 2: Queue "audio/msbc" FormatDetails, decode one 58-byte SCO-padded mSBC frame (57-byte
  // mSBC frame + 1 zero padding byte), and verify OI_CODEC_SBC_DecoderConfigureMSbc() ran (plain
  // SBC mode would reject syncword 0xAD with OI_CODEC_SBC_NO_SYNCWORD).
  auto output_buffers = Buffers({512});
  auto output_packets = Packets(1);
  decoder.CoreCodecAddBuffer(kOutputPort, output_buffers.ptr(0));
  output_packets.ptr(0)->SetIsNew(false);
  decoder.CoreCodecRecycleOutputPacket(output_packets.ptr(0));

  decoder.CoreCodecStartStream();
  decoder.CoreCodecQueueInputFormatDetails(
      std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  events.WaitForOutputConstraintsChangeCount(1);
  decoder.CoreCodecMidStreamOutputBufferReConfigFinish();
  EXPECT_EQ(events.fail_codec_count(), 0u);

  auto input_buffers = Buffers({kScoPaddedMsbcFrameBytes});
  std::memcpy(input_buffers.ptr(0)->base(), msbc_frame.data(), msbc_frame.size());
  input_buffers.ptr(0)->base()[msbc_frame.size()] = 0;  // 1-byte SCO padding

  auto input_packets = Packets(1);
  CodecPacket* input_packet = input_packets.ptr(0);
  input_packet->SetBuffer(input_buffers.ptr(0));
  input_packet->SetStartOffset(0);
  input_packet->SetValidLengthBytes(kScoPaddedMsbcFrameBytes);

  decoder.CoreCodecQueueInputPacket(input_packet);
  decoder.CoreCodecQueueInputEndOfStream();
  events.WaitForOutputEosCount(2);
  EXPECT_EQ(events.fail_codec_count(), 0u);
  EXPECT_EQ(events.output_packet_count(), 1u);
  // 15 blocks * 8 subbands * 1 channel * 2 bytes/sample = 240 bytes of PCM output.
  EXPECT_EQ(output_packets.ptr(0)->valid_length_bytes(), kMsbcPcmBatchBytes);
  decoder.CoreCodecRecycleOutputPacket(output_packets.ptr(0));
  decoder.CoreCodecStopStream();

  // Between streams: CoreCodecGetBufferCollectionConstraints3(kOutputPort) must succeed even
  // though context_ was reset by CleanUpAfterStream().
  auto constraints_result = decoder.CoreCodecGetBufferCollectionConstraints3(kOutputPort);
  ASSERT_TRUE(constraints_result.has_value());
  const auto& constraints = constraints_result->constraints;
  ASSERT_TRUE(constraints.buffer_memory_constraints().has_value());
  // (16 bits / 8) * SBC_MAX_SAMPLES_PER_FRAME (128) * SBC_MAX_CHANNELS (2) = 512 bytes.
  EXPECT_EQ(constraints.buffer_memory_constraints()->min_size_bytes(), 512u);

  // Stream 3: Queue EndOfStream without FormatDetails or Packet after a configured stream.
  decoder.CoreCodecStartStream();
  decoder.CoreCodecQueueInputEndOfStream();
  events.WaitForOutputEosCount(3);
  EXPECT_EQ(events.fail_codec_count(), 0u);
  EXPECT_EQ(events.output_eos_count(), 3u);
  EXPECT_EQ(events.output_packet_count(), 1u);
  decoder.CoreCodecStopStream();
}

TEST(CodecAdapterSbcDecoderTest, MsbcDecodeRequiresPaddingAndKeepsBytesLeftInSync) {
  const std::vector<uint8_t> msbc_frame = EncodeSingleMsbcFrame();

  std::mutex lock;
  FakeCodecAdapterEvents events;
  CodecAdapterSbcDecoder decoder(lock, &events);

  auto format_details = MakeValidMsbcDecoderFormatDetails();
  decoder.CoreCodecInit(std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  ASSERT_EQ(events.fail_codec_count(), 0u);

  // Supply exactly 2 free output buffers/packets (matching the two 480-byte packets produced by
  // input packet 1) so any extra CurrentOutputBlock() call on the trailing 57-byte unpadded packet
  // would stall before EndOfStream completes.
  TestBuffers output_buffers = Buffers({512, 512});
  TestPackets output_packets = Packets(2);
  for (size_t i = 0; i < 2; ++i) {
    decoder.CoreCodecAddBuffer(kOutputPort, output_buffers.ptr(i));
    output_packets.ptr(i)->SetIsNew(false);
    decoder.CoreCodecRecycleOutputPacket(output_packets.ptr(i));
  }

  decoder.CoreCodecStartStream();
  decoder.CoreCodecQueueInputFormatDetails(
      std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  events.WaitForOutputConstraintsChangeCount(1);
  decoder.CoreCodecMidStreamOutputBufferReConfigFinish();
  EXPECT_EQ(events.fail_codec_count(), 0u);

  TestBuffers input_buffers = Buffers({
      kUnpaddedMsbcFrameBytes,
      4 * kScoPaddedMsbcFrameBytes,
      kUnpaddedMsbcFrameBytes,
  });

  // Input packet 0: single unpadded 57-byte mSBC frame (missing trailing 1-byte SCO padding).
  // DecodeInput must skip it before calling OI_CODEC_SBC_DecodeFrame, leaving the stream healthy
  // and both free output packets available for packet 1.
  std::memcpy(input_buffers.ptr(0)->base(), msbc_frame.data(), msbc_frame.size());

  // Input packet 1: four 58-byte SCO-padded mSBC frames (232 bytes -> two 480-byte output packets),
  // testing 0x00, 0xFF, and noisy 0xAD (OI_SBC_MSBC_SYNCWORD) padding both between frames and on
  // the final frame.
  static constexpr std::array<uint8_t, 4> kPadBytes = {0x00, 0xFF, kMsbcSyncword, kMsbcSyncword};
  for (size_t i = 0; i < kPadBytes.size(); ++i) {
    uint8_t* dst = input_buffers.ptr(1)->base() + (i * kScoPaddedMsbcFrameBytes);
    std::memcpy(dst, msbc_frame.data(), msbc_frame.size());
    dst[msbc_frame.size()] = kPadBytes[i];
  }

  // Input packet 2: 57-byte unpadded mSBC frame (kScoPaddedMsbcFrameBytes - 1) queued when zero
  // free output packets remain; DecodeInput must ignore it without blocking in
  // CurrentOutputBlock().
  std::memcpy(input_buffers.ptr(2)->base(), msbc_frame.data(), msbc_frame.size());

  TestPackets input_packets = Packets(3);
  const std::array<uint32_t, 3> packet_sizes = {
      kUnpaddedMsbcFrameBytes,
      4 * kScoPaddedMsbcFrameBytes,
      kUnpaddedMsbcFrameBytes,
  };
  for (size_t i = 0; i < packet_sizes.size(); ++i) {
    CodecPacket* pkt = input_packets.ptr(i);
    pkt->SetBuffer(input_buffers.ptr(i));
    pkt->SetStartOffset(0);
    pkt->SetValidLengthBytes(packet_sizes[i]);
    decoder.CoreCodecQueueInputPacket(pkt);
  }
  decoder.CoreCodecQueueInputEndOfStream();
  events.WaitForOutputEosCount(1);
  EXPECT_EQ(events.fail_codec_count(), 0u);
  ASSERT_EQ(events.output_packet_count(), 2u);
  EXPECT_EQ(output_packets.ptr(0)->valid_length_bytes(), 2 * kMsbcPcmBatchBytes);
  EXPECT_EQ(output_packets.ptr(1)->valid_length_bytes(), 2 * kMsbcPcmBatchBytes);

  for (size_t i = 0; i < 2; ++i) {
    decoder.CoreCodecRecycleOutputPacket(output_packets.ptr(i));
  }
  decoder.CoreCodecStopStream();
}

TEST(CodecAdapterSbcDecoderTest, SbcTrailingBytesSmallerThanHeaderDoNotBlock) {
  std::mutex lock;
  FakeCodecAdapterEvents events;
  CodecAdapterSbcDecoder decoder(lock, &events);

  fuchsia_media::FormatDetails format_details = MakeValidSbcDecoderFormatDetails();
  decoder.CoreCodecInit(std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  ASSERT_EQ(events.fail_codec_count(), 0u);

  // Supply zero free output buffers/packets so any CurrentOutputBlock() call on a packet shorter
  // than SBC_HEADER_LEN would stall before EndOfStream completes.
  decoder.CoreCodecStartStream();
  decoder.CoreCodecQueueInputFormatDetails(
      std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  events.WaitForOutputConstraintsChangeCount(1);
  decoder.CoreCodecMidStreamOutputBufferReConfigFinish();
  EXPECT_EQ(events.fail_codec_count(), 0u);

  static constexpr std::array<uint8_t, SBC_HEADER_LEN - 1> kShortSbcPayload = {
      OI_SBC_SYNCWORD,
      0x00,
      0x00,
  };
  TestBuffers input_buffers = Buffers({kShortSbcPayload.size()});
  std::memcpy(input_buffers.ptr(0)->base(), kShortSbcPayload.data(), kShortSbcPayload.size());

  TestPackets input_packets = Packets(1);
  CodecPacket* input_packet = input_packets.ptr(0);
  input_packet->SetBuffer(input_buffers.ptr(0));
  input_packet->SetStartOffset(0);
  input_packet->SetValidLengthBytes(static_cast<uint32_t>(kShortSbcPayload.size()));

  decoder.CoreCodecQueueInputPacket(input_packet);
  decoder.CoreCodecQueueInputEndOfStream();
  events.WaitForOutputEosCount(1);
  EXPECT_EQ(events.fail_codec_count(), 0u);
  EXPECT_EQ(events.input_packet_done_count(), 1u);
  EXPECT_EQ(events.output_packet_count(), 0u);
  EXPECT_EQ(events.output_eos_count(), 1u);

  decoder.CoreCodecStopStream();
}

TEST(CodecAdapterSbcDecoderTest, DirectOiCodecMsbcDecodeRequiresPaddingAndPreservesBounds) {
  const std::vector<uint8_t> msbc_frame = EncodeSingleMsbcFrame();
  std::vector<uint8_t> padded_frame = msbc_frame;
  padded_frame.push_back(0x00);

  {
    OI_CODEC_SBC_DECODER_CONTEXT context{};
    OI_CODEC_SBC_CODEC_DATA_MONO context_data{};
    ASSERT_EQ(InitMsbcDecoder(&context, &context_data), OI_OK);

    int16_t pcm_out[SBC_MAX_SAMPLES_PER_FRAME * SBC_MAX_CHANNELS];

    // 1. Exact 57-byte unpadded mSBC frame (missing 1-byte SCO padding) must return
    // `OI_CODEC_SBC_NOT_ENOUGH_BODY_DATA` without underflow or mutating `frame_ptr`, `bytes_left`,
    // or `pcm_bytes`.
    const OI_BYTE* short_ptr = msbc_frame.data();
    uint32_t short_bytes = static_cast<uint32_t>(msbc_frame.size());
    uint32_t pcm_bytes = sizeof(pcm_out);
    EXPECT_EQ(OI_CODEC_SBC_DecodeFrame(&context, &short_ptr, &short_bytes, pcm_out, &pcm_bytes),
              OI_CODEC_SBC_NOT_ENOUGH_BODY_DATA);
    EXPECT_EQ(short_ptr, msbc_frame.data());
    EXPECT_EQ(short_bytes, kUnpaddedMsbcFrameBytes);
    EXPECT_EQ(pcm_bytes, sizeof(pcm_out));

    // 2. Insufficient output buffer space (`pcm_bytes = 0`) on a padded 58-byte frame must fail
    // without modifying `frame_ptr` or `bytes_left`.
    const OI_BYTE* frame_ptr = padded_frame.data();
    uint32_t bytes_left = static_cast<uint32_t>(padded_frame.size());
    uint32_t zero_pcm_bytes = 0;
    EXPECT_EQ(OI_CODEC_SBC_DecodeFrame(&context, &frame_ptr, &bytes_left, pcm_out, &zero_pcm_bytes),
              OI_CODEC_SBC_NOT_ENOUGH_AUDIO_DATA);
    EXPECT_EQ(frame_ptr, padded_frame.data());
    EXPECT_EQ(bytes_left, kScoPaddedMsbcFrameBytes);

    // 3. Corrupted CRC on a padded 58-byte frame must fail without decrementing `bytes_left`.
    std::vector<uint8_t> bad_crc_frame = padded_frame;
    bad_crc_frame[3] ^= 0xFF;
    const OI_BYTE* crc_ptr = bad_crc_frame.data();
    uint32_t crc_bytes = static_cast<uint32_t>(bad_crc_frame.size());
    pcm_bytes = sizeof(pcm_out);
    EXPECT_EQ(OI_CODEC_SBC_DecodeFrame(&context, &crc_ptr, &crc_bytes, pcm_out, &pcm_bytes),
              OI_CODEC_SBC_CHECKSUM_MISMATCH);
    EXPECT_EQ(crc_ptr, bad_crc_frame.data());
    EXPECT_EQ(crc_bytes, kScoPaddedMsbcFrameBytes);
  }

  // 4. Back-to-back 58-byte SCO-padded mSBC frames including 0x00, 0xFF, and 0xAD padding bytes.
  static constexpr std::array<uint8_t, 4> kPadBytes = {0x00, 0xFF, kMsbcSyncword, kMsbcSyncword};
  std::vector<uint8_t> four_padded(kPadBytes.size() * kScoPaddedMsbcFrameBytes);
  for (size_t i = 0; i < kPadBytes.size(); ++i) {
    uint8_t* dst = four_padded.data() + (i * kScoPaddedMsbcFrameBytes);
    std::memcpy(dst, msbc_frame.data(), kUnpaddedMsbcFrameBytes);
    dst[kUnpaddedMsbcFrameBytes] = kPadBytes[i];
  }
  ExpectMsbcStreamDecodesCleanly(four_padded, /*expected_frames=*/kPadBytes.size());

  // 5. Full 60-byte HFP SCO H2 packets (`[0x01, 0x08, 57B frame, pad]`) across all 256 possible
  // trailing padding byte values (`0x00..0xFF`, including noisy `0xAD` = `OI_SBC_MSBC_SYNCWORD`).
  for (uint32_t pad = 0; pad <= 0xFF; ++pad) {
    SCOPED_TRACE(::testing::Message() << "pad=" << pad);
    std::array<uint8_t, kH2ScoPacketBytes> h2_packet{};
    h2_packet[0] = 0x01;
    h2_packet[1] = 0x08;
    std::memcpy(h2_packet.data() + 2, msbc_frame.data(), kUnpaddedMsbcFrameBytes);
    h2_packet[kH2ScoPacketBytes - 1] = static_cast<uint8_t>(pad);
    ASSERT_NO_FATAL_FAILURE(ExpectMsbcStreamDecodesCleanly(h2_packet, /*expected_frames=*/1));
  }
}

template <uint8_t SamplingFrequency>
std::vector<uint8_t> MakeSbcOobBytesWithSamplingFrequency() {
  static_assert(SamplingFrequency <= 0b1111);
  SbcCodecInfo codec_info = {
      .sampling_frequency = SamplingFrequency,
      .channel_mode = kSbcChannelModeJointStereo,
      .block_length = 0b0001,     // 16 blocks
      .subbands = 0b01,           // 8 subbands
      .allocation_method = 0b01,  // Loudness
      .min_bitpool_value = 2,
      .max_bitpool_value = 53,
  };
  std::vector<uint8_t> oob_bytes(sizeof(SbcCodecInfo));
  std::memcpy(oob_bytes.data(), &codec_info, sizeof(SbcCodecInfo));
  return oob_bytes;
}

TEST(CodecAdapterSbcDecoderTest, InvalidSamplingFrequencyInOobBytesFailsCodecCleanly) {
  struct TestCase {
    const char* mime_type;
    std::vector<uint8_t> oob_bytes;
  };
  const std::vector<TestCase> kInvalidCases = {
      {.mime_type = "audio/sbc", .oob_bytes = {0, 0, 0, 0}},
      {.mime_type = "audio/sbc", .oob_bytes = MakeSbcOobBytesWithSamplingFrequency<0b0000>()},
      {.mime_type = "audio/sbc", .oob_bytes = MakeSbcOobBytesWithSamplingFrequency<0b0011>()},
      {.mime_type = "audio/sbc", .oob_bytes = MakeSbcOobBytesWithSamplingFrequency<0b1111>()},
      {.mime_type = "audio/msbc", .oob_bytes = MakeSbcOobBytesWithSamplingFrequency<0b1001>()},
  };

  for (const auto& test_case : kInvalidCases) {
    ASSERT_EQ(test_case.oob_bytes.size(), sizeof(SbcCodecInfo));

    fuchsia_media::FormatDetails format_details;
    format_details.format_details_version_ordinal() = 0;
    format_details.mime_type() = test_case.mime_type;
    format_details.oob_bytes() = test_case.oob_bytes;

    std::mutex lock;
    FakeCodecAdapterEvents events;
    CodecAdapterSbcDecoder decoder(lock, &events);

    decoder.CoreCodecInit(std::make_shared<const fuchsia_media::FormatDetails>(format_details));
    ASSERT_EQ(events.fail_codec_count(), 0u);

    decoder.CoreCodecStartStream();
    decoder.CoreCodecQueueInputFormatDetails(
        std::make_shared<const fuchsia_media::FormatDetails>(format_details));
    // WaitForOutputConstraintsChangeCount unblocks as soon as fail_codec_count() > 0.
    events.WaitForOutputConstraintsChangeCount(1);

    EXPECT_EQ(events.fail_codec_count(), 1u);
    EXPECT_EQ(events.last_fail_message(),
              "SBC Decoder received invalid sampling_frequency in oob_bytes.");
    EXPECT_EQ(events.output_eos_count(), 0u);
    EXPECT_EQ(events.output_packet_count(), 0u);

    decoder.CoreCodecStopStream();
  }
}

TEST(CodecAdapterSbcEncoderTest, EmptyStreamEndOfStreamAndPostStopOutputConstraints) {
  std::mutex lock;
  FakeCodecAdapterEvents events;
  CodecAdapterSbcEncoder encoder(lock, &events);

  auto format_details = MakeValidSbcEncoderFormatDetails();
  encoder.CoreCodecInit(std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  ASSERT_EQ(events.fail_codec_count(), 0u);

  // Stream 1: Queue EndOfStream immediately without any FormatDetails or Packet.
  encoder.CoreCodecStartStream();
  encoder.CoreCodecQueueInputEndOfStream();
  events.WaitForOutputEosCount(1);
  EXPECT_EQ(events.fail_codec_count(), 0u);
  EXPECT_EQ(events.output_eos_count(), 1u);
  encoder.CoreCodecStopStream();

  // Stream 2: Queue FormatDetails and a partial input packet (16 bytes < 512-byte PCM batch size)
  // so chunk_input_stream_ buffers partial bytes in scratch_block_, then stop stream without EOS.
  encoder.CoreCodecStartStream();
  encoder.CoreCodecQueueInputFormatDetails(
      std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  events.WaitForOutputConstraintsChangeCount(1);
  encoder.CoreCodecMidStreamOutputBufferReConfigFinish();

  auto input_buffers = Buffers({4096});
  auto input_packets = Packets(1);
  CodecPacket* input_packet = input_packets.ptr(0);
  input_packet->SetBuffer(input_buffers.ptr(0));
  input_packet->SetStartOffset(0);
  input_packet->SetValidLengthBytes(16);  // Partial PCM batch (< 512 bytes)
  encoder.CoreCodecQueueInputPacket(input_packet);
  events.WaitForInputPacketDoneCount(1);
  EXPECT_EQ(events.fail_codec_count(), 0u);
  encoder.CoreCodecStopStream();

  // Between streams: CoreCodecGetBufferCollectionConstraints3(kOutputPort) must succeed using
  // cached min_output_buffer_size_.
  auto constraints_result = encoder.CoreCodecGetBufferCollectionConstraints3(kOutputPort);
  ASSERT_TRUE(constraints_result.has_value());
  const auto& constraints = constraints_result->constraints;
  ASSERT_TRUE(constraints.buffer_memory_constraints().has_value());
  // For 8 subbands, 16 blocks, JOINT_STEREO, bitpool 53: 4 + (8 * 2 / 2) + ceil((8 + 16 * 53) / 8)
  // = 12 + 107 = 119 bytes.
  EXPECT_EQ(constraints.buffer_memory_constraints()->min_size_bytes(), 119u);

  // Stream 3: Queue EndOfStream without FormatDetails or Packet; must not flush stale partial
  // bytes from Stream 2 or dereference null context_.
  encoder.CoreCodecStartStream();
  encoder.CoreCodecQueueInputEndOfStream();
  events.WaitForOutputEosCount(2);
  EXPECT_EQ(events.fail_codec_count(), 0u);
  EXPECT_EQ(events.output_eos_count(), 2u);
  EXPECT_EQ(events.output_packet_count(), 0u);
  encoder.CoreCodecStopStream();
}

constexpr char kSbcIncompletePcmFormatMessage[] = "SBC Encoder received incomplete PcmFormat2.";
constexpr char kSbcUnsupportedSampleFormatMessage[] =
    "SBC Encoder only encodes audio with signed 16 bit little endian linear samples.";

void ExpectSbcEncoderFormatRejected(const fuchsia_media::FormatDetails& format_details,
                                    const std::string& expected_message) {
  std::mutex lock;
  FakeCodecAdapterEvents events;
  CodecAdapterSbcEncoder encoder(lock, &events);

  encoder.CoreCodecInit(std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  ASSERT_EQ(events.fail_codec_count(), 0u);

  encoder.CoreCodecStartStream();
  encoder.CoreCodecQueueInputFormatDetails(
      std::make_shared<const fuchsia_media::FormatDetails>(format_details));
  events.WaitForOutputConstraintsChangeCount(1);
  EXPECT_EQ(events.fail_codec_count(), 1u);
  EXPECT_EQ(events.last_fail_message(), expected_message);
  encoder.CoreCodecStopStream();
}

TEST(CodecAdapterSbcEncoderTest, BytesPerSampleValidation) {
  {
    // Padded 4-byte container for 16-bit PCM is rejected.
    auto format_details = MakeValidSbcEncoderFormatDetails();
    format_details.pcm_format()->bytes_per_sample() = 4;
    ExpectSbcEncoderFormatRejected(format_details, kSbcUnsupportedSampleFormatMessage);
  }

  {
    // Explicit 2-byte container for 16-bit PCM succeeds.
    std::mutex lock;
    FakeCodecAdapterEvents events;
    CodecAdapterSbcEncoder encoder(lock, &events);

    auto format_details = MakeValidSbcEncoderFormatDetails();
    format_details.pcm_format()->bytes_per_sample() = 2;
    encoder.CoreCodecInit(std::make_shared<const fuchsia_media::FormatDetails>(format_details));
    ASSERT_EQ(events.fail_codec_count(), 0u);

    encoder.CoreCodecStartStream();
    encoder.CoreCodecQueueInputFormatDetails(
        std::make_shared<const fuchsia_media::FormatDetails>(format_details));
    events.WaitForOutputConstraintsChangeCount(1);
    encoder.CoreCodecMidStreamOutputBufferReConfigFinish();
    EXPECT_EQ(events.fail_codec_count(), 0u);
    encoder.CoreCodecStopStream();
  }
}

TEST(CodecAdapterSbcEncoderTest, IncompletePcmFormatRejected) {
  {
    auto format_details = MakeValidSbcEncoderFormatDetails();
    format_details.pcm_format()->pcm_mode().reset();
    ExpectSbcEncoderFormatRejected(format_details, kSbcIncompletePcmFormatMessage);
  }
  {
    auto format_details = MakeValidSbcEncoderFormatDetails();
    format_details.pcm_format()->bits_per_sample().reset();
    ExpectSbcEncoderFormatRejected(format_details, kSbcIncompletePcmFormatMessage);
  }
  {
    auto format_details = MakeValidSbcEncoderFormatDetails();
    format_details.pcm_format()->frames_per_second().reset();
    ExpectSbcEncoderFormatRejected(format_details, kSbcIncompletePcmFormatMessage);
  }
  {
    auto format_details = MakeValidSbcEncoderFormatDetails();
    format_details.pcm_format()->channel_map().reset();
    ExpectSbcEncoderFormatRejected(format_details, kSbcIncompletePcmFormatMessage);
  }
}

TEST(CodecAdapterSbcEncoderTest, UnsupportedSampleFormatRejected) {
  {
    auto format_details = MakeValidSbcEncoderFormatDetails();
    format_details.pcm_format()->bits_per_sample() = 24;
    ExpectSbcEncoderFormatRejected(format_details, kSbcUnsupportedSampleFormatMessage);
  }
  {
    auto format_details = MakeValidSbcEncoderFormatDetails();
    format_details.pcm_format()->pcm_mode() = fuchsia_media::AudioPcmMode2::kFloat;
    ExpectSbcEncoderFormatRejected(format_details, kSbcUnsupportedSampleFormatMessage);
  }
}

}  // namespace
