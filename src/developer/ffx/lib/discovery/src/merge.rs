// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{TargetEvent, TargetHandle, TargetState};
use addr::TargetAddr;

#[derive(Default)]
pub struct TargetSet {
    targets: Vec<TargetHandle>,
}

fn non_empty_str(opt: Option<&str>) -> Option<&str> {
    opt.filter(|s| !s.is_empty())
}

fn is_same_target(th1: &TargetHandle, th2: &TargetHandle) -> bool {
    let (are_same, reason) = match (&th1.state, &th2.state) {
        (
            TargetState::Product { addrs: addrs1, serial: serial1 },
            TargetState::Product { addrs: addrs2, serial: serial2 },
        ) =>
        // Start with serials. If they both have one, let's assume we're dealing with the same target.
        {
            if let (Some(s1), Some(s2)) =
                (non_empty_str(serial1.as_deref()), non_empty_str(serial2.as_deref()))
            {
                if s1 == s2 {
                    (true, "products: same serial")
                } else {
                    (false, "products: different serials")
                }
            } else if addrs1.iter().any(|a| addrs2.contains(a)) {
                (true, "products: common address")
            } else if let (Some(n1), Some(n2)) =
                (non_empty_str(th1.node_name.as_deref()), non_empty_str(th2.node_name.as_deref()))
                && n1 == n2
            {
                (true, "products: same nodename")
            } else {
                (false, "products: different serials, addresses, and nodenames")
            }
        }
        (TargetState::Fastboot(fb1), TargetState::Fastboot(fb2)) => {
            // Check the serial _and_ the connection
            if fb1.serial_number == fb2.serial_number {
                if fb1.connection_state == fb2.connection_state {
                    (true, "fastboot: same serials and state")
                } else {
                    (false, "fastboot: same serials but different state")
                }
            } else {
                (false, "fastboot: different serials")
            }
        }
        // We're not going to worry about Zedboot devices, and all other possibilities (devices are in an
        // Unknown state, or in different states), we'll consider as distinct, just in case.
        _ => (false, "neither both-product nor both-fastboot"),
    };
    log::trace!("targets {th1:?}, {th2:?} are same: {are_same}: {reason}");
    are_same
}

fn merge_handle_into(existing: &mut TargetHandle, other: TargetHandle, prefer_other_name: bool) {
    match (&mut existing.state, other.state) {
        (
            TargetState::Product { addrs: existing_addrs, serial: existing_serial },
            TargetState::Product { addrs: other_addrs, serial: other_serial },
        ) => {
            if let Some(other_name) = non_empty_str(other.node_name.as_deref())
                && (prefer_other_name || non_empty_str(existing.node_name.as_deref()).is_none())
            {
                existing.node_name = Some(other_name.to_owned());
            }
            existing.manual &= other.manual;
            if non_empty_str(existing_serial.as_deref()).is_none()
                && let Some(other_s) = non_empty_str(other_serial.as_deref())
            {
                *existing_serial = Some(other_s.to_owned());
            }
            for addr in other_addrs {
                if !existing_addrs.contains(&addr) {
                    existing_addrs.push(addr);
                }
            }
            existing_addrs.sort_by(TargetAddr::compare_by_priority);
        }
        (_, other_state) => {
            *existing = TargetHandle {
                node_name: other.node_name,
                state: other_state,
                manual: other.manual,
            };
        }
    }
}

impl TargetSet {
    pub fn new() -> Self {
        Self { targets: vec![] }
    }

    pub fn into_targets(self) -> Vec<TargetHandle> {
        self.targets
    }

    pub fn merge_handles(handles: impl IntoIterator<Item = TargetHandle>) -> Vec<TargetHandle> {
        let mut set = Self::new();
        for handle in handles {
            set.process_event(TargetEvent::Added(handle));
        }
        set.into_targets()
    }

    pub fn process_event(&mut self, event: TargetEvent) {
        match event {
            TargetEvent::Added(target_handle) => self.process_add(target_handle),
            TargetEvent::Removed(target_handle) => self.process_remove(target_handle),
        }
    }

    fn process_add(&mut self, added_th: TargetHandle) {
        let Some(mut idx) = self.targets.iter().position(|t| is_same_target(t, &added_th)) else {
            self.targets.push(added_th);
            return;
        };
        merge_handle_into(&mut self.targets[idx], added_th, true);

        // Merging may populate a serial or nodename that links `targets[idx]` to another
        // already-recorded entry; fold any transitive matches into `targets[idx]`.
        loop {
            let Some(other_idx) = (0..self.targets.len())
                .find(|&i| i != idx && is_same_target(&self.targets[idx], &self.targets[i]))
            else {
                break;
            };
            let other = self.targets.remove(other_idx);
            if other_idx < idx {
                idx -= 1;
            }
            merge_handle_into(&mut self.targets[idx], other, false);
        }
    }

    fn process_remove(&mut self, removed_th: TargetHandle) {
        self.targets.retain(|th| !is_same_target(th, &removed_th))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FastbootConnectionState, FastbootTargetState};
    use addr::TargetAddr;
    use pretty_assertions::assert_eq;
    use std::str::FromStr;

