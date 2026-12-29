// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fho::{Subtool, SubtoolSuite};

mod args;
pub use args::ComponentCommand;
use args::ComponentSubCommand;

impl SubtoolSuite for ComponentCommand {
    fn into_subtool(self) -> Subtool {
        match self.subcommand {
            ComponentSubCommand::Capability(cmd) => {
                Subtool::new::<ffx_component_capability::CapabilityTool>(cmd)
            }
            ComponentSubCommand::Collection(cmd) => {
                Subtool::new::<ffx_component_collection::CollectionTool>(cmd)
            }
            ComponentSubCommand::Config(cmd) => {
                Subtool::new::<ffx_component_config::ConfigTool>(cmd)
            }
            ComponentSubCommand::Copy(cmd) => Subtool::new::<ffx_component_copy::CopyTool>(cmd),
            ComponentSubCommand::Create(cmd) => {
                Subtool::new::<ffx_component_create::CreateTool>(cmd)
            }
            ComponentSubCommand::Debug(cmd) => Subtool::new::<ffx_component_debug::DebugTool>(cmd),
            ComponentSubCommand::Destroy(cmd) => {
                Subtool::new::<ffx_component_destroy::DestroyTool>(cmd)
            }
            ComponentSubCommand::Doctor(cmd) => {
                Subtool::new::<ffx_component_doctor::DoctorTool>(cmd)
            }
            ComponentSubCommand::Explore(cmd) => {
                Subtool::new::<ffx_component_explore::ExploreTool>(cmd)
            }
            ComponentSubCommand::Graph(cmd) => Subtool::new::<ffx_component_graph::GraphTool>(cmd),
            ComponentSubCommand::List(cmd) => Subtool::new::<ffx_component_list::ListTool>(cmd),
            ComponentSubCommand::Reload(cmd) => {
                Subtool::new::<ffx_component_reload::ReloadTool>(cmd)
            }
            ComponentSubCommand::Resolve(cmd) => {
                Subtool::new::<ffx_component_resolve::ResolveTool>(cmd)
            }
            ComponentSubCommand::Route(cmd) => Subtool::new::<ffx_component_route::RouteTool>(cmd),
            ComponentSubCommand::Run(cmd) => Subtool::new::<ffx_component_run::RunTool>(cmd),
            ComponentSubCommand::Show(cmd) => Subtool::new::<ffx_component_show::ShowTool>(cmd),
            ComponentSubCommand::Start(cmd) => Subtool::new::<ffx_component_start::StartTool>(cmd),
            ComponentSubCommand::Stop(cmd) => Subtool::new::<ffx_component_stop::StopTool>(cmd),
            ComponentSubCommand::Storage(cmd) => {
                Subtool::new::<ffx_component_storage::StorageTool>(cmd)
            }
        }
    }
}
