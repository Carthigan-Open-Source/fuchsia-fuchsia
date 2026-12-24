// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod runtime_controlled;

pub use runtime_controlled::*;

use crate::driver::Driver;
use crate::utils::get_program_string;
use fdf_component::Incoming;
use fidl::endpoints::{ClientEnd, ServerEnd};
use fidl_fuchsia_data as fdata;
use fidl_fuchsia_driver_framework as fidl_fdf;
use fidl_fuchsia_power_broker::{
    DependencyToken, ElementControlMarker, ElementRunnerMarker, TopologyProxy,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverPowerState {
    Resumed,
    SuspendRequested,
    Suspended,
    ResumeRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerHookState {
    Idle,
    InFlight,
    Draining,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerConfiguration {
    DriverOwned,
    RuntimeControlled,
    NoElement,
}

impl From<&fdata::Dictionary> for PowerConfiguration {
    fn from(program: &fdata::Dictionary) -> Self {
        let power_aware =
            get_program_string(program, "suspend_enabled").is_ok_and(|val| matches!(val, "true"));

        let power_managed_dispatchers_enabled =
            get_program_string(program, "power_managed_dispatchers_enabled")
                .is_ok_and(|val| matches!(val, "true"));

        match (power_aware, power_managed_dispatchers_enabled) {
            (_, true) => PowerConfiguration::RuntimeControlled,
            (true, false) => PowerConfiguration::DriverOwned,
            (false, false) => PowerConfiguration::NoElement,
        }
    }
}

#[derive(Debug)]
pub struct PowerElementHandles {
    pub control: Option<ClientEnd<ElementControlMarker>>,
    pub runner: Option<ServerEnd<ElementRunnerMarker>>,
    pub element_token: DependencyToken,
    pub topology: Option<TopologyProxy>,
}

#[derive(Debug)]
pub enum PowerElementState {
    DriverOwned(Option<ClientEnd<ElementControlMarker>>),
    RuntimeControlled(PowerElementHandles),
    NoElement,
}

pub fn process_power_elements(
    power_element_args: Option<fidl_fdf::PowerElementArgs>,
    power_config: PowerConfiguration,
    incoming: &Incoming,
) -> (PowerElementState, Option<fidl_fdf::PowerElementArgs>) {
    let Some(args) = power_element_args else {
        return (PowerElementState::NoElement, None);
    };

    let fidl_fdf::PowerElementArgs {
        control_client: Some(control_client),
        runner_server: Some(runner_server),
        token: Some(token),
        ..
    } = args
    else {
        return (PowerElementState::NoElement, None);
    };

    match power_config {
        PowerConfiguration::DriverOwned => {
            let power_element = PowerElementState::DriverOwned(Some(control_client));
            let for_driver = Some(fidl_fdf::PowerElementArgs {
                control_client: None,
                runner_server: Some(runner_server),
                token: Some(token),
                ..Default::default()
            });
            (power_element, for_driver)
        }
        PowerConfiguration::RuntimeControlled => {
            let topology = match incoming.connect_protocol::<TopologyProxy>() {
                Ok(t) => Some(t),
                Err(e) => {
                    log::warn!("Failed to connect to Topology via incoming: {e:?}");
                    // Continue setup even if connecting to Topology fails.
                    None
                }
            };
            let token_clone = token
                .duplicate_handle(fidl::Rights::SAME_RIGHTS)
                .expect("Failed to duplicate token");
            let power_element = PowerElementState::RuntimeControlled(PowerElementHandles {
                control: Some(control_client),
                runner: Some(runner_server),
                element_token: token,
                topology,
            });
            let for_driver =
                Some(fidl_fdf::PowerElementArgs { token: Some(token_clone), ..Default::default() });
            (power_element, for_driver)
        }
        PowerConfiguration::NoElement => (PowerElementState::NoElement, None),
    }
}

pub fn power_state(driver: &Driver) -> DriverPowerState {
    driver.inner.lock().power_state
}

pub async fn stop_stale_power_runner(driver: &Driver) {
    let (stale_runner, wait_for_hook) = {
        let mut inner = driver.inner.lock();
        let in_flight = inner.power_hook_state == PowerHookState::InFlight;
        if in_flight || inner.power_state != DriverPowerState::Resumed {
            inner.power_hook_state = PowerHookState::Draining;
            (inner.power_element_runner_task.take(), in_flight)
        } else {
            (None, false)
        }
    };
    match (stale_runner, wait_for_hook) {
        (Some(runner), true) => runner.await,
        (stale_runner, _) => drop(stale_runner),
    }
}

pub fn release_stop_lease(driver: &Driver) {
    let stop_lease = driver.inner.lock().stop_lease.take();
    drop(stop_lease);
}

pub fn stop_power_runner(driver: &Driver) {
    // Drop the power element runner task outside `inner` to prevent it from sending any
    // more requests on the runtime_handle which we are about to take.
    let power_element_runner_task = driver.inner.lock().power_element_runner_task.take();
    drop(power_element_runner_task);

    // Clean up our resume requester from the runtime. Bind `registration` so the `inner`
    // mutex guard is dropped before `unregister()` runs; otherwise a runtime drain waiting
    // for an in-flight resume requester (which locks `inner`) would AB-BA deadlock.
    let registration = driver.inner.lock().resume_requester.take();
    if let Some(registration) = registration {
        registration.unregister();
    }
}

pub fn drop_power_element(driver: &Driver) {
    // Drop the element control channel outside `inner` to destroy the power element.
    let control = match &mut driver.inner.lock().power_element {
        PowerElementState::RuntimeControlled(PowerElementHandles { control, .. })
        | PowerElementState::DriverOwned(control) => control.take(),
        PowerElementState::NoElement => None,
    };
    drop(control);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn power_configuration_from_program() {
        let empty = fdata::Dictionary::default();
        assert_eq!(PowerConfiguration::from(&empty), PowerConfiguration::NoElement);

        let false_both = fdata::Dictionary {
            entries: Some(vec![
                fdata::DictionaryEntry {
                    key: "suspend_enabled".to_string(),
                    value: Some(Box::new(fdata::DictionaryValue::Str("false".to_string()))),
                },
                fdata::DictionaryEntry {
                    key: "power_managed_dispatchers_enabled".to_string(),
                    value: Some(Box::new(fdata::DictionaryValue::Str("false".to_string()))),
                },
            ]),
            ..Default::default()
        };
        assert_eq!(PowerConfiguration::from(&false_both), PowerConfiguration::NoElement);

        let driver_owned = fdata::Dictionary {
            entries: Some(vec![fdata::DictionaryEntry {
                key: "suspend_enabled".to_string(),
                value: Some(Box::new(fdata::DictionaryValue::Str("true".to_string()))),
            }]),
            ..Default::default()
        };
        assert_eq!(PowerConfiguration::from(&driver_owned), PowerConfiguration::DriverOwned);

        let runtime_controlled = fdata::Dictionary {
            entries: Some(vec![fdata::DictionaryEntry {
                key: "power_managed_dispatchers_enabled".to_string(),
                value: Some(Box::new(fdata::DictionaryValue::Str("true".to_string()))),
            }]),
            ..Default::default()
        };
        assert_eq!(
            PowerConfiguration::from(&runtime_controlled),
            PowerConfiguration::RuntimeControlled
        );
    }

    #[fuchsia::test]
    async fn process_power_elements_respects_configuration() {
        let incoming: Incoming = namespace::Namespace::new().into();

        // 1. NoElement with no handles -> NoElement
        let (state, for_driver) =
            process_power_elements(None, PowerConfiguration::NoElement, &incoming);
        assert!(matches!(state, PowerElementState::NoElement));
        assert!(for_driver.is_none());

        // 2. DriverOwned with handles -> DriverOwned, runner and token remain in for_driver
        let (control_client, _control_server) =
            fidl::endpoints::create_endpoints::<ElementControlMarker>();
        let (_runner_client, runner_server) =
            fidl::endpoints::create_endpoints::<ElementRunnerMarker>();
        let pe_args = fidl_fdf::PowerElementArgs {
            control_client: Some(control_client),
            runner_server: Some(runner_server),
            token: Some(zx::Event::create()),
            ..Default::default()
        };
        let (state, for_driver) =
            process_power_elements(Some(pe_args), PowerConfiguration::DriverOwned, &incoming);
        assert!(matches!(state, PowerElementState::DriverOwned(Some(_))));
        let pe_args = for_driver.as_ref().unwrap();
        assert!(pe_args.control_client.is_none());
        assert!(pe_args.runner_server.is_some());
        assert!(pe_args.token.is_some());

        // 3. RuntimeControlled with handles -> RuntimeControlled, only token remains in for_driver
        let (control_client, _control_server) =
            fidl::endpoints::create_endpoints::<ElementControlMarker>();
        let (_runner_client, runner_server) =
            fidl::endpoints::create_endpoints::<ElementRunnerMarker>();
        let pe_args = fidl_fdf::PowerElementArgs {
            control_client: Some(control_client),
            runner_server: Some(runner_server),
            token: Some(zx::Event::create()),
            ..Default::default()
        };
        let (state, for_driver) =
            process_power_elements(Some(pe_args), PowerConfiguration::RuntimeControlled, &incoming);
        assert!(matches!(state, PowerElementState::RuntimeControlled(_)));
        let pe_args = for_driver.as_ref().unwrap();
        assert!(pe_args.control_client.is_none());
        assert!(pe_args.runner_server.is_none());
        assert!(pe_args.token.is_some());

        // 4. NoElement even if handles are provided -> NoElement and None for driver
        let (control_client, _control_server) =
            fidl::endpoints::create_endpoints::<ElementControlMarker>();
        let (_runner_client, runner_server) =
            fidl::endpoints::create_endpoints::<ElementRunnerMarker>();
        let pe_args = fidl_fdf::PowerElementArgs {
            control_client: Some(control_client),
            runner_server: Some(runner_server),
            token: Some(zx::Event::create()),
            ..Default::default()
        };
        let (state, for_driver) =
            process_power_elements(Some(pe_args), PowerConfiguration::NoElement, &incoming);
        assert!(matches!(state, PowerElementState::NoElement));
        assert!(for_driver.is_none());
    }

    #[fuchsia::test]
    async fn process_power_elements_missing_required_handle_returns_no_element() {
        let incoming: Incoming = namespace::Namespace::new().into();
        for config in [PowerConfiguration::DriverOwned, PowerConfiguration::RuntimeControlled] {
            let (_runner_client_1, runner_server_1) =
                fidl::endpoints::create_endpoints::<ElementRunnerMarker>();
            let missing_control = fidl_fdf::PowerElementArgs {
                control_client: None,
                runner_server: Some(runner_server_1),
                token: Some(zx::Event::create()),
                ..Default::default()
            };
            let (control_client_2, _control_server_2) =
                fidl::endpoints::create_endpoints::<ElementControlMarker>();
            let missing_runner = fidl_fdf::PowerElementArgs {
                control_client: Some(control_client_2),
                runner_server: None,
                token: Some(zx::Event::create()),
                ..Default::default()
            };
            let (control_client_3, _control_server_3) =
                fidl::endpoints::create_endpoints::<ElementControlMarker>();
            let (_runner_client_3, runner_server_3) =
                fidl::endpoints::create_endpoints::<ElementRunnerMarker>();
            let missing_token = fidl_fdf::PowerElementArgs {
                control_client: Some(control_client_3),
                runner_server: Some(runner_server_3),
                token: None,
                ..Default::default()
            };
            for (case, pe_args) in [
                ("missing control_client", missing_control),
                ("missing runner_server", missing_runner),
                ("missing token", missing_token),
            ] {
                let (state, for_driver) = process_power_elements(Some(pe_args), config, &incoming);
                assert!(
                    matches!(state, PowerElementState::NoElement),
                    "config={config:?}, case={case}: expected NoElement, got {state:?}"
                );
                assert!(
                    for_driver.is_none(),
                    "config={config:?}, case={case}: expected None for_driver, got {for_driver:?}"
                );
            }
        }
    }
}
