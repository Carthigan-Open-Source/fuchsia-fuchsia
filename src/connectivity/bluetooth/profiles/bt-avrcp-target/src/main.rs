// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use fuchsia_inspect::Inspector;
use fuchsia_inspect_derive::Inspect;
use futures::{FutureExt, try_join};
use log::warn;
use std::sync::Arc;

mod avrcp_handler;
mod battery_client;
mod media;
mod types;

#[cfg(test)]
mod tests;

use crate::avrcp_handler::{AvrcpHandlerInspect, process_avrcp_requests};
use crate::battery_client::{BatteryClientInspect, process_battery_client_requests};
use crate::media::media_sessions::MediaSessions;

#[fuchsia::main(logging_tags = ["bt-avrcp-tg"])]
async fn main() -> Result<(), Error> {
    let inspector = Inspector::default();
    let _inspect_server_task =
        inspect_runtime::publish(&inspector, inspect_runtime::PublishOptions::default());

    // Shared state between AVRCP and MediaSession.
    // The current view of the media world.
    let mut media_state = MediaSessions::create();
    if let Err(e) = media_state.iattach(inspector.root(), "media_sessions") {
        warn!("Failed to attach media_sessions to inspect: {e:?}");
    }
    let media_state: Arc<MediaSessions> = Arc::new(media_state);

    let mut avrcp_inspect = AvrcpHandlerInspect::default();
    if let Err(e) = avrcp_inspect.iattach(inspector.root(), "avrcp_handler") {
        warn!("Failed to attach avrcp_handler to inspect: {e:?}");
    }

    let mut battery_inspect = BatteryClientInspect::default();
    if let Err(e) = battery_inspect.iattach(inspector.root(), "battery_client") {
        warn!("Failed to attach battery_client to inspect: {e:?}");
    }

    let watch_media_sessions_fut = media_state.watch();
    let avrcp_requests_fut = process_avrcp_requests(media_state.clone(), &mut avrcp_inspect);
    // Power integration is optional - the AVRCP-TG component will continue even if power
    // integration is unavailable.
    let battery_client_fut =
        process_battery_client_requests(media_state.clone(), &mut battery_inspect).map(|_| Ok(()));

    let result =
        try_join!(watch_media_sessions_fut, avrcp_requests_fut, battery_client_fut).map(|_| ());
    log::info!(result:?; "finished");
    result
}
