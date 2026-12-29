// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod args;
mod descriptors;

use crate::args::{Args, UsbDevice};
use crate::descriptors::*;
use anyhow::{Context, Result, format_err};
use fidl_fuchsia_io as fio;
use fuchsia_async::TimeoutExt;
use futures::TryStreamExt;
use std::collections::HashMap;
use zx_status as zx;

// This isn't actually unused, but rustc can't seem to tell otherwise.
#[allow(unused_imports)]
use zerocopy::{IntoBytes, Ref};

const USB_CLASS_HUB: u8 = 0x09;
const DEVICE_DESC_SIZE: usize = fidl_fuchsia_hardware_usb_device::DEVICE_DESC_SIZE as usize;
const FIDL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

async fn with_fidl_timeout<T>(
    future: impl std::future::Future<Output = Result<T, fidl::Error>>,
) -> Result<T, fidl::Error> {
    future
        .on_timeout(FIDL_TIMEOUT, || Err(fidl::Error::ClientRead(zx::Status::TIMED_OUT.into())))
        .await
}

pub async fn lsusb(usb_device_dir: fio::DirectoryProxy, args: Args) -> Result<()> {
    if args.tree {
        list_tree(&usb_device_dir, &args).await
    } else {
        list_devices(&usb_device_dir, &args).await
    }
}

async fn list_devices(usb_device_dir: &fio::DirectoryProxy, args: &Args) -> Result<()> {
    let mut stream = device_watcher::watch_for_files(usb_device_dir).await?;

    println!("ID    VID:PID   SPEED  MANUFACTURER PRODUCT");

    while let Some(filename) = stream
        .try_next()
        // This will wait forever, so if there are no more devices, lets stop waiting.
        .on_timeout(FIDL_TIMEOUT, || Ok(None))
        .await
        .context("FIDL call to get next device returned an error")?
    {
        let filename =
            filename.to_str().ok_or_else(|| format_err!("to_str for filename failed"))?;

        let (device, server_end) =
            fidl::endpoints::create_proxy::<fidl_fuchsia_hardware_usb_device::DeviceMarker>();
        usb_device_dir.open(
            &filename,
            fio::Flags::PROTOCOL_SERVICE,
            &Default::default(),
            server_end.into_channel(),
        )?;

        match list_device(&device, filename, 0, 0, &args).await {
            Ok(()) => {}
            Err(e) => eprintln!("Error: {:?}", e),
        }
    }
    Ok(())
}
async fn list_device(
    device: &fidl_fuchsia_hardware_usb_device::DeviceProxy,
    filename: &str,
    depth: usize,
    max_depth: usize,
    args: &Args,
) -> Result<()> {
    let devname = &format!("/dev/class/usb-device/{:03}", filename);

    let device_desc_buf = with_fidl_timeout(device.get_device_descriptor())
        .await
        .context(format!("DeviceGetDeviceDescriptor failed for {}", devname))?;

    list_device_with_descriptor(device, filename, &device_desc_buf, depth, max_depth, args).await
}