    fn create_product_target(
        nodename: Option<&str>,
        addrs: Vec<&str>,
        serial: Option<&str>,
    ) -> TargetHandle {
        TargetHandle {
            node_name: nodename.map(String::from),
            state: TargetState::Product {
                addrs: addrs.into_iter().map(|s| TargetAddr::from_str(s).unwrap()).collect(),
                serial: serial.map(String::from),
            },
            manual: false,
        }
    }

    fn create_fastboot_target(serial: &str, state: FastbootConnectionState) -> TargetHandle {
        TargetHandle {
            node_name: None,
            state: TargetState::Fastboot(FastbootTargetState {
                serial_number: serial.to_string(),
                connection_state: state,
            }),
            manual: false,
        }
    }

    #[fuchsia::test]
    fn test_is_same_target_product_by_serial() {
        let t1 = create_product_target(Some("a"), vec!["[::1]:22"], Some("123"));
        let t2 = create_product_target(Some("b"), vec!["[::2]:22"], Some("123"));
        assert!(is_same_target(&t1, &t2));
    }

    #[fuchsia::test]
    fn test_is_same_target_product_by_addr() {
        let t1 = create_product_target(Some("a"), vec!["[::1]:22", "[::3]:22"], None);
        let t2 = create_product_target(Some("b"), vec!["[::2]:22", "[::1]:22"], None);
        assert!(is_same_target(&t1, &t2));
    }

    #[fuchsia::test]
    fn test_is_not_same_target_product_different_serials() {
        let t1 = create_product_target(Some("a"), vec!["[::1]:22"], Some("123"));
        let t2 = create_product_target(Some("a"), vec!["[::1]:22"], Some("456"));
        assert!(!is_same_target(&t1, &t2));
    }

    #[fuchsia::test]
    fn test_is_not_same_target_product_different_addrs() {
        let t1 = create_product_target(Some("a"), vec!["[::1]:22"], None);
        let t2 = create_product_target(Some("b"), vec!["[::2]:22"], None);
        assert!(!is_same_target(&t1, &t2));
    }

    #[fuchsia::test]
    fn test_is_same_target_fastboot() {
        let t1 = create_fastboot_target("123", FastbootConnectionState::Usb);
        let t2 = create_fastboot_target("123", FastbootConnectionState::Usb);
        assert!(is_same_target(&t1, &t2));
    }

    #[fuchsia::test]
    fn test_is_not_same_target_fastboot_different_serials() {
        let t1 = create_fastboot_target("123", FastbootConnectionState::Usb);
        let t2 = create_fastboot_target("456", FastbootConnectionState::Usb);
        assert!(!is_same_target(&t1, &t2));
    }

    #[fuchsia::test]
    fn test_is_not_same_target_fastboot_different_connection() {
        let t1 = create_fastboot_target("123", FastbootConnectionState::Usb);
        let t2 = create_fastboot_target("123", FastbootConnectionState::Tcp(vec![]));
        assert!(!is_same_target(&t1, &t2));
    }

    #[fuchsia::test]
    fn test_is_not_same_target_cross_state() {
        let t1 = create_product_target(Some("a"), vec![], Some("123"));
        let t2 = create_fastboot_target("123", FastbootConnectionState::Usb);
        assert!(!is_same_target(&t1, &t2));
    }

    #[fuchsia::test]
    fn test_target_set_add_new() {
        let mut set = TargetSet::new();
        let t1 = create_product_target(Some("a"), vec!["[::1]:22"], None);
        set.process_event(TargetEvent::Added(t1.clone()));
        assert_eq!(set.targets.len(), 1);
        assert_eq!(set.targets[0], t1);
    }

    #[fuchsia::test]
    fn test_target_set_update_existing() {
        let mut set = TargetSet::new();
        let t1 = create_product_target(Some("a"), vec!["[::1]:22"], Some("123"));
        let t2 = create_product_target(Some("b"), vec!["[::2]:22"], Some("123"));
        set.process_event(TargetEvent::Added(t1));
        assert_eq!(set.targets.len(), 1);
        set.process_event(TargetEvent::Added(t2));
        assert_eq!(set.targets.len(), 1);
        assert_eq!(
            set.targets[0],
            create_product_target(Some("b"), vec!["[::1]:22", "[::2]:22"], Some("123"))
        );
    }

    #[fuchsia::test]
    fn test_target_set_remove_existing() {
        let mut set = TargetSet::new();
        let t1 = create_product_target(Some("a"), vec!["[::1]:22"], Some("123"));
        set.process_event(TargetEvent::Added(t1.clone()));
        assert_eq!(set.targets.len(), 1);
        set.process_event(TargetEvent::Removed(t1));
        assert!(set.targets.is_empty());
    }

