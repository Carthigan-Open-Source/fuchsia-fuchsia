// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context as _, Error};
use fidl_fuchsia_hardware_usb_peripheral as fperipheral;
use fuchsia_component::client::Service;
use futures::StreamExt as _;
use futures::channel::mpsc;
use usb_peripheral_descriptors::{
    ADB_FUNCTION_DESCRIPTOR, FASTBOOT_FUNCTION_DESCRIPTOR, GOOGLE_USB_VID, derive_pid_and_product,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbMode {
    Recovery,
    Fastboot,
}

#[derive(Default)]
struct UsbSwitcher {
    base_config: Option<(fperipheral::DeviceDescriptor, Vec<Vec<fperipheral::FunctionDescriptor>>)>,
    active_mode: Option<UsbMode>,
}

fn detect_active_mode(configs: &[Vec<fperipheral::FunctionDescriptor>]) -> Option<UsbMode> {
    let has_adb = configs.iter().flatten().any(|d| *d == ADB_FUNCTION_DESCRIPTOR);
    let has_fastboot = configs.iter().flatten().any(|d| *d == FASTBOOT_FUNCTION_DESCRIPTOR);
    match (has_adb, has_fastboot) {
        (true, false) => Some(UsbMode::Recovery),
        (false, true) => Some(UsbMode::Fastboot),
        _ => None,
    }
}

fn target_function(mode: UsbMode) -> fperipheral::FunctionDescriptor {
    match mode {
        UsbMode::Recovery => ADB_FUNCTION_DESCRIPTOR,
        UsbMode::Fastboot => FASTBOOT_FUNCTION_DESCRIPTOR,
    }
}

fn build_device_descriptor(
    base_desc: &fperipheral::DeviceDescriptor,
    configs: &[Vec<fperipheral::FunctionDescriptor>],
) -> Option<fperipheral::DeviceDescriptor> {
    let (id_product, product) = derive_pid_and_product(configs)?;
    let b_num_configurations = u8::try_from(configs.len()).ok()?;
    let id_vendor = if base_desc.id_vendor != 0 { base_desc.id_vendor } else { GOOGLE_USB_VID };
    Some(fperipheral::DeviceDescriptor {
        id_vendor,
        id_product,
        product,
        b_num_configurations,
        ..base_desc.clone()
    })
}

fn build_mode_configs(
    base_configs: &[Vec<fperipheral::FunctionDescriptor>],
    mode: UsbMode,
) -> Vec<Vec<fperipheral::FunctionDescriptor>> {
    if detect_active_mode(base_configs) == Some(mode) {
        return base_configs.to_vec();
    }

    let (target_fn, other_fn) = match mode {
        UsbMode::Recovery => (ADB_FUNCTION_DESCRIPTOR, FASTBOOT_FUNCTION_DESCRIPTOR),
        UsbMode::Fastboot => (FASTBOOT_FUNCTION_DESCRIPTOR, ADB_FUNCTION_DESCRIPTOR),
    };

    let [base_funcs] = base_configs else {
        return vec![vec![target_fn]];
    };

    let mut funcs = Vec::with_capacity(base_funcs.len() + 1);
    let mut inserted_target = false;
    for func in base_funcs {
        if *func == target_fn || *func == other_fn {
            if !inserted_target {
                funcs.push(target_fn);
                inserted_target = true;
            }
        } else {
            funcs.push(*func);
        }
    }
    if !inserted_target {
        funcs.push(target_fn);
    }
    vec![funcs]
}

impl UsbSwitcher {
    /// Queries and caches the boot USB peripheral descriptor and configuration on first use,
    /// seeding `active_mode` when the peripheral is already configured in `Recovery` or
    /// `Fastboot` to avoid an unnecessary USB re-enumeration on startup.
    async fn ensure_base_config_loaded(
        &mut self,
        device: &fperipheral::DeviceProxy,
    ) -> Result<(), Error> {
        if self.base_config.is_none() {
            let (device_desc, configs) = device
                .get_configuration()
                .await
                .context("FIDL error calling usb-peripheral GetConfiguration")?
                .map_err(zx::Status::err_from_raw)
                .context("usb-peripheral GetConfiguration failed")?;
            self.active_mode = detect_active_mode(&configs);
            self.base_config = Some((device_desc, configs));
        }
        Ok(())
    }

    async fn apply_mode_with_device(
        &mut self,
        device: &fperipheral::DeviceProxy,
        mode: UsbMode,
    ) -> Result<(), Error> {
        self.ensure_base_config_loaded(device).await?;
        if self.active_mode == Some(mode) {
            return Ok(());
        }

        let (base_desc, base_configs) = self.base_config.as_ref().unwrap();
        let mut config_descriptors = build_mode_configs(base_configs, mode);
        let device_desc = if config_descriptors == *base_configs {
            base_desc.clone()
        } else {
            match build_device_descriptor(base_desc, &config_descriptors) {
                Some(desc) => desc,
                None => {
                    log::warn!(
                        "No standard USB PID for composite config, falling back to standalone {mode:?}"
                    );
                    config_descriptors = vec![vec![target_function(mode)]];
                    build_device_descriptor(base_desc, &config_descriptors)
                        .expect("standalone ADB/Fastboot config must have a standard PID")
                }
            }
        };

        self.active_mode = None;
        device
            .clear_functions()
            .await
            .context("FIDL error calling usb-peripheral ClearFunctions")?;

        device
            .set_configuration(&device_desc, &config_descriptors)
            .await
            .context("FIDL error calling usb-peripheral SetConfiguration")?
            .map_err(zx::Status::err_from_raw)
            .context("usb-peripheral SetConfiguration failed")?;

        self.active_mode = Some(mode);
        log::info!("Switched USB peripheral to {mode:?} mode.");
        Ok(())
    }

    async fn apply_mode(&mut self, mode: UsbMode) -> Result<(), Error> {
        if self.active_mode == Some(mode) {
            return Ok(());
        }
        let service = Service::open(fperipheral::ServiceMarker)
            .context("Failed to open fuchsia.hardware.usb.peripheral.Service")?;
        let instance = service
            .watch_for_any()
            .await
            .context("Failed to watch for usb-peripheral service instance")?;
        let device =
            instance.connect_to_device().context("Failed to connect to usb-peripheral Device")?;
        self.apply_mode_with_device(&device, mode).await
    }
}

pub async fn run_usb_switcher(mut receiver: mpsc::UnboundedReceiver<UsbMode>) {
    let mut switcher = UsbSwitcher::default();

    while let Some(mut target_mode) = receiver.next().await {
        while let Ok(newer_mode) = receiver.try_recv() {
            target_mode = newer_mode;
        }
        if let Err(e) = switcher.apply_mode(target_mode).await {
            log::warn!("Failed to switch USB peripheral to {target_mode:?} mode: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuchsia_async as fasync;
    use usb_peripheral_descriptors::{
        CDC_FUNCTION_DESCRIPTOR, GOOGLE_USB_ADB_PID, GOOGLE_USB_CDC_AND_ADB_AND_VSOCK_BRIDGE_PID,
        GOOGLE_USB_CDC_AND_ADB_PID, GOOGLE_USB_CDC_AND_FASTBOOT_AND_VSOCK_BRIDGE_PID,
        GOOGLE_USB_FASTBOOT_PID, UMS_FUNCTION_DESCRIPTOR, VSOCK_BRIDGE_FUNCTION_DESCRIPTOR,
    };

    fn dummy_device_descriptor() -> fperipheral::DeviceDescriptor {
        fperipheral::DeviceDescriptor {
            bcd_usb: 0x0200,
            b_device_class: 0,
            b_device_sub_class: 0,
            b_device_protocol: 0,
            b_max_packet_size0: 64,
            id_vendor: GOOGLE_USB_VID,
            id_product: 0,
            bcd_device: 0x0100,
            manufacturer: "Zircon".to_string(),
            product: String::new(),
            serial: "SER123".to_string(),
            b_num_configurations: 0,
        }
    }

    fn expected_desc(id_product: u16, product: &str) -> fperipheral::DeviceDescriptor {
        fperipheral::DeviceDescriptor {
            id_product,
            product: product.to_string(),
            b_num_configurations: 1,
            ..dummy_device_descriptor()
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Get,
        Clear,
        Set(fperipheral::DeviceDescriptor, Vec<Vec<fperipheral::FunctionDescriptor>>),
    }

    struct MockPeripheral {
        proxy: fperipheral::DeviceProxy,
        server_task: fasync::Task<Vec<Event>>,
    }

    impl MockPeripheral {
        fn new(initial_configs: Vec<Vec<fperipheral::FunctionDescriptor>>) -> Self {
            let initial_desc = if initial_configs.is_empty() {
                dummy_device_descriptor()
            } else {
                build_device_descriptor(&dummy_device_descriptor(), &initial_configs)
                    .expect("test config must have a standard PID; use with_descriptor otherwise")
            };
            Self::with_descriptor(initial_desc, initial_configs)
        }

        fn with_descriptor(
            initial_desc: fperipheral::DeviceDescriptor,
            initial_configs: Vec<Vec<fperipheral::FunctionDescriptor>>,
        ) -> Self {
            let (proxy, mut stream) =
                fidl::endpoints::create_proxy_and_stream::<fperipheral::DeviceMarker>();
            let server_task = fasync::Task::spawn(async move {
                let mut events = Vec::new();
                while let Some(Ok(req)) = stream.next().await {
                    match req {
                        fperipheral::DeviceRequest::GetConfiguration { responder } => {
                            events.push(Event::Get);
                            responder
                                .send(Ok((&initial_desc, initial_configs.as_slice())))
                                .unwrap();
                        }
                        fperipheral::DeviceRequest::ClearFunctions { responder } => {
                            events.push(Event::Clear);
                            responder.send().unwrap();
                        }
                        fperipheral::DeviceRequest::SetConfiguration {
                            device_desc,
                            config_descriptors,
                            responder,
                        } => {
                            events.push(Event::Set(device_desc, config_descriptors));
                            responder.send(Ok(())).unwrap();
                        }
                        other => panic!("unexpected request: {other:?}"),
                    }
                }
                events
            });
            Self { proxy, server_task }
        }

        async fn into_events(self) -> Vec<Event> {
            drop(self.proxy);
            self.server_task.await
        }
    }

    #[fuchsia::test]
    async fn test_switch_preserves_cdc_and_vsock_when_replacing_adb_with_fastboot() {
        let initial_configs = vec![vec![
            CDC_FUNCTION_DESCRIPTOR,
            ADB_FUNCTION_DESCRIPTOR,
            VSOCK_BRIDGE_FUNCTION_DESCRIPTOR,
        ]];
        let peripheral = MockPeripheral::new(initial_configs.clone());

        let mut switcher = UsbSwitcher::default();
        // Initial Recovery mode should be a no-op when ADB is already configured.
        switcher.apply_mode_with_device(&peripheral.proxy, UsbMode::Recovery).await.unwrap();
        switcher.apply_mode_with_device(&peripheral.proxy, UsbMode::Fastboot).await.unwrap();
        switcher.apply_mode_with_device(&peripheral.proxy, UsbMode::Recovery).await.unwrap();

        assert_eq!(
            peripheral.into_events().await,
            vec![
                Event::Get,
                Event::Clear,
                Event::Set(
                    expected_desc(
                        GOOGLE_USB_CDC_AND_FASTBOOT_AND_VSOCK_BRIDGE_PID,
                        "Fastboot & CDC Ethernet & VSOCK Bridge",
                    ),
                    vec![vec![
                        CDC_FUNCTION_DESCRIPTOR,
                        FASTBOOT_FUNCTION_DESCRIPTOR,
                        VSOCK_BRIDGE_FUNCTION_DESCRIPTOR,
                    ]],
                ),
                Event::Clear,
                Event::Set(
                    expected_desc(
                        GOOGLE_USB_CDC_AND_ADB_AND_VSOCK_BRIDGE_PID,
                        "CDC Ethernet & ADB & VSOCK Bridge",
                    ),
                    initial_configs,
                ),
            ]
        );
    }

    #[fuchsia::test]
    async fn test_initial_recovery_mode_configures_adb_when_absent() {
        let peripheral = MockPeripheral::new(vec![vec![CDC_FUNCTION_DESCRIPTOR]]);

        let mut switcher = UsbSwitcher::default();
        switcher.apply_mode_with_device(&peripheral.proxy, UsbMode::Recovery).await.unwrap();

        assert_eq!(
            peripheral.into_events().await,
            vec![
                Event::Get,
                Event::Clear,
                Event::Set(
                    expected_desc(GOOGLE_USB_CDC_AND_ADB_PID, "CDC Ethernet & ADB"),
                    vec![vec![CDC_FUNCTION_DESCRIPTOR, ADB_FUNCTION_DESCRIPTOR]],
                ),
            ]
        );
    }

    #[fuchsia::test]
    async fn test_unconfigured_peripheral_falls_back_to_standalone_mode() {
        let peripheral = MockPeripheral::new(vec![]);

        let mut switcher = UsbSwitcher::default();
        switcher.apply_mode_with_device(&peripheral.proxy, UsbMode::Recovery).await.unwrap();
        switcher.apply_mode_with_device(&peripheral.proxy, UsbMode::Fastboot).await.unwrap();

        assert_eq!(
            peripheral.into_events().await,
            vec![
                Event::Get,
                Event::Clear,
                Event::Set(
                    expected_desc(GOOGLE_USB_ADB_PID, "ADB"),
                    vec![vec![ADB_FUNCTION_DESCRIPTOR]],
                ),
                Event::Clear,
                Event::Set(
                    expected_desc(GOOGLE_USB_FASTBOOT_PID, "Fastboot"),
                    vec![vec![FASTBOOT_FUNCTION_DESCRIPTOR]],
                ),
            ]
        );
    }

    #[fuchsia::test]
    async fn test_unsupported_composite_pid_falls_back_to_standalone_mode() {
        let initial_configs = vec![vec![UMS_FUNCTION_DESCRIPTOR, ADB_FUNCTION_DESCRIPTOR]];
        let initial_desc = expected_desc(0x1234, "Custom UMS & ADB");
        let peripheral =
            MockPeripheral::with_descriptor(initial_desc.clone(), initial_configs.clone());

        let mut switcher = UsbSwitcher::default();
        switcher.apply_mode_with_device(&peripheral.proxy, UsbMode::Fastboot).await.unwrap();
        switcher.apply_mode_with_device(&peripheral.proxy, UsbMode::Recovery).await.unwrap();

        assert_eq!(
            peripheral.into_events().await,
            vec![
                Event::Get,
                Event::Clear,
                Event::Set(
                    expected_desc(GOOGLE_USB_FASTBOOT_PID, "Fastboot"),
                    vec![vec![FASTBOOT_FUNCTION_DESCRIPTOR]],
                ),
                Event::Clear,
                Event::Set(initial_desc, initial_configs),
            ]
        );
    }
}
