// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use argh::{ArgsInfo, FromArgs};

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(subcommand)]
pub enum ComponentSubCommand {
    Capability(ffx_component_capability::ComponentCapabilityCommand),
    Collection(ffx_component_collection::CollectionCommand),
    Config(ffx_component_config::ConfigComponentCommand),
    Copy(ffx_component_copy::CopyComponentCommand),
    Create(ffx_component_create::CreateComponentCommand),
    Debug(ffx_component_debug::ComponentDebugCommand),
    Destroy(ffx_component_destroy::DestroyComponentCommand),
    Doctor(ffx_component_doctor::DoctorCommand),
    Explore(ffx_component_explore::ExploreComponentCommand),
    Graph(ffx_component_graph::ComponentGraphCommand),
    List(ffx_component_list::ComponentListCommand),
    Reload(ffx_component_reload::ReloadComponentCommand),
    Resolve(ffx_component_resolve::ComponentResolveCommand),
    Route(ffx_component_route::RouteCommand),
    Run(ffx_component_run::RunComponentCommand),
    Show(ffx_component_show::ComponentShowCommand),
    Start(ffx_component_start::ComponentStartCommand),
    Stop(ffx_component_stop::ComponentStopCommand),
    Storage(ffx_component_storage::StorageCommand),
}

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(subcommand, name = "component", description = "Discover and manage components", short = 'c')]
pub struct ComponentCommand {
    #[argh(subcommand)]
    pub subcommand: ComponentSubCommand,
}