    #[fuchsia::test]
    fn test_target_set_remove_non_existent() {
        let mut set = TargetSet::new();
        let t1 = create_product_target(Some("a"), vec!["[::1]:22"], Some("123"));
        let t2 = create_product_target(Some("b"), vec!["[::2]:22"], Some("456"));
        set.process_event(TargetEvent::Added(t1.clone()));
        assert_eq!(set.targets.len(), 1);
        set.process_event(TargetEvent::Removed(t2));
        assert_eq!(set.targets.len(), 1);
        assert_eq!(set.targets[0], t1);
    }

    #[fuchsia::test]
    fn test_target_set_merges_transitively_on_update() {
        let mut set = TargetSet::new();
        let t1 = create_product_target(Some("a"), vec!["[::1]:22"], None);
        let t2 = create_product_target(Some("b"), vec!["[::2]:22"], None);
        let t1_updated =
            create_product_target(Some("a-updated"), vec!["[::1]:22", "[::2]:22"], None);

        set.process_event(TargetEvent::Added(t1));
        set.process_event(TargetEvent::Added(t2));
        assert_eq!(set.targets.len(), 2);

        // Updating `t1` with `[::2]:22` links it to `t2`, so both entries fold into one.
        set.process_event(TargetEvent::Added(t1_updated.clone()));
        assert_eq!(set.targets, vec![t1_updated]);
    }

    #[fuchsia::test]
    fn test_target_set_preserves_usb_when_mdns_or_uart_arrives_later() {
        let usb = TargetAddr::UsbCtx(3);
        let net: TargetAddr = "192.168.1.50:22".parse().unwrap();
        let uart = TargetAddr::Uart("/dev/ttyUSB0".to_string());

        let usb_handle = TargetHandle {
            node_name: Some("dev-a".to_string()),
            state: TargetState::Product {
                addrs: vec![usb.clone()],
                serial: Some("S1".to_string()),
            },
            manual: false,
        };
        let mdns_handle = TargetHandle {
            node_name: Some("dev-a".to_string()),
            state: TargetState::Product { addrs: vec![net.clone()], serial: None },
            manual: false,
        };
        let uart_handle = TargetHandle {
            node_name: None,
            state: TargetState::Product {
                addrs: vec![uart.clone()],
                serial: Some("S1".to_string()),
            },
            manual: false,
        };

        let merged = TargetSet::merge_handles([usb_handle, mdns_handle, uart_handle]);
        assert_eq!(
            merged,
            vec![TargetHandle {
                node_name: Some("dev-a".to_string()),
                state: TargetState::Product {
                    addrs: vec![usb, net, uart],
                    serial: Some("S1".to_string()),
                },
                manual: false,
            }]
        );
    }

    #[fuchsia::test]
    fn test_target_set_transitive_three_handle_chain() {
        let net: TargetAddr = "192.168.1.50:22".parse().unwrap();
        let usb = TargetAddr::UsbCtx(4);
        let uart = TargetAddr::Uart("/dev/ttyUSB0".to_string());

        let h1 = TargetHandle {
            node_name: Some("a".to_string()),
            state: TargetState::Product { addrs: vec![net.clone()], serial: None },
            manual: false,
        };
        let h2 = TargetHandle {
            node_name: None,
            state: TargetState::Product {
                addrs: vec![usb.clone()],
                serial: Some("S1".to_string()),
            },
            manual: false,
        };
        let h3 = TargetHandle {
            node_name: Some("a".to_string()),
            state: TargetState::Product {
                addrs: vec![uart.clone()],
                serial: Some("S1".to_string()),
            },
            manual: false,
        };

        let merged = TargetSet::merge_handles([h1, h2, h3]);
        assert_eq!(
            merged,
            vec![TargetHandle {
                node_name: Some("a".to_string()),
                state: TargetState::Product {
                    addrs: vec![usb, net, uart],
                    serial: Some("S1".to_string()),
                },
                manual: false,
            }]
        );
    }

    #[fuchsia::test]
    fn test_target_set_distinct_serials_stay_separate_even_with_shared_nodename() {
        let dev1 = TargetHandle {
            node_name: Some("shared-name".to_string()),
            state: TargetState::Product {
                addrs: vec![TargetAddr::UsbCtx(1)],
                serial: Some("S1".to_string()),
            },
            manual: false,
        };
        let dev2 = TargetHandle {
            node_name: Some("shared-name".to_string()),
            state: TargetState::Product {
                addrs: vec![TargetAddr::UsbCtx(2)],
                serial: Some("S2".to_string()),
            },
            manual: false,
        };
        let ambiguous_mdns = TargetHandle {
            node_name: Some("shared-name".to_string()),
            state: TargetState::Product {
                addrs: vec!["192.168.1.50:22".parse().unwrap()],
                serial: None,
            },
            manual: false,
        };

        let merged = TargetSet::merge_handles([dev1, dev2, ambiguous_mdns]);
        assert_eq!(merged.len(), 2);
        let serials: Vec<Option<&str>> = merged
            .iter()
            .map(|h| match &h.state {
                TargetState::Product { serial, .. } => serial.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(serials, vec![Some("S1"), Some("S2")]);
    }
}
