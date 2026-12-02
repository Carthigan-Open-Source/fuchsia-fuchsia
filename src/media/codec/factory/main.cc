// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/sys/cpp/component_context.h>
#include <lib/syslog/cpp/log_settings.h>
#include <lib/trace-provider/provider.h>

#include <string>
#include <utility>

#include "codec_factory_app.h"
#include "src/media/codec/factory/codec_factory_config.h"

int main(int argc, char* argv[]) {
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);
  fuchsia_logging::LogSettingsBuilder builder;
  builder.WithTags({"codec_factory"}).BuildAndInitialize();

  trace::TraceProviderWithFdio trace_provider(loop.dispatcher(), "codec_factory trace provider");

  auto config = codec_factory_config::Config::TakeFromStartupHandle();
  CodecFactoryApp app(loop.dispatcher(), CodecFactoryApp::ProdOrTest::kProduction,
                      std::move(config.allowed_magma_codec_urls()));

  loop.Run();

  // Ensure callbacks that may reference CodecFactoryApp are destroyed before it is.
  loop.Shutdown();

  return 0;
}
