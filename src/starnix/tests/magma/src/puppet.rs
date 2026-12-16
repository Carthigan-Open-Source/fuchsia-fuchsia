// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use component_events::events::{EventStream, ExitStatus, Stopped};
use component_events::matcher::EventMatcher;
use fidl::endpoints::{DiscoverableProtocolMarker as _, ServiceMarker as _};
use fidl_fuchsia_component::{CreateChildArgs, RealmProxy};
use fidl_fuchsia_component_decl::{Child, CollectionRef, StartupMode};
use fidl_fuchsia_gpu_magma as fmagma;
use fidl_fuchsia_power_broker as fpbroker;
use fidl_fuchsia_process as fprocess;
use fuchsia_async as fasync;
use fuchsia_component_test::{
    Capability, ChildOptions, RealmBuilder, RealmBuilderParams, RealmInstance, Ref, Route,
};
use fuchsia_runtime::{HandleInfo, HandleType};
use futures::io::BufReader;
use futures::{AsyncBufReadExt as _, AsyncWriteExt as _};
use std::sync::Arc;

use crate::fake_power_backend::FakePowerBackend;

pub struct PuppetInstance {
    realm: RealmInstance,
    events: EventStream,
    ctl_channel: BufReader<fasync::Socket>,
}

impl PuppetInstance {
    pub async fn new(backend: Arc<FakePowerBackend>) -> Self {
        let events = EventStream::open().await.expect("open EventStream");
        let builder = RealmBuilder::with_params(
            RealmBuilderParams::new().from_relative_url("#meta/test_realm.cm"),
        )
        .await
        .expect("create RealmBuilder");

        let backend_ref = builder
            .add_local_child(
                "fake_power_backend",
                move |handles| Box::pin(Arc::clone(&backend).serve(handles)),
                ChildOptions::new(),
            )
            .await
            .expect("add fake_power_backend");

        builder
            .add_route(
                Route::new()
                    .capability(Capability::service_by_name(
                        fmagma::PowerServiceMarker::SERVICE_NAME,
                    ))
                    .capability(Capability::protocol_by_name(
                        fpbroker::TopologyMarker::PROTOCOL_NAME,
                    ))
                    .from(&backend_ref)
                    .to(Ref::child("kernel")),
            )
            .await
            .expect("route power capabilities");

        let realm = builder.build().await.expect("build test realm");
        let (ctl_puppet_side, ctl_local_side) = zx::Socket::create_stream();

        let test_realm: RealmProxy =
            realm.root.connect_to_protocol_at_exposed_dir().expect("connect Realm");
        test_realm
            .create_child(
                &CollectionRef { name: "puppets".to_string() },
                &Child {
                    name: Some("puppet".to_string()),
                    url: Some("#meta/puppet.cm".to_string()),
                    startup: Some(StartupMode::Lazy),
                    ..Default::default()
                },
                CreateChildArgs {
                    numbered_handles: Some(vec![fprocess::HandleInfo {
                        id: HandleInfo::new(HandleType::FileDescriptor, 3).as_raw(),
                        handle: ctl_puppet_side.into(),
                    }]),
                    ..Default::default()
                },
            )
            .await
            .expect("create_child fidl")
            .expect("create_child result");

        let mut puppet = Self {
            realm,
            events,
            ctl_channel: BufReader::new(fasync::Socket::from_socket(ctl_local_side)),
        };
        let ready = puppet.read_line().await;
        assert_eq!(ready, "READY");
        puppet
    }

    async fn write_line(&mut self, line: &str) {
        self.ctl_channel.get_mut().write_all(format!("{line}\n").as_bytes()).await.expect("write");
        self.ctl_channel.get_mut().flush().await.expect("flush");
    }

    async fn read_line(&mut self) -> String {
        let mut line = String::new();
        let n = self.ctl_channel.read_line(&mut line).await.expect("read");
        assert!(n > 0, "puppet control socket closed unexpectedly");
        line.trim_end_matches(['\r', '\n']).to_string()
    }

    pub async fn read_sysfs(&mut self, path: &str) -> Result<String, i32> {
        self.write_line(&format!("READ {path}")).await;
        let reply = self.read_line().await;
        if let Some(val) = reply.strip_prefix("OK ") {
            Ok(val.to_string())
        } else if reply == "OK" {
            Ok(String::new())
        } else if let Some(errno) = reply.strip_prefix("ERR ") {
            Err(errno.parse().expect("errno"))
        } else {
            panic!("unexpected READ reply: {reply}");
        }
    }

    pub async fn write_sysfs(&mut self, path: &str, value: &str) -> Result<(), i32> {
        self.write_line(&format!("WRITE {path} {value}")).await;
        let reply = self.read_line().await;
        if reply == "OK" {
            Ok(())
        } else if let Some(errno) = reply.strip_prefix("ERR ") {
            Err(errno.parse().expect("errno"))
        } else {
            panic!("unexpected WRITE reply: {reply}");
        }
    }

    pub async fn exit_clean(mut self) {
        self.write_line("EXIT").await;
        assert_eq!(self.read_line().await, "BYE");
        let stopped = EventMatcher::ok()
            .moniker_regex(format!("{}/puppets:puppet$", self.realm.root.child_name()))
            .wait::<Stopped>(&mut self.events)
            .await
            .expect("wait for puppet stop");
        assert_eq!(stopped.result().expect("stopped result").status, ExitStatus::Clean);
        self.realm.destroy().await.expect("destroy realm");
    }
}
