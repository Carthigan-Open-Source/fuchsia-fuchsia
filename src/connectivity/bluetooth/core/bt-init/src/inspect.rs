// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bt_init_config::Config;
use fuchsia_inspect::{Node, NumericProperty, Property, StringProperty, UintProperty};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnoopStatus {
    Disabled,
    Started,
    Closed,
    Failed,
}

impl SnoopStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Started => "started",
            Self::Closed => "closed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug)]
pub struct SnoopInspect {
    _node: Node,
    status: StringProperty,
}

impl SnoopInspect {
    fn new(node: Node) -> Self {
        let status = node.create_string("status", SnoopStatus::Disabled.as_str());
        Self { _node: node, status }
    }

    pub fn set_status(&self, status: SnoopStatus) {
        self.status.set(status.as_str());
    }
}

#[derive(Debug)]
pub struct ServiceRouteInspect {
    _node: Node,
    child: StringProperty,
    connect_count: UintProperty,
    connect_errors: UintProperty,
}

impl ServiceRouteInspect {
    pub fn new(node: Node) -> Self {
        let child = node.create_string("child", "pending");
        let connect_count = node.create_uint("connect_count", 0);
        let connect_errors = node.create_uint("connect_errors", 0);
        Self { _node: node, child, connect_count, connect_errors }
    }

    pub fn record_child(&self, child_name: &str) {
        self.child.set(child_name);
    }

    pub fn record_connect(&self) {
        let _ = self.connect_count.add(1);
    }

    pub fn record_connect_error(&self) {
        let _ = self.connect_errors.add(1);
    }
}

#[derive(Debug)]
pub struct ServiceRoutesInspect {
    _node: Node,
    bredr_profile: ServiceRouteInspect,
    sys_pairing: ServiceRouteInspect,
}

impl ServiceRoutesInspect {
    pub fn new(node: Node) -> Self {
        let bredr_profile = ServiceRouteInspect::new(node.create_child("bredr_profile"));
        let sys_pairing = ServiceRouteInspect::new(node.create_child("sys_pairing"));
        Self { _node: node, bredr_profile, sys_pairing }
    }

    pub fn bredr_profile(&self) -> &ServiceRouteInspect {
        &self.bredr_profile
    }

    pub fn sys_pairing(&self) -> &ServiceRouteInspect {
        &self.sys_pairing
    }
}

#[derive(Debug)]
pub struct BtInitInspect {
    _config_node: Node,
    snoop: Arc<SnoopInspect>,
    service_routes: Arc<ServiceRoutesInspect>,
}

impl BtInitInspect {
    pub fn new(root: &Node, cfg: &Config) -> Self {
        let config_node = root.create_child("config");
        cfg.record_inspect(&config_node);

        let snoop = Arc::new(SnoopInspect::new(root.create_child("snoop")));
        let service_routes =
            Arc::new(ServiceRoutesInspect::new(root.create_child("service_routes")));

        Self { _config_node: config_node, snoop, service_routes }
    }

    pub fn snoop(&self) -> Arc<SnoopInspect> {
        Arc::clone(&self.snoop)
    }

    pub fn service_routes(&self) -> Arc<ServiceRoutesInspect> {
        Arc::clone(&self.service_routes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diagnostics_assertions::assert_data_tree;
    use fuchsia_inspect::Inspector;

    fn test_config() -> Config {
        Config { autostart_snoop: true, fastpair_provider_enabled: false, rfcomm_enabled: true }
    }

    #[fuchsia::test]
    async fn inspect_initial_state_and_config() {
        let inspector = Inspector::default();
        let cfg = test_config();
        let _inspect = BtInitInspect::new(inspector.root(), &cfg);

        assert_data_tree!(inspector, root: {
            config: {
                autostart_snoop: true,
                fastpair_provider_enabled: false,
                rfcomm_enabled: true,
            },
            snoop: {
                status: "disabled",
            },
            service_routes: {
                bredr_profile: {
                    child: "pending",
                    connect_count: 0u64,
                    connect_errors: 0u64,
                },
                sys_pairing: {
                    child: "pending",
                    connect_count: 0u64,
                    connect_errors: 0u64,
                },
            },
        });
    }

    #[fuchsia::test]
    async fn inspect_snoop_persists_when_clone_dropped() {
        let inspector = Inspector::default();
        let cfg = test_config();
        let inspect = BtInitInspect::new(inspector.root(), &cfg);

        {
            let snoop = inspect.snoop();
            snoop.set_status(SnoopStatus::Started);
            assert_data_tree!(inspector, root: contains {
                snoop: {
                    status: "started",
                },
            });
            snoop.set_status(SnoopStatus::Closed);
            assert_data_tree!(inspector, root: contains {
                snoop: {
                    status: "closed",
                },
            });
            snoop.set_status(SnoopStatus::Failed);
        }

        // Dropping the monitor task's Arc clone must not remove snoop from Inspect while
        // BtInitInspect remains alive.
        assert_data_tree!(inspector, root: contains {
            snoop: {
                status: "failed",
            },
        });
    }

    #[fuchsia::test]
    async fn inspect_service_routes_updates() {
        let inspector = Inspector::default();
        let cfg = Config {
            autostart_snoop: false,
            fastpair_provider_enabled: true,
            rfcomm_enabled: false,
        };
        let inspect = BtInitInspect::new(inspector.root(), &cfg);

        let routes = inspect.service_routes();
        routes.bredr_profile().record_child("bt-gap");
        routes.bredr_profile().record_connect();
        routes.bredr_profile().record_connect();
        routes.bredr_profile().record_connect_error();

        routes.sys_pairing().record_child("bt-fastpair-provider");
        routes.sys_pairing().record_connect();

        assert_data_tree!(inspector, root: {
            config: {
                autostart_snoop: false,
                fastpair_provider_enabled: true,
                rfcomm_enabled: false,
            },
            snoop: {
                status: "disabled",
            },
            service_routes: {
                bredr_profile: {
                    child: "bt-gap",
                    connect_count: 2u64,
                    connect_errors: 1u64,
                },
                sys_pairing: {
                    child: "bt-fastpair-provider",
                    connect_count: 1u64,
                    connect_errors: 0u64,
                },
            },
        });
    }
}
