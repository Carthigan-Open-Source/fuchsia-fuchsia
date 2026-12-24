// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fho::{Subtool, SubtoolSuite};

mod args;
pub use args::ProductCommand;
use args::ProductSubCommand;

impl SubtoolSuite for ProductCommand {
    fn into_subtool(self) -> Subtool {
        match self.subcommand {
            ProductSubCommand::CreateOld(cmd) => {
                Subtool::new::<ffx_product_create_old::ProductCreateTool>(cmd)
            }
            ProductSubCommand::Download(cmd) => {
                Subtool::new::<ffx_product_download::PbDownloadTool>(cmd)
            }
            ProductSubCommand::ExtractBlobs(cmd) => {
                Subtool::new::<ffx_product_extract_blobs::PbExtractBlobsTool>(cmd)
            }
            ProductSubCommand::GetArtifacts(cmd) => {
                Subtool::new::<ffx_product_get_artifacts::PbGetArtifactsTool>(cmd)
            }
            ProductSubCommand::GetImagePath(cmd) => {
                Subtool::new::<ffx_product_get_image_path::PbGetImagePathTool>(cmd)
            }
            ProductSubCommand::GetRepository(cmd) => {
                Subtool::new::<ffx_product_get_repository::ProductGetRepoTool>(cmd)
            }
            ProductSubCommand::GetVersion(cmd) => {
                Subtool::new::<ffx_product_get_version::PbGetVersionTool>(cmd)
            }
            ProductSubCommand::List(cmd) => Subtool::new::<ffx_product_list::ProductListTool>(cmd),
            ProductSubCommand::Lookup(cmd) => Subtool::new::<ffx_product_lookup::PbLookupTool>(cmd),
            ProductSubCommand::Show(cmd) => Subtool::new::<ffx_product_show::ProductShowTool>(cmd),
        }
    }
}
