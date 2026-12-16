// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fho::subtool_suite::{FfxSubtoolSuite, Subtool, SubtoolBox, SubtoolSuite};

mod args;
use args::{ComponentCommand, ComponentSubCommand};

pub struct ComponentSuite;

impl SubtoolSuite for ComponentSuite {
    type Command = ComponentCommand;

    fn new_subtool(cmd: ComponentCommand) -> Box<dyn SubtoolBox> {
        match cmd.subcommand {
            ComponentSubCommand::Capability(cmd) => {
                Subtool::<ffx_component_capability::CapabilityTool>::new(cmd)
            }
            ComponentSubCommand::Collection(cmd) => {
                Subtool::<ffx_component_collection::CollectionTool>::new(cmd)
            }
            ComponentSubCommand::Config(cmd) => {
                Subtool::<ffx_component_config::ConfigTool>::new(cmd)
            }
            ComponentSubCommand::Copy(cmd) => Subtool::<ffx_component_copy::CopyTool>::new(cmd),
            ComponentSubCommand::Create(cmd) => {
                Subtool::<ffx_component_create::CreateTool>::new(cmd)
            }
            ComponentSubCommand::Debug(cmd) => Subtool::<ffx_component_debug::DebugTool>::new(cmd),
            ComponentSubCommand::Destroy(cmd) => {
                Subtool::<ffx_component_destroy::DestroyTool>::new(cmd)
            }
            ComponentSubCommand::Doctor(cmd) => {
                Subtool::<ffx_component_doctor::DoctorTool>::new(cmd)
            }
            ComponentSubCommand::Explore(cmd) => {
                Subtool::<ffx_component_explore::ExploreTool>::new(cmd)
            }
            ComponentSubCommand::Graph(cmd) => Subtool::<ffx_component_graph::GraphTool>::new(cmd),
            ComponentSubCommand::List(cmd) => Subtool::<ffx_component_list::ListTool>::new(cmd),
            ComponentSubCommand::Reload(cmd) => {
                Subtool::<ffx_component_reload::ReloadTool>::new(cmd)
            }
            ComponentSubCommand::Resolve(cmd) => {
                Subtool::<ffx_component_resolve::ResolveTool>::new(cmd)
            }
            ComponentSubCommand::Route(cmd) => Subtool::<ffx_component_route::RouteTool>::new(cmd),
            ComponentSubCommand::Run(cmd) => Subtool::<ffx_component_run::RunTool>::new(cmd),
            ComponentSubCommand::Show(cmd) => Subtool::<ffx_component_show::ShowTool>::new(cmd),
            ComponentSubCommand::Start(cmd) => Subtool::<ffx_component_start::StartTool>::new(cmd),
            ComponentSubCommand::Stop(cmd) => Subtool::<ffx_component_stop::StopTool>::new(cmd),
            ComponentSubCommand::Storage(cmd) => {
                Subtool::<ffx_component_storage::StorageTool>::new(cmd)
            }
        }
    }
}

pub type ComponentSuiteTool = FfxSubtoolSuite<ComponentSuite>;
