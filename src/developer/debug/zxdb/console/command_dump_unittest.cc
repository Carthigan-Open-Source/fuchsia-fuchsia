// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <filesystem>

#include <gtest/gtest.h>

#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/common/host_util.h"
#include "src/developer/debug/zxdb/common/test_with_loop.h"
#include "src/developer/debug/zxdb/console/mock_console.h"

namespace zxdb {

namespace {

class CommandDumpTest : public TestWithLoop {
 public:
  void OpenMinidump() {
    const auto path = std::filesystem::path(GetSelfPath()).parent_path() / "test_data" / "zxdb" /
                      "test_example_minidump.dmp";
    Err open_err;
    session_.OpenDump(path.string(), [&open_err](const Err& err) { open_err = err; });
    loop().RunUntilNoTasks();
    ASSERT_FALSE(open_err.has_error()) << open_err.msg();
    ASSERT_TRUE(session_.is_dump());
    ASSERT_FALSE(session_.is_zxdump());
  }

  void CheckVerbsThatRunThreadsFail() {
    MockConsole console(&session());
    console.Init();
    console.FlushOutputEvents();

    for (const char* verb :
         {"continue", "stepi", "step", "steps", "next", "nexti", "finish", "until 1"}) {
      console.ProcessInputLine(verb);
      loop().RunUntilNoTasks();
      auto event = console.GetOutputEvent();
      EXPECT_NE(std::string::npos, event.output.AsString().find("is not supported on a dump"))
          << verb << ": " << event.output.AsString();
      console.FlushOutputEvents();
    }

    // A verb that only reads still runs.
    console.ProcessInputLine("ps");
    loop().RunUntilNoTasks();
    auto event = console.GetOutputEvent();
    EXPECT_EQ(std::string::npos, event.output.AsString().find("is not supported on a dump"));
  }

  Session& session() { return session_; }

 private:
  Session session_;
};

TEST_F(CommandDumpTest, VerbsThatRunThreadsFailOnMinidump) {
  OpenMinidump();
  CheckVerbsThatRunThreadsFail();
}

TEST_F(CommandDumpTest, QuitDoesNotPromptOnMinidump) {
  OpenMinidump();
  MockConsole console(&session());
  console.Init();
  console.FlushOutputEvents();

  EXPECT_FALSE(console.has_quit());
  console.ProcessInputLine("quit");
  loop().RunUntilNoTasks();
  EXPECT_TRUE(console.has_quit());
}

}  // namespace
}  // namespace zxdb
