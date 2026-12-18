// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `#![no_std]` `#![forbid(unsafe_code)]` VX `build-info` component.
//!
//! Serves `fuchsia.buildinfo.Provider` and `fuchsia.inspect/Tree` (`Health = OK`),
//! lazily reading and caching `/config/build-info/*` on first request to match
//! `//src/developer/build_info/build_info.cc`.
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use fidl_fuchsia_buildinfo::{
    BuildInfo, MAX_STRING_LENGTH, PROVIDER_GET_BUILD_INFO_RESPONSE_MAX_KNOWN_BYTES, ProviderMarker,
    ProviderRequest,
};
use vx_component::OutgoingDir;
use vx_component::client::IncomingSvc;
use vx_component::server::ServiceFs;
use vx_fidl::AlignedBuf;
use vx_fs::directory::read_file_bounded;
use vx_inspect_runtime::HealthPublisher;
use vx_runtime::take_namespace_dir;
use vx_std::fmt::StrBuf;
use vx_std::slice::trim_ascii_end;
use vx_std::str::from_utf8;
use vx_syslog::{Severity, SyslogClient};
use vx_zx::sys::ZX_TIME_INFINITE;
use vx_zx::{Channel, Status};

const BUILD_INFO_DIR_PATH: &str = "/config/build-info";
const LOG_TAG: &str = "build-info";

const MAX_LEN: usize = MAX_STRING_LENGTH as usize;
const FILE_READ_BUF_CAP: usize = 256; // `MAX_LEN` payload plus trailing whitespace.
const _: () = assert!(FILE_READ_BUF_CAP > MAX_LEN);

// Unlike `build_info.cc`'s unbounded loop, `ServiceFs` uses one fixed flat slot
// pool shared by the outgoing directory, Inspect `Tree` and deferred iterators,
// `LogSink`, and concurrent `Provider` clients. At least `MAX_CLIENTS` slots
// remain for `Provider` when all other slots are busy (more when iterators or
// `LogSink` are idle); opens arriving when the pool is full are closed without
// an error reply because `install_opened_channel` discards `accept_channel`
// errors.
const MAX_CLIENTS: usize = 32;
const MAX_SLOTS: usize = 1 + HealthPublisher::SLOTS + SyslogClient::SLOTS + MAX_CLIENTS;

curry::rodata_table!(fn fields, [
    ("product", "Error reading /config/build-info/product"),
    ("board", "Error reading /config/build-info/board"),
    ("version", "Error reading /config/build-info/version"),
    ("latest-commit-date", "Error reading /config/build-info/latest-commit-date"),
    ("platform_version", "Error reading /config/build-info/platform_version"),
    ("product_version", "Error reading /config/build-info/product_version"),
]);

const _: () = assert!(FIELDS_COUNT <= u8::BITS as usize);

struct BuildInfoServer {
    slots: [StrBuf<MAX_LEN>; FIELDS_COUNT],
    loaded: bool,
    pending_error_mask: u8,
    dir: Option<Channel>,
    syslog: SyslogClient,
}

impl BuildInfoServer {
    fn new(dir: Option<Channel>, syslog: SyslogClient) -> Self {
        Self {
            slots: [const { StrBuf::new() }; FIELDS_COUNT],
            loaded: false,
            pending_error_mask: 0,
            dir,
            syslog,
        }
    }

    #[curry::verified]
    fn log_field_error(&mut self, idx: usize, err_msg: &str) {
        if !self.syslog.is_connected() {
            self.pending_error_mask |= 1u8 << idx;
            return;
        }
        let _ = self.syslog.log_now(Severity::ERROR, LOG_TAG, err_msg);
    }

    #[curry::verified]
    fn flush_pending_errors(&mut self) {
        let mask = self.pending_error_mask;
        if mask == 0 {
            return;
        }
        self.pending_error_mask = 0;
        for i in 0..FIELDS_COUNT {
            if (mask & (1u8 << i)) != 0
                && let Some((_, err_msg)) = fields(i)
            {
                let _ = self.syslog.log_now(Severity::ERROR, LOG_TAG, err_msg);
            }
        }
    }

    #[curry::verified]
    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let dir = self.dir.take();
        let mut read_buf = [0u8; FILE_READ_BUF_CAP];
        for i in 0..FIELDS_COUNT {
            let Some((rel_path, err_msg)) = fields(i) else {
                continue;
            };
            let res = match dir.as_ref() {
                Some(dir) => read_file_bounded(dir, rel_path, &mut read_buf, ZX_TIME_INFINITE),
                None => Err(Status::NOT_FOUND),
            };
            // Unlike `build_info.cc` (which fails response encoding and closes
            // the channel with `PEER_CLOSED`), omit invalid UTF-8 or values
            // exceeding `MAX_LEN` and log the per-field error.
            let stored = res
                .ok()
                .and_then(|n| read_buf.get(..n))
                .and_then(|raw| from_utf8(trim_ascii_end(raw)).ok())
                .is_some_and(|text| {
                    let Some(slot) = self.slots.get_mut(i) else {
                        return false;
                    };
                    slot.clear();
                    if slot.push_str(text).is_ok() {
                        true
                    } else {
                        slot.clear();
                        false
                    }
                });
            if !stored {
                if let Some(slot) = self.slots.get_mut(i) {
                    slot.clear();
                }
                self.log_field_error(i, err_msg);
            }
        }
    }

    #[curry::verified]
    fn handle_request(&mut self, req: ProviderRequest<'_>) -> Result<(), Status> {
        match req {
            ProviderRequest::GetBuildInfo { responder, .. } => {
                self.ensure_loaded();
                fn get(s: &StrBuf<MAX_LEN>) -> Option<&str> {
                    (!s.is_empty()).then_some(s.as_str())
                }
                let [
                    product,
                    board,
                    version,
                    latest_commit_date,
                    platform_version,
                    product_version,
                ] = &self.slots;
                let msg = BuildInfo {
                    product_config: get(product),
                    board_config: get(board),
                    version: get(version),
                    latest_commit_date: get(latest_commit_date),
                    platform_version: get(platform_version),
                    product_version: get(product_version),
                };
                let mut scratch =
                    AlignedBuf::<PROVIDER_GET_BUILD_INFO_RESPONSE_MAX_KNOWN_BYTES>::uninit();
                responder.send(&msg, scratch.as_zeroed_mut())
            }
        }
    }
}

#[vx_component::main]
fn main(dir: OutgoingDir) -> Result<(), Status> {
    let mut syslog = SyslogClient::empty();
    let mut health = HealthPublisher::EMPTY;
    let mut log_sink = None;
    if let Ok(svc) = IncomingSvc::from_startup() {
        log_sink = syslog.start_connect_at(&svc).ok();
        health.init_ok_now_at(&svc);
    }

    let server = BuildInfoServer::new(take_namespace_dir(BUILD_INFO_DIR_PATH), syslog);
    let mut fs = ServiceFs::<1, MAX_SLOTS, BuildInfoServer>::with_state(server);
    fs.add_fidl_service_with_state(ProviderMarker, |server, req, ()| server.handle_request(req))?;

    fs.serve_with(dir, |reactor| {
        health.register_on_reactor(reactor)?;
        if let Some(chan) = log_sink {
            reactor.add_channel(chan, |server, ch| {
                let connected = server.syslog.handle_log_sink_event(ch)?;
                if connected {
                    server.flush_pending_errors();
                }
                Ok(connected)
            })?;
        }
        Ok(())
    })
}
