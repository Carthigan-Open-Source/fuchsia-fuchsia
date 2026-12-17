// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/syslog/cpp/macros.h>
#include <lib/trace-engine/fields.h>
#include <lib/trace-engine/types.h>
#include <stdint.h>
#include <string.h>

#include <string>
#include <string_view>
#include <vector>

#include <perftest/perftest.h>
#include <trace-reader/reader.h>

namespace {

// Each measured iteration decodes one batch of this many records, so the
// reported TraceReader/* times are per batch, not per record. Changing this
// value rescales all metrics and breaks comparison with historical results.
constexpr size_t kRecordsPerBatch = 100;

constexpr trace_string_index_t kCategoryStringIndex = 1;
constexpr trace_string_index_t kEventNameStringIndex = 2;
constexpr trace_string_index_t kIncomingWeightStringIndex = 3;
constexpr trace_string_index_t kOutgoingWeightStringIndex = 4;
constexpr trace_string_index_t kArg3StringIndex = 5;
constexpr trace_string_index_t kArg4StringIndex = 6;
constexpr trace_string_index_t kArgStringValueIndex = 7;
constexpr trace_string_index_t kProcessKoidArgStringIndex = 8;
constexpr trace_thread_index_t kThreadIndex = 1;

void AppendPaddedString(std::vector<uint64_t>& out, std::string_view str) {
  const size_t words = trace::BytesToWords(str.size());
  const size_t old_size = out.size();
  out.resize(old_size + words, 0);
  if (!str.empty()) {
    memcpy(&out[old_size], str.data(), str.size());
  }
}

void AppendStringRecord(std::vector<uint64_t>& out, trace_string_index_t index,
                        std::string_view str) {
  const size_t num_words = 1 + trace::BytesToWords(str.size());
  out.push_back(
      trace::RecordFields::Type::Make(trace::ToUnderlyingType(trace::RecordType::kString)) |
      trace::RecordFields::RecordSize::Make(num_words) |
      trace::StringRecordFields::StringIndex::Make(index) |
      trace::StringRecordFields::StringLength::Make(str.size()));
  AppendPaddedString(out, str);
}

void AppendThreadRecord(std::vector<uint64_t>& out, trace_thread_index_t index,
                        zx_koid_t process_koid, zx_koid_t thread_koid) {
  out.push_back(
      trace::RecordFields::Type::Make(trace::ToUnderlyingType(trace::RecordType::kThread)) |
      trace::RecordFields::RecordSize::Make(3) |
      trace::ThreadRecordFields::ThreadIndex::Make(index));
  out.push_back(process_koid);
  out.push_back(thread_koid);
}

void AppendInt32Arg(std::vector<uint64_t>& out, trace_encoded_string_ref_t name_ref,
                    int32_t value) {
  out.push_back(
      trace::ArgumentFields::Type::Make(trace::ToUnderlyingType(trace::ArgumentType::kInt32)) |
      trace::ArgumentFields::ArgumentSize::Make(1) |
      trace::ArgumentFields::NameRef::Make(name_ref) |
      trace::Int32ArgumentFields::Value::Make(static_cast<uint32_t>(value)));
}

void AppendUint64Arg(std::vector<uint64_t>& out, trace_encoded_string_ref_t name_ref,
                     uint64_t value) {
  out.push_back(
      trace::ArgumentFields::Type::Make(trace::ToUnderlyingType(trace::ArgumentType::kUint64)) |
      trace::ArgumentFields::ArgumentSize::Make(2) |
      trace::ArgumentFields::NameRef::Make(name_ref));
  out.push_back(value);
}

void AppendStringRefArg(std::vector<uint64_t>& out, trace_encoded_string_ref_t name_ref,
                        trace_encoded_string_ref_t value_ref) {
  out.push_back(
      trace::ArgumentFields::Type::Make(trace::ToUnderlyingType(trace::ArgumentType::kString)) |
      trace::ArgumentFields::ArgumentSize::Make(1) |
      trace::ArgumentFields::NameRef::Make(name_ref) |
      trace::StringArgumentFields::Index::Make(value_ref));
}

void AppendKoidArg(std::vector<uint64_t>& out, trace_encoded_string_ref_t name_ref,
                   zx_koid_t value) {
  out.push_back(
      trace::ArgumentFields::Type::Make(trace::ToUnderlyingType(trace::ArgumentType::kKoid)) |
      trace::ArgumentFields::ArgumentSize::Make(2) |
      trace::ArgumentFields::NameRef::Make(name_ref));
  out.push_back(value);
}

// Registers the shared string and thread table entries in |reader| before timing begins.
void PopulateTables(trace::TraceReader& reader) {
  std::vector<uint64_t> init_words;
  AppendStringRecord(init_words, kCategoryStringIndex, "kernel:sched");
  AppendStringRecord(init_words, kEventNameStringIndex, "work_item");
  AppendStringRecord(init_words, kIncomingWeightStringIndex, "incoming_weight");
  AppendStringRecord(init_words, kOutgoingWeightStringIndex, "outgoing_weight");
  AppendStringRecord(init_words, kArg3StringIndex, "deadline_ns");
  AppendStringRecord(init_words, kArg4StringIndex, "state_label");
  AppendStringRecord(init_words, kArgStringValueIndex, "running");
  AppendStringRecord(init_words, kProcessKoidArgStringIndex, "process");
  AppendThreadRecord(init_words, kThreadIndex, 1001, 2002);

  trace::Chunk init_chunk(init_words.data(), init_words.size());
  FX_CHECK(reader.ReadRecords(init_chunk));
}

template <typename RecordFn>
bool RunBatchBenchmark(perftest::RepeatState* state, const std::vector<uint64_t>& batch,
                       trace::RecordType expected_type, size_t expected_args_per_record,
                       RecordFn&& on_record) {
  size_t record_count = 0;
  size_t arg_count = 0;
  size_t error_count = 0;
  uint64_t checksum = 0;
  trace::TraceReader reader(
      [&](const trace::Record& record) {
        perftest::DoNotOptimize(&record);
        if (record.type() == expected_type) {
          on_record(record, arg_count, checksum);
          ++record_count;
        }
      },
      [&](std::string_view) { ++error_count; });

  PopulateTables(reader);
  FX_CHECK(error_count == 0);

  size_t iterations = 0;
  while (state->KeepRunning()) {
    trace::Chunk chunk(batch.data(), batch.size());
    FX_CHECK(reader.ReadRecords(chunk));
    ++iterations;
  }

  FX_CHECK(error_count == 0);
  FX_CHECK(record_count == iterations * kRecordsPerBatch);
  FX_CHECK(arg_count == iterations * kRecordsPerBatch * expected_args_per_record);
  FX_CHECK(checksum != 0);
  return true;
}

// Benchmarks decoding ContextSwitch scheduler records with two int32 arguments
// ("incoming_weight" and "outgoing_weight") referenced via the string table.
bool TraceReaderContextSwitchTest(perftest::RepeatState* state) {
  std::vector<uint64_t> batch;
  batch.reserve(kRecordsPerBatch * 6);
  for (size_t i = 0; i < kRecordsPerBatch; ++i) {
    // 1 header + 1 timestamp + 1 outgoing_tid + 1 incoming_tid + 2 single-word int32 args = 6
    // words.
    batch.push_back(
        trace::RecordFields::Type::Make(trace::ToUnderlyingType(trace::RecordType::kScheduler)) |
        trace::RecordFields::RecordSize::Make(6) |
        trace::SchedulerRecordFields::EventType::Make(
            trace::ToUnderlyingType(trace::SchedulerEventType::kContextSwitch)) |
        trace::ContextSwitchRecordFields::ArgumentCount::Make(2) |
        trace::ContextSwitchRecordFields::CpuNumber::Make(static_cast<uint16_t>(i & 7u)) |
        trace::ContextSwitchRecordFields::ThreadState::Make(
            trace::ToUnderlyingType(trace::ThreadState::kBlocked)));
    batch.push_back(1000000 + (i * 100));  // timestamp
    batch.push_back(3000 + (i & 31u));     // outgoing_tid
    batch.push_back(4000 + (i & 31u));     // incoming_tid
    AppendInt32Arg(batch, kIncomingWeightStringIndex, 20);
    AppendInt32Arg(batch, kOutgoingWeightStringIndex, 16);
  }

  return RunBatchBenchmark(state, batch, trace::RecordType::kScheduler,
                           /*expected_args_per_record=*/2,
                           [](const trace::Record& record, size_t& arg_count, uint64_t& checksum) {
                             const auto& cs = record.GetSchedulerEvent().context_switch();
                             checksum += cs.incoming_tid;
                             if (const auto* arg = cs.FindArgument("incoming_weight")) {
                               checksum += static_cast<uint64_t>(arg->value().GetInt32());
                               ++arg_count;
                             }
                             if (const auto* arg = cs.FindArgument("outgoing_weight")) {
                               checksum += static_cast<uint64_t>(arg->value().GetInt32());
                               ++arg_count;
                             }
                           });
}

// Benchmarks decoding DurationBegin event records with |num_args| arguments
// (0, 2, or 4) using string-table and thread-table references.
bool TraceReaderEventTest(perftest::RepeatState* state, size_t num_args) {
  std::vector<uint64_t> batch;
  batch.reserve(kRecordsPerBatch * 8);
  for (size_t i = 0; i < kRecordsPerBatch; ++i) {
    const size_t record_start = batch.size();
    // Placeholder header; RecordSize is patched once arguments are appended.
    batch.push_back(
        trace::RecordFields::Type::Make(trace::ToUnderlyingType(trace::RecordType::kEvent)) |
        trace::EventRecordFields::EventType::Make(
            trace::ToUnderlyingType(trace::EventType::kDurationBegin)) |
        trace::EventRecordFields::ArgumentCount::Make(num_args) |
        trace::EventRecordFields::ThreadRef::Make(kThreadIndex) |
        trace::EventRecordFields::CategoryStringRef::Make(kCategoryStringIndex) |
        trace::EventRecordFields::NameStringRef::Make(kEventNameStringIndex));
    batch.push_back(2000000 + (i * 50));  // timestamp

    if (num_args >= 1) {
      AppendInt32Arg(batch, kIncomingWeightStringIndex, static_cast<int32_t>(i));
    }
    if (num_args >= 2) {
      AppendInt32Arg(batch, kOutgoingWeightStringIndex, static_cast<int32_t>(i + 1));
    }
    if (num_args >= 3) {
      AppendUint64Arg(batch, kArg3StringIndex, 1000000ULL + i);
    }
    if (num_args >= 4) {
      AppendStringRefArg(batch, kArg4StringIndex, kArgStringValueIndex);
    }

    const size_t record_words = batch.size() - record_start;
    trace::RecordFields::RecordSize::Set(batch[record_start], record_words);
  }

  return RunBatchBenchmark(state, batch, trace::RecordType::kEvent, num_args,
                           [](const trace::Record& record, size_t& arg_count, uint64_t& checksum) {
                             const auto& ev = record.GetEvent();
                             arg_count += ev.arguments.size();
                             checksum += ev.timestamp + ev.arguments.size();
                           });
}

// Benchmarks decoding KernelObject records with an inline name and one koid argument.
bool TraceReaderKernelObjectTest(perftest::RepeatState* state) {
  constexpr std::string_view kThreadName = "worker-thread";
  const trace_encoded_string_ref_t inline_name_ref =
      trace_make_inline_string_ref(kThreadName.data(), kThreadName.size()).encoded_value;

  std::vector<uint64_t> batch;
  batch.reserve(kRecordsPerBatch * 6);
  for (size_t i = 0; i < kRecordsPerBatch; ++i) {
    const size_t record_start = batch.size();
    batch.push_back(
        trace::RecordFields::Type::Make(trace::ToUnderlyingType(trace::RecordType::kKernelObject)) |
        trace::KernelObjectRecordFields::ObjectType::Make(ZX_OBJ_TYPE_THREAD) |
        trace::KernelObjectRecordFields::NameStringRef::Make(inline_name_ref) |
        trace::KernelObjectRecordFields::ArgumentCount::Make(1));
    batch.push_back(5000 + i);  // thread koid
    AppendPaddedString(batch, kThreadName);
    AppendKoidArg(batch, kProcessKoidArgStringIndex, 1000 + (i & 15u));

    const size_t record_words = batch.size() - record_start;
    trace::RecordFields::RecordSize::Set(batch[record_start], record_words);
  }

  return RunBatchBenchmark(state, batch, trace::RecordType::kKernelObject,
                           /*expected_args_per_record=*/1,
                           [](const trace::Record& record, size_t& arg_count, uint64_t& checksum) {
                             const auto& kobj = record.GetKernelObject();
                             arg_count += kobj.arguments.size();
                             checksum += kobj.koid + kobj.arguments.size();
                           });
}

void RegisterTests() {
  perftest::RegisterTest("TraceReader/ContextSwitch", TraceReaderContextSwitchTest);
  perftest::RegisterTest("TraceReader/Event/0Args", TraceReaderEventTest, 0);
  perftest::RegisterTest("TraceReader/Event/2Args", TraceReaderEventTest, 2);
  perftest::RegisterTest("TraceReader/Event/4Args", TraceReaderEventTest, 4);
  perftest::RegisterTest("TraceReader/KernelObject", TraceReaderKernelObjectTest);
}
PERFTEST_CTOR(RegisterTests)

}  // namespace