async fn list_device_with_descriptor(
    device: &fidl_fuchsia_hardware_usb_device::DeviceProxy,
    filename: &str,
    device_desc_buf: &[u8; DEVICE_DESC_SIZE],
    depth: usize,
    max_depth: usize,
    args: &Args,
) -> Result<()> {
    let devname = &format!("/dev/class/usb-device/{:03}", filename);

    let device_desc = Ref::<_, DeviceDescriptor>::from_bytes(device_desc_buf.as_ref()).unwrap();

    if let Some(UsbDevice { vendor_id, product_id }) = args.device {
        // Return early if this isn't the device that was asked about.
        if { device_desc.id_vendor } != vendor_id {
            return Ok(());
        }
        if product_id.is_some() && { device_desc.id_product } != product_id.unwrap() {
            return Ok(());
        }
    }

    let speed = with_fidl_timeout(device.get_device_speed())
        .await
        .context(format!("DeviceGetDeviceSpeed failed for {}", devname))?;

    let string_manu_desc = get_string_descriptor(device, device_desc.i_manufacturer)
        .on_timeout(FIDL_TIMEOUT, || Err(format_err!("Timeout")))
        .await
        .context(format!("DeviceGetStringDescriptor failed for {}", devname))?;

    let string_prod_desc = get_string_descriptor(device, device_desc.i_product)
        .on_timeout(FIDL_TIMEOUT, || Err(format_err!("Timeout")))
        .await
        .context(format!("DeviceGetStringDescriptor failed for {}", devname))?;

    let left_pad = depth * 4;
    let right_pad = (max_depth - depth) * 4;

    println!(
        "{0:left_pad$}{1:03}  {0:right_pad$}{2:04X}:{3:04X}  {4:<5}  {5} {6}",
        "",
        filename,
        { device_desc.id_vendor },
        { device_desc.id_product },
        UsbSpeed(speed),
        string_manu_desc,
        string_prod_desc,
        left_pad = left_pad,
        right_pad = right_pad,
    );

    if args.verbose {
        println!("Device Descriptor:");
        println!("  {:<33}{}", "bLength", device_desc.b_length);
        println!("  {:<33}{}", "bDescriptorType", device_desc.b_descriptor_type);
        println!("  {:<33}{}.{}", "bcdUSB", device_desc.bcd_usb >> 8, device_desc.bcd_usb & 0xFF);
        println!("  {:<33}{}", "bDeviceClass", device_desc.b_device_class);
        println!("  {:<33}{}", "bDeviceSubClass", device_desc.b_device_sub_class);
        println!("  {:<33}{}", "bDeviceProtocol", device_desc.b_device_protocol);
        println!("  {:<33}{}", "bMaxPacketSize0", device_desc.b_max_packet_size0);
        println!("  {:<33}{:#06X}", "idVendor", { device_desc.id_vendor });
        println!("  {:<33}{:#06X}", "idProduct", { device_desc.id_product });
        println!(
            "  {:<33}{}.{}",
            "bcdDevice",
            device_desc.bcd_device >> 8,
            device_desc.bcd_device & 0xFF
        );
        println!("  {:<33}{} {}", "iManufacturer", device_desc.i_manufacturer, string_manu_desc);
        println!("  {:<33}{} {}", "iProduct", device_desc.i_product, string_prod_desc);

        let serial_number = get_string_descriptor(device, device_desc.i_serial_number)
            .on_timeout(FIDL_TIMEOUT, || Err(format_err!("Timeout")))
            .await
            .context(format!("DeviceGetStringDescriptor failed for {}", devname))?;

        println!("  {:<33}{} {}", "iSerialNumber", device_desc.i_serial_number, serial_number);
        println!("  {:<33}{}", "bNumConfigurations", device_desc.b_num_configurations);

        let mut config = args.configuration;
        if config.is_none() {
            config = Some(
                with_fidl_timeout(device.get_configuration())
                    .await
                    .context(format!("DeviceGetConfiguration failed for {}", devname))?,
            );
        }

        let (status, config_desc_data) =
            with_fidl_timeout(device.get_configuration_descriptor(config.unwrap()))
                .await
                .context(format!("DeviceGetConfigurationDescriptor failed for {}", devname))?;

        zx::Status::ok(status)
            .map_err(|e| return anyhow::anyhow!("Failed to get configuration descriptor: {}", e))?;

        for descriptor in DescriptorIterator::new(&config_desc_data) {
            match descriptor {
                Descriptor::Config(config_desc) => {
                    println!("{:>2}Configuration Descriptor:", "");
                    println!("{:>4}{:<31}{}", "", "bLength", config_desc.b_length);
                    println!("{:>4}{:<31}{}", "", "bDescriptorType", config_desc.b_descriptor_type);
                    println!("{:>4}{:<31}{}", "", "wTotalLength", { config_desc.w_total_length });
                    println!("{:>4}{:<31}{}", "", "bNumInterfaces", config_desc.b_num_interfaces);
                    println!(
                        "{:>4}{:<31}{}",
                        "", "bConfigurationValue", config_desc.b_configuration_value
                    );
                    let config_str = get_string_descriptor(device, config_desc.i_configuration)
                        .on_timeout(FIDL_TIMEOUT, || Err(format_err!("Timeout")))
                        .await
                        .context(format!("DeviceGetStringDescriptor failed for {}", devname))?;
                    println!(
                        "{:>4}{:<31}{} {}",
                        "", "iConfiguration", config_desc.i_configuration, config_str
                    );
                    println!("{:>4}{:<31}{:#04X}", "", "bmAttributes", config_desc.bm_attributes);
                    println!("{:>4}{:<31}{}", "", "bMaxPower", config_desc.b_max_power);
                }
                Descriptor::Interface(info) => {
                    println!("{:>4}Interface Descriptor:", "");
                    println!("{:>6}{:<29}{}", "", "bLength", info.b_length);
                    println!("{:>6}{:<29}{}", "", "bDescriptorType", info.b_descriptor_type);
                    println!("{:>6}{:<29}{}", "", "bInterfaceNumber", info.b_interface_number);
                    println!("{:>6}{:<29}{}", "", "bAlternateSetting", info.b_alternate_setting);
                    println!("{:>6}{:<29}{}", "", "bNumEndpoints", info.b_num_endpoints);
                    println!("{:>6}{:<29}{}", "", "bInterfaceClass", info.b_interface_class);
                    println!("{:>6}{:<29}{}", "", "bInterfaceSubClass", info.b_interface_sub_class);
                    println!("{:>6}{:<29}{}", "", "bInterfaceProtocol", info.b_interface_protocol);

                    let interface_str = get_string_descriptor(device, info.i_interface)
                        .on_timeout(FIDL_TIMEOUT, || Err(format_err!("Timeout")))
                        .await
                        .context(format!("DeviceGetStringDescriptor failed for {}", devname))?;
                    println!("{:>6}{:<29}{} {}", "", "iInterface", info.i_interface, interface_str);
                }
                Descriptor::Endpoint(info) => {
                    println!("{:>6}Endpoint Descriptor:", "");
                    println!("{:>8}{:<27}{}", "", "bLength", info.b_length);
                    println!("{:>8}{:<27}{}", "", "bDescriptorType", info.b_descriptor_type);
                    println!("{:>8}{:<27}{:#04X}", "", "bEndpointAddress", info.b_endpoint_address);
                    println!("{:>8}{:<27}{:#04X}", "", "bmAttributes", info.bm_attributes);
                    println!("{:>8}{:<27}{}", "", "wMaxPacketSize", { info.w_max_packet_size });
                    println!("{:>8}{:<27}{}", "", "bInterval", info.b_interval);
                }
                Descriptor::Hid(descriptor) => {
                    let info = descriptor.get();
                    println!("{:>6}HID Descriptor:", "");
                    println!("{:>8}{:<27}{}", "", "bLength", info.b_length);
                    println!("{:>8}{:<27}{}", "", "bDescriptorType", info.b_descriptor_type);
                    println!(
                        "{:>8}{:<27}{}{}",
                        "",
                        "bcdHID",
                        info.bcd_hid >> 8,
                        info.bcd_hid & 0xFF
                    );
                    println!("{:>8}{:<27}{}", "", "bCountryCode", info.b_country_code);
                    println!("{:>8}{:<27}{}", "", "bNumDescriptors", info.b_num_descriptors);
                    for entry in descriptor {
                        println!("{:>10}{:<25}{}", "", "bDescriptorType", entry.b_descriptor_type);
                        println!("{:>10}{:<25}{}", "", "wDescriptorLength", {
                            entry.w_descriptor_length
                        });
                    }
                }
                Descriptor::SsEpCompanion(info) => {
                    println!("{:>8}SuperSpeed Endpoint Companion Descriptor:", "");
                    println!("{:>10}{:<25}{}", "", "bLength", info.b_length);
                    println!("{:>10}{:<25}{}", "", "bDescriptorType", info.b_descriptor_type);
                    println!("{:>10}{:<25}{:#04X}", "", "bMaxBurst", info.b_max_burst);
                    println!("{:>10}{:<25}{:#04X}", "", "bmAttributes", info.bm_attributes);
                    println!("{:>10}{:<25}{}", "", "wBytesPerInterval", info.w_bytes_per_interval);
                }
                Descriptor::SsIsochEpCompanion(info) => {
                    println!("{:>10}SuperSpeed Isochronous Endpoint Companion Descriptor:", "");
                    println!("{:>12}{:<23}{}", "", "bLength", info.b_length);
                    println!("{:>12}{:<23}{}", "", "bDescriptorType", info.b_descriptor_type);
                    println!("{:>12}{:<23}{}", "", "wReserved", { info.w_reserved });
                    println!("{:>12}{:<23}{}", "", "dwBytesPerInterval", {
                        info.dw_bytes_per_interval
                    });
                }
                Descriptor::InterfaceAssociation(info) => {
                    println!("{:>12}Interface Association Descriptor:", "");
                    println!("{:>14}{:<21}{}", "", "bLength", info.b_length);
                    println!("{:>14}{:<21}{}", "", "bDescriptorType", info.b_descriptor_type);
                    println!("{:>14}{:<21}{}", "", "bFirstInterface", info.b_first_interface);
                    println!("{:>14}{:<21}{}", "", "bInterfaceCount", info.b_interface_count);
                    println!("{:>14}{:<21}{}", "", "bFunctionClass", info.b_function_class);
                    println!("{:>14}{:<21}{}", "", "bFunctionSubClass", info.b_function_sub_class);
                    println!("{:>14}{:<21}{}", "", "bFunctionProtocol", info.b_function_protocol);
                    println!("{:>14}{:<21}{}", "", "iFunction", info.i_function);
                }
                Descriptor::Unknown(buffer) => {
                    println!("Unknown Descriptor:");
                    println!("  {:<33}{}", "bLength", buffer[0]);
                    println!("  {:<33}{}", "bDescriptorType", buffer[1]);
                    println!("  {:X?}", buffer);
                }
            }
        }
    }
    return Ok(());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TopologyNode {
    device_id: u32,
    hub_id: u32,
    is_hub: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct DeviceTree {
    // Pre-order traversal of `(index_into_devices, depth)`.
    entries: Vec<(usize, usize)>,
    max_depth: usize,
}

impl DeviceTree {
    fn build(nodes: &[TopologyNode]) -> Self {
        // Map each device_id to its unique hub node index, or None if multiple
        // hubs (e.g. across distinct host controllers) share the same device_id.
        let mut hub_by_device_id: HashMap<u32, Option<usize>> = HashMap::new();
        for (index, node) in nodes.iter().enumerate() {
            if node.is_hub {
                hub_by_device_id
                    .entry(node.device_id)
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(index));
            }
        }

        // Resolve each node's parent index. A device is a root when:
        // - it self-parents (hub_id == device_id, e.g. usb-virtual-bus),
        // - no exposed hub has device_id == hub_id (e.g. xHCI virtual root-hub IDs,
        //   legacy hub_id == 0 on 1-based HCIs, or a hub removed mid-enumeration), or
        // - multiple hubs share hub_id across controllers (ambiguous parent).
        let mut parent: Vec<Option<usize>> = nodes
            .iter()
            .map(|node| {
                if node.hub_id == node.device_id {
                    return None;
                }
                hub_by_device_id.get(&node.hub_id).copied().flatten()
            })
            .collect();

        // Break any cycles (e.g. from overlapping 0-based IDs across multiple
        // host controllers) symmetrically by turning every node on the cycle into
        // a root while preserving non-cycle descendants.
        let mut visited = vec![None; nodes.len()];
        for start in 0..nodes.len() {
            let mut current = start;
            while visited[current].is_none() {
                visited[current] = Some(start);
                let Some(next) = parent[current] else { break };
                if visited[next] == Some(start) {
                    let mut cycle_node = next;
                    while let Some(next_parent) = parent[cycle_node].take() {
                        cycle_node = next_parent;
                    }
                    break;
                }
                current = next;
            }
        }

        let mut roots = Vec::new();
        let mut children = vec![Vec::new(); nodes.len()];
        for (index, maybe_parent) in parent.iter().enumerate() {
            match *maybe_parent {
                Some(parent_index) => children[parent_index].push(index),
                None => roots.push(index),
            }
        }

        let mut entries = Vec::with_capacity(nodes.len());
        let mut max_depth = 0;
        let mut stack: Vec<(usize, usize)> =
            roots.into_iter().rev().map(|index| (index, 0)).collect();
        while let Some((index, depth)) = stack.pop() {
            entries.push((index, depth));
            max_depth = max_depth.max(depth);
            for &child in children[index].iter().rev() {
                stack.push((child, depth + 1));
            }
        }

        Self { entries, max_depth }
    }
}

struct DeviceNode {
    device: fidl_fuchsia_hardware_usb_device::DeviceProxy,
    filename: String,
    device_desc_buf: [u8; DEVICE_DESC_SIZE],
    topology: TopologyNode,
}

async fn list_tree(usb_device_dir: &fio::DirectoryProxy, args: &Args) -> Result<()> {
    let mut stream = device_watcher::watch_for_files(usb_device_dir).await?;
    let mut devices = Vec::new();

    while let Some(filename) = stream
        .try_next()
        // This will wait forever, so if there are no more devices, lets stop waiting.
        .on_timeout(FIDL_TIMEOUT, || Ok(None))
        .await
        .context("FIDL call to get next device returned an error")?
    {
        let filename =
            filename.to_str().ok_or_else(|| format_err!("to_str for filename failed"))?;

        let (device, server_end) =
            fidl::endpoints::create_proxy::<fidl_fuchsia_hardware_usb_device::DeviceMarker>();
        usb_device_dir.open(
            &filename,
            fio::Flags::PROTOCOL_SERVICE,
            &Default::default(),
            server_end.into_channel(),
        )?;

        match get_device_info(device, filename).await {
            Ok(node) => devices.push(node),
            Err(e) => eprintln!("Error: {:?}", e),
        }
    }

    list_tree_nodes(&devices, args).await;
    Ok(())
}

async fn list_tree_nodes(devices: &[DeviceNode], args: &Args) {
    let topology: Vec<TopologyNode> = devices.iter().map(|device| device.topology).collect();
    let tree = DeviceTree::build(&topology);

    print!("ID   ");
    for _ in 0..tree.max_depth {
        print!("    ");
    }
    println!(" VID:PID   SPEED  MANUFACTURER PRODUCT");

    for (index, depth) in tree.entries {
        let device = &devices[index];
        match list_device_with_descriptor(
            &device.device,
            &device.filename,
            &device.device_desc_buf,
            depth,
            tree.max_depth,
            args,
        )
        .await
        {
            Ok(()) => {}
            Err(e) => eprintln!("Error: {:?}", e),
        }
    }
}

async fn get_device_info(
    device: fidl_fuchsia_hardware_usb_device::DeviceProxy,
    filename: &str,
) -> Result<DeviceNode> {
    let devname = &format!("/dev/class/usb-device/{:03}", filename);

    let device_id = with_fidl_timeout(device.get_device_id())
        .await
        .context(format!("GetDeviceId failed for {}", devname))?;

    let hub_id = with_fidl_timeout(device.get_hub_device_id())
        .await
        .context(format!("GetHubDeviceId failed for {}", devname))?;

    let device_desc_buf = with_fidl_timeout(device.get_device_descriptor())
        .await
        .context(format!("DeviceGetDeviceDescriptor failed for {}", devname))?;

    let is_hub = Ref::<_, DeviceDescriptor>::from_bytes(device_desc_buf.as_ref())
        .map(|desc| desc.b_device_class == USB_CLASS_HUB)
        .unwrap_or(false);

    let filename = filename.to_string();
    Ok(DeviceNode {
        device,
        filename,
        device_desc_buf,
        topology: TopologyNode { device_id, hub_id, is_hub },
    })
}

async fn get_string_descriptor(
    device: &fidl_fuchsia_hardware_usb_device::DeviceProxy,
    desc_id: u8,
) -> Result<String, anyhow::Error> {
    match desc_id {
        0 => return Ok(String::from("UNKNOWN")),
        _ => {
            return device.get_string_descriptor(desc_id, EN_US).await.map(
                |(status, value, _)| {
                    if zx::Status::ok(status).is_ok() {
                        Ok(value)
                    } else {
                        Ok(String::from("UNKNOWN"))
                    }
                },
            )?;
        }
    };
}

#[cfg(test)]
mod test {
    use super::*;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_hardware_usb_device::{DeviceMarker, DeviceRequest, DeviceRequestStream};
    use futures::channel::mpsc;
    use futures::future::{try_join, try_join_all};
    use futures::prelude::*;
    use std::collections::HashSet;

    const XHCI_USB2_ROOT_HUB_ID: u32 = 64;
    const XHCI_USB3_ROOT_HUB_ID: u32 = 65;
    const USB_CLASS_PER_INTERFACE: u8 = 0x00;

    impl TopologyNode {
        fn hub(device_id: u32, hub_id: u32) -> Self {
            Self { device_id, hub_id, is_hub: true }
        }

        fn device(device_id: u32, hub_id: u32) -> Self {
            Self { device_id, hub_id, is_hub: false }
        }
    }

    fn assert_every_node_visited_once(tree: &DeviceTree, expected_count: usize) {
        assert_eq!(tree.entries.len(), expected_count);
        let unique_indices: HashSet<usize> = tree.entries.iter().map(|&(index, _)| index).collect();
        assert_eq!(unique_indices.len(), expected_count);
        for index in 0..expected_count {
            assert!(unique_indices.contains(&index), "missing node index {index}");
        }
    }

    struct MockDeviceConfig {
        device_id: u32,
        hub_id: u32,
        // `None` closes the channel when `GetDeviceDescriptor` is called.
        device_class: Option<u8>,
    }

    async fn run_mock_device_server(
        mut stream: DeviceRequestStream,
        config: MockDeviceConfig,
        listed_order: Option<mpsc::UnboundedSender<u32>>,
    ) -> Result<()> {
        while let Some(request) = stream.try_next().await.context("failed to read DeviceRequest")? {
            match request {
                DeviceRequest::GetDeviceId { responder } => {
                    responder.send(config.device_id)?;
                }
                DeviceRequest::GetHubDeviceId { responder } => {
                    responder.send(config.hub_id)?;
                }
                DeviceRequest::GetDeviceDescriptor { responder } => {
                    let Some(device_class) = config.device_class else {
                        return Ok(());
                    };
                    let descriptor = DeviceDescriptor {
                        b_length: DEVICE_DESC_SIZE as u8,
                        b_descriptor_type: DescriptorType::Device as u8,
                        bcd_usb: 0x0200,
                        b_device_class: device_class,
                        b_device_sub_class: 0,
                        b_device_protocol: 0,
                        b_max_packet_size0: 64,
                        id_vendor: 0x1234,
                        id_product: 0x5678,
                        bcd_device: 0x0100,
                        i_manufacturer: 1,
                        i_product: 2,
                        i_serial_number: 0,
                        b_num_configurations: 1,
                    };
                    let mut bytes = [0u8; DEVICE_DESC_SIZE];
                    bytes.copy_from_slice(descriptor.as_bytes());
                    responder.send(&bytes)?;
                }
                DeviceRequest::GetDeviceSpeed { responder } => {
                    if let Some(sender) = &listed_order {
                        sender.unbounded_send(config.device_id)?;
                    }
                    responder.send(1)?;
                }
                DeviceRequest::GetStringDescriptor { desc_id, lang_id: _, responder } => {
                    let value = match desc_id {
                        1 => "TestManufacturer",
                        2 => "TestProduct",
                        _ => "Unknown",
                    };
                    responder.send(zx::sys::ZX_OK, value, 0)?;
                }
                other => {
                    return Err(anyhow::anyhow!("Unexpected DeviceRequest: {:?}", other));
                }
            }
        }
        Ok(())
    }

    async fn run_usb_server(
        stream: fidl_fuchsia_hardware_usb_device::DeviceRequestStream,
    ) -> Result<(), anyhow::Error> {
        stream
            .map(|result| result.context("failed request"))
            .try_for_each(|request| async {
                match request {
                fidl_fuchsia_hardware_usb_device::DeviceRequest::GetDeviceSpeed {responder } => {
                    responder.send(1)?;
                }
                fidl_fuchsia_hardware_usb_device::DeviceRequest::GetDeviceDescriptor {
                        responder} => {
                    let descriptor = DeviceDescriptor {
                        b_length: std::mem::size_of::<DeviceDescriptor>() as u8,
                        b_descriptor_type: 1,
                        bcd_usb: 2,
                        b_device_class: 3,
                        b_device_sub_class: 4,
                        b_device_protocol: 5,
                        b_max_packet_size0: 6,
                        id_vendor: 7,
                        id_product: 8,
                        bcd_device: 9,
                        i_manufacturer: 10,
                        i_product: 11,
                        i_serial_number: 12,
                        b_num_configurations: 2,
                    };
                    let mut array = [0; 18];
                    array.copy_from_slice(descriptor.as_bytes());
                    responder.send(&array)?;
                }
                fidl_fuchsia_hardware_usb_device::DeviceRequest::GetConfigurationDescriptor {
                        config: _, responder} => {
                    let total_length =
                        std::mem::size_of::<ConfigurationDescriptor>() +
                        std::mem::size_of::<InterfaceInfoDescriptor>() * 2;

                    let config_descriptor = ConfigurationDescriptor {
                        b_length: std::mem::size_of::<ConfigurationDescriptor>() as u8,
                        b_descriptor_type: 0,
                        w_total_length: total_length as u16,
                        b_num_interfaces: 2,
                        b_configuration_value: 0,
                        i_configuration: 0,
                        bm_attributes: 0,
                        b_max_power: 0,
                    };

                    let interface_one = InterfaceInfoDescriptor {
                        b_length: std::mem::size_of::<InterfaceInfoDescriptor>() as u8,
                        b_descriptor_type: 4,
                        b_interface_number: 1,
                        b_alternate_setting: 0,
                        b_num_endpoints: 0,
                        b_interface_class: 1,
                        b_interface_sub_class: 2,
                        b_interface_protocol: 3,
                        i_interface: 1,
                    };

                    let interface_two = InterfaceInfoDescriptor {
                        b_length: std::mem::size_of::<InterfaceInfoDescriptor>() as u8,
                        b_descriptor_type: 4,
                        b_interface_number: 2,
                        b_alternate_setting: 0,
                        b_num_endpoints: 0,
                        b_interface_class: 3,
                        b_interface_sub_class: 4,
                        b_interface_protocol: 5,
                        i_interface: 2,
                    };

                    let mut vec = std::vec::Vec::new();
                    vec.extend_from_slice(config_descriptor.as_bytes());
                    vec.extend_from_slice(interface_one.as_bytes());
                    vec.extend_from_slice(interface_two.as_bytes());

                    responder.send(0, &vec)?;
                }
                fidl_fuchsia_hardware_usb_device::DeviceRequest::GetStringDescriptor {
                        desc_id: _, lang_id: _, responder} => {
                    responder.send(0, "<unknown>", 0)?;
                }
                fidl_fuchsia_hardware_usb_device::DeviceRequest::GetConfiguration {responder} => {
                    responder.send(0)?;
                }
                _ => {
                    return Err(anyhow::anyhow!("Unsupported function"));
                }
            }
                Ok(())
            })
            .await?;
        Ok(())
    }

    #[fuchsia::test]
    async fn smoke_test() {
        let (device, stream) = fidl::endpoints::create_proxy_and_stream::<
            fidl_fuchsia_hardware_usb_device::DeviceMarker,
        >();

        let server_task = run_usb_server(stream).fuse();
        let test_task = async move {
            let args = Args { tree: false, verbose: true, configuration: None, device: None };
            println!("ID    VID:PID   SPEED  MANUFACTURER PRODUCT");
            list_device(&device, "", 0, 0, &args).await.unwrap();
        }
        .fuse();
        futures::pin_mut!(server_task, test_task);
        futures::select! {
            result = server_task => {
                panic!("Server task finished: {:?}", result);
            },
            () = test_task => {},
        }
    }

    #[fuchsia::test]
    fn device_tree_empty() {
        let tree = DeviceTree::build(&[]);
        assert_eq!(tree, DeviceTree { entries: vec![], max_depth: 0 });
    }

    #[fuchsia::test]
    fn device_tree_xhci_virtual_root_hubs_only() {
        let nodes = [
            TopologyNode::device(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(1, XHCI_USB3_ROOT_HUB_ID),
            TopologyNode::device(2, XHCI_USB2_ROOT_HUB_ID),
        ];
        let tree = DeviceTree::build(&nodes);
        assert_eq!(tree, DeviceTree { entries: vec![(0, 0), (1, 0), (2, 0)], max_depth: 0 });
    }

    #[fuchsia::test]
    fn device_tree_xhci_vim3_topology() {
        let nodes = [
            TopologyNode::hub(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(1, XHCI_USB3_ROOT_HUB_ID),
            TopologyNode::device(2, 0),
            TopologyNode::device(3, 0),
        ];
        let tree = DeviceTree::build(&nodes);
        assert_eq!(
            tree,
            DeviceTree { entries: vec![(0, 0), (2, 1), (3, 1), (1, 0)], max_depth: 1 }
        );
    }

    #[fuchsia::test]
    fn device_tree_xhci_nested_hubs_out_of_order() {
        let nodes = [
            TopologyNode::device(4, 2),
            TopologyNode::hub(2, 0),
            TopologyNode::device(3, XHCI_USB3_ROOT_HUB_ID),
            TopologyNode::hub(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(1, 0),
        ];
        let tree = DeviceTree::build(&nodes);
        assert_eq!(
            tree,
            DeviceTree { entries: vec![(2, 0), (3, 0), (1, 1), (0, 2), (4, 1)], max_depth: 2 }
        );
    }

    #[fuchsia::test]
    fn device_tree_legacy_one_based_hci() {
        let nodes = [
            TopologyNode::device(1, 0),
            TopologyNode::hub(2, 0),
            TopologyNode::device(3, 2),
            TopologyNode::hub(4, 2),
            TopologyNode::device(5, 4),
        ];
        let tree = DeviceTree::build(&nodes);
        assert_eq!(
            tree,
            DeviceTree { entries: vec![(0, 0), (1, 0), (2, 1), (3, 1), (4, 2)], max_depth: 2 }
        );
    }

    #[fuchsia::test]
    fn device_tree_self_parenting_standalone() {
        let non_hub_nodes = [TopologyNode::device(0, 0)];
        let non_hub_tree = DeviceTree::build(&non_hub_nodes);
        assert_eq!(non_hub_tree, DeviceTree { entries: vec![(0, 0)], max_depth: 0 });

        let hub_with_child_nodes = [TopologyNode::hub(0, 0), TopologyNode::device(1, 0)];
        let hub_with_child_tree = DeviceTree::build(&hub_with_child_nodes);
        assert_eq!(hub_with_child_tree, DeviceTree { entries: vec![(0, 0), (1, 1)], max_depth: 1 });
    }

    #[fuchsia::test]
    fn device_tree_self_parenting_coexisting_with_xhci_hub() {
        let hub_first = [
            TopologyNode::hub(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(0, 0),
            TopologyNode::device(2, 0),
        ];
        assert_eq!(
            DeviceTree::build(&hub_first),
            DeviceTree { entries: vec![(0, 0), (2, 1), (1, 0)], max_depth: 1 }
        );

        let virtual_first = [
            TopologyNode::device(0, 0),
            TopologyNode::hub(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(2, 0),
        ];
        assert_eq!(
            DeviceTree::build(&virtual_first),
            DeviceTree { entries: vec![(0, 0), (1, 0), (2, 1)], max_depth: 1 }
        );
    }

    #[fuchsia::test]
    fn device_tree_missing_parent_hub_promoted_to_root() {
        let nodes =
            [TopologyNode::device(5, 2), TopologyNode::hub(6, 9), TopologyNode::device(7, 6)];
        let tree = DeviceTree::build(&nodes);
        assert_eq!(tree, DeviceTree { entries: vec![(0, 0), (1, 0), (2, 1)], max_depth: 1 });
    }

    #[fuchsia::test]
    fn device_tree_multi_controller_non_hub_collision() {
        let non_hub_first = [
            TopologyNode::device(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::hub(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(2, 0),
        ];
        assert_eq!(
            DeviceTree::build(&non_hub_first),
            DeviceTree { entries: vec![(0, 0), (1, 0), (2, 1)], max_depth: 1 }
        );

        let hub_first = [
            TopologyNode::hub(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(2, 0),
        ];
        assert_eq!(
            DeviceTree::build(&hub_first),
            DeviceTree { entries: vec![(0, 0), (2, 1), (1, 0)], max_depth: 1 }
        );

        let non_hub_only =
            [TopologyNode::device(0, XHCI_USB2_ROOT_HUB_ID), TopologyNode::device(2, 0)];
        assert_eq!(
            DeviceTree::build(&non_hub_only),
            DeviceTree { entries: vec![(0, 0), (1, 0)], max_depth: 0 }
        );
    }

    #[fuchsia::test]
    fn device_tree_multi_controller_duplicate_hub_collision() {
        let colliding_only = [
            TopologyNode::hub(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::hub(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(2, 0),
        ];
        let colliding_tree = DeviceTree::build(&colliding_only);
        assert_every_node_visited_once(&colliding_tree, colliding_only.len());
        assert_eq!(
            colliding_tree,
            DeviceTree { entries: vec![(0, 0), (1, 0), (2, 0)], max_depth: 0 }
        );

        let with_unambiguous_hub = [
            TopologyNode::hub(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::hub(0, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(2, 0),
            TopologyNode::hub(3, XHCI_USB2_ROOT_HUB_ID),
            TopologyNode::device(4, 3),
        ];
        let combined_tree = DeviceTree::build(&with_unambiguous_hub);
        assert_every_node_visited_once(&combined_tree, with_unambiguous_hub.len());
        assert_eq!(
            combined_tree,
            DeviceTree { entries: vec![(0, 0), (1, 0), (2, 0), (3, 0), (4, 1)], max_depth: 1 }
        );
    }

    #[fuchsia::test]
    fn device_tree_two_node_cycle_broken_symmetrically() {
        let hub_zero = TopologyNode::hub(0, 1);
        let hub_one = TopologyNode::hub(1, 0);
        let child = TopologyNode::device(2, 1);

        let permutations = [
            [hub_zero, hub_one, child],
            [hub_one, hub_zero, child],
            [child, hub_zero, hub_one],
            [child, hub_one, hub_zero],
        ];
        for nodes in permutations {
            let tree = DeviceTree::build(&nodes);
            assert_every_node_visited_once(&tree, nodes.len());
            assert_eq!(tree.max_depth, 1);

            let ordered: Vec<(u32, usize)> = tree
                .entries
                .iter()
                .map(|&(index, depth)| (nodes[index].device_id, depth))
                .collect();
            assert!(ordered.contains(&(0, 0)), "hub 0 should be root: {ordered:?}");
            assert!(ordered.contains(&(1, 0)), "hub 1 should be root: {ordered:?}");
            let hub_one_position =
                ordered.iter().position(|&entry| entry == (1, 0)).expect("hub 1 present");
            assert_eq!(
                ordered.get(hub_one_position + 1),
                Some(&(2, 1)),
                "child should remain attached at depth 1 under hub 1: {ordered:?}"
            );
        }
    }

    #[fuchsia::test]
    fn device_tree_three_node_cycle_with_child_broken_symmetrically() {
        let hub_zero = TopologyNode::hub(0, 1);
        let hub_one = TopologyNode::hub(1, 2);
        let hub_two = TopologyNode::hub(2, 0);
        let child = TopologyNode::device(3, 2);

        let permutations = [
            [hub_zero, hub_one, hub_two, child],
            [hub_two, hub_zero, hub_one, child],
            [child, hub_zero, hub_one, hub_two],
            [hub_one, child, hub_two, hub_zero],
        ];
        for nodes in permutations {
            let tree = DeviceTree::build(&nodes);
            assert_every_node_visited_once(&tree, nodes.len());
            assert_eq!(tree.max_depth, 1);

            let ordered: Vec<(u32, usize)> = tree
                .entries
                .iter()
                .map(|&(index, depth)| (nodes[index].device_id, depth))
                .collect();
            for cycle_device_id in [0, 1, 2] {
                assert!(
                    ordered.contains(&(cycle_device_id, 0)),
                    "cycle node {cycle_device_id} should be root: {ordered:?}"
                );
            }
            let hub_two_position =
                ordered.iter().position(|&entry| entry == (2, 0)).expect("hub 2 present");
            assert_eq!(
                ordered.get(hub_two_position + 1),
                Some(&(3, 1)),
                "child should remain attached at depth 1 under hub 2: {ordered:?}"
            );
        }
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn get_device_info_identifies_hub_and_non_hub() {
        let cases = [
            (
                "000",
                MockDeviceConfig {
                    device_id: 0,
                    hub_id: XHCI_USB2_ROOT_HUB_ID,
                    device_class: Some(USB_CLASS_HUB),
                },
                true,
            ),
            (
                "002",
                MockDeviceConfig {
                    device_id: 2,
                    hub_id: 0,
                    device_class: Some(USB_CLASS_PER_INTERFACE),
                },
                false,
            ),
        ];

        for (filename, config, expected_is_hub) in cases {
            let expected_topology = TopologyNode {
                device_id: config.device_id,
                hub_id: config.hub_id,
                is_hub: expected_is_hub,
            };
            let (proxy, stream) = create_proxy_and_stream::<DeviceMarker>();
            let server_task = run_mock_device_server(stream, config, None);
            let client_task = async move {
                let device_node = get_device_info(proxy, filename).await?;
                assert_eq!(device_node.filename, filename);
                assert_eq!(device_node.topology, expected_topology);
                drop(device_node);
                Ok::<(), anyhow::Error>(())
            };
            try_join(server_task, client_task)
                .await
                .expect("get_device_info and mock server should succeed");
        }
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn get_device_info_returns_error_on_descriptor_channel_close() {
        let config =
            MockDeviceConfig { device_id: 3, hub_id: XHCI_USB3_ROOT_HUB_ID, device_class: None };
        let (proxy, stream) = create_proxy_and_stream::<DeviceMarker>();
        let server_task = run_mock_device_server(stream, config, None);
        let client_task = async move {
            let Err(err) = get_device_info(proxy, "003").await else {
                panic!("expected error when descriptor query fails");
            };
            assert!(
                err.to_string().contains("DeviceGetDeviceDescriptor"),
                "unexpected error: {err:?}"
            );
            Ok::<(), anyhow::Error>(())
        };
        try_join(server_task, client_task)
            .await
            .expect("mock server and client assertion should succeed");
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn list_tree_nodes_xhci_topology() {
        let device_configs = [
            (
                "000",
                MockDeviceConfig {
                    device_id: 0,
                    hub_id: XHCI_USB2_ROOT_HUB_ID,
                    device_class: Some(USB_CLASS_HUB),
                },
            ),
            (
                "001",
                MockDeviceConfig {
                    device_id: 1,
                    hub_id: XHCI_USB3_ROOT_HUB_ID,
                    device_class: Some(USB_CLASS_PER_INTERFACE),
                },
            ),
            (
                "002",
                MockDeviceConfig {
                    device_id: 2,
                    hub_id: 0,
                    device_class: Some(USB_CLASS_PER_INTERFACE),
                },
            ),
        ];

        let (order_sender, order_receiver) = mpsc::unbounded();
        let mut device_proxies = Vec::new();
        let mut server_futures = Vec::new();
        for (filename, config) in device_configs {
            let (proxy, stream) = create_proxy_and_stream::<DeviceMarker>();
            device_proxies.push((filename, proxy));
            server_futures.push(run_mock_device_server(stream, config, Some(order_sender.clone())));
        }
        drop(order_sender);

        let servers_task = try_join_all(server_futures);
        let client_task = async move {
            let mut devices = Vec::new();
            for (filename, proxy) in device_proxies {
                devices.push(get_device_info(proxy, filename).await?);
            }
            let args = Args { tree: true, verbose: false, configuration: None, device: None };
            list_tree_nodes(&devices, &args).await;
            drop(devices);
            Ok::<(), anyhow::Error>(())
        };

        try_join(servers_task, client_task)
            .await
            .expect("list_tree_nodes and mock servers should succeed");

        let listed_device_ids: Vec<u32> = order_receiver.collect().await;
        assert_eq!(listed_device_ids, vec![0, 2, 1]);
    }
}
