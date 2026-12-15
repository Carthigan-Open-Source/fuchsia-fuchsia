// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl::endpoints::Proxy;
use fidl_fuchsia_hardware_audio::{
    DaiFormat, DaiFrameFormat, DaiFrameFormatStandard, DaiProxy, DaiSampleFormat,
    DaiSupportedFormats, PcmFormat, PcmSupportedFormats, SampleFormat, SupportedFormats,
};
use fuchsia_async as fasync;
use fuchsia_inspect::{self as inspect, Property};
use fuchsia_inspect_derive::{AttachError, Inspect};
use fuchsia_sync::Mutex;
use futures::FutureExt;
use std::fmt::{self, Write};
use std::path::Path;
use std::sync::{Arc, Weak};

use crate::DigitalAudioInterface;

const CONNECTED_LAZY_VALUES_NAME: &str = "connection_status";

#[derive(Default)]
struct DigitalAudioInterfaceInspectInner {
    node: inspect::Node,
    proxy: Option<DaiProxy>,
}

impl DigitalAudioInterfaceInspectInner {
    fn is_connected(&self) -> bool {
        self.proxy.as_ref().is_some_and(|proxy| !proxy.is_closed())
    }
}

/// Inspect state for a [`crate::DigitalAudioInterface`].
///
/// Holds the attached `inspect::Node` and `DaiProxy` behind an `Arc<Mutex<...>>`.
/// The lazy inspect callback only keeps a `Weak` reference so dropping the interface drops its
/// underlying FIDL proxy immediately.
#[derive(Clone, Default)]
pub(crate) struct DigitalAudioInterfaceInspect {
    inner: Arc<Mutex<DigitalAudioInterfaceInspectInner>>,
}

impl fmt::Debug for DigitalAudioInterfaceInspect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let connected = self.inner.lock().is_connected();
        f.debug_struct("DigitalAudioInterfaceInspect").field("connected", &connected).finish()
    }
}

impl DigitalAudioInterfaceInspect {
    /// Updates the proxy queried lazily for the `connected` inspect property.
    pub(crate) fn set_proxy(&self, proxy: DaiProxy) {
        let old = self.inner.lock().proxy.replace(proxy);
        drop(old);
    }

    /// Attaches the DAI driver inspect node (`path` and lazy `connected`) under `parent[name]`.
    pub(crate) fn attach(
        &self,
        path: &Path,
        parent: &inspect::Node,
        name: impl AsRef<str>,
    ) -> Result<(), AttachError> {
        let node = parent.create_child(name.as_ref());
        node.record_string("path", path.to_string_lossy());
        let weak = Arc::downgrade(&self.inner);
        node.record_lazy_values(CONNECTED_LAZY_VALUES_NAME, move || {
            let connected = weak.upgrade().is_some_and(|inner| inner.lock().is_connected());
            async move {
                let inspector = inspect::Inspector::default();
                inspector.root().record_bool("connected", connected);
                Ok(inspector)
            }
            .boxed()
        });
        let old = std::mem::replace(&mut self.inner.lock().node, node);
        drop(old);
        Ok(())
    }
}

#[derive(Debug)]
struct ActiveDeviceInfo {
    session_id: u64,
    start_time_nanos: i64,
    name: String,
    unique_id: [u8; 16],
    manufacturer: String,
    product: String,
}

#[derive(Debug)]
struct ConfiguredFormatInspect {
    _node: inspect::Node,
    dai: inspect::StringProperty,
    pcm: inspect::StringProperty,
}

impl ConfiguredFormatInspect {
    fn create(parent: &inspect::Node, dai_format: &DaiFormat, pcm_format: &PcmFormat) -> Self {
        let node = parent.create_child("configured_format");
        let dai = node.create_string("dai", format_dai_format(dai_format));
        let pcm = node.create_string("pcm", format_pcm_format(pcm_format));
        Self { _node: node, dai, pcm }
    }

    fn update(&self, dai_format: &DaiFormat, pcm_format: &PcmFormat) {
        self.dai.set(&format_dai_format(dai_format));
        self.pcm.set(&format_pcm_format(pcm_format));
    }
}

#[derive(Debug)]
struct AttachedDaiDeviceInspect {
    node: inspect::Node,
    configured_format: Option<ConfiguredFormatInspect>,
    started: inspect::IntProperty,
    device: Option<inspect::Node>,
}

#[derive(Default, Debug)]
struct DaiDeviceInspectInner {
    next_session_id: u64,
    active: Option<ActiveDeviceInfo>,
    attached: Option<AttachedDaiDeviceInspect>,
}

impl DaiDeviceInspectInner {
    fn clear_active(&mut self) -> Option<inspect::Node> {
        self.active = None;
        self.attached.as_mut().and_then(|attached| {
            attached.started.set(0);
            attached.device.take()
        })
    }
}

/// Inspect state for a [`crate::DaiAudioDevice`].
#[derive(Default, Debug)]
pub(crate) struct DaiDeviceInspect {
    inner: Arc<Mutex<DaiDeviceInspectInner>>,
}

/// Drop guard that marks the device stopped when audio request processing terminates.
#[derive(Debug)]
pub(crate) struct StartedGuard {
    state: Weak<Mutex<DaiDeviceInspectInner>>,
    session_id: u64,
}

impl Drop for StartedGuard {
    fn drop(&mut self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut inner = state.lock();
        if inner.active.as_ref().is_some_and(|active| active.session_id == self.session_id) {
            let dropped_device = inner.clear_active();
            drop(inner);
            drop(dropped_device);
        }
    }
}

impl DaiDeviceInspect {
    /// Attaches the DAI audio device inspect tree under `parent[name]`.
    pub(crate) fn attach(
        &self,
        dai: &DigitalAudioInterface,
        is_input: bool,
        dai_formats: &[DaiSupportedFormats],
        pcm_formats: &[SupportedFormats],
        configured_formats: Option<&(DaiFormat, PcmFormat)>,
        parent: &inspect::Node,
        name: impl AsRef<str>,
    ) -> Result<(), AttachError> {
        let node = parent.create_child(name.as_ref());
        dai.iattach(&node, "driver")?;
        node.record_bool("is_input", is_input);

        let dai_formats_node = node.create_child("dai_formats");
        for (index, format) in dai_formats.iter().enumerate() {
            dai_formats_node.record_string(index.to_string(), format_dai_supported_formats(format));
        }
        node.record(dai_formats_node);

        let pcm_formats_node = node.create_child("pcm_formats");
        for (index, format) in pcm_formats.iter().enumerate() {
            pcm_formats_node.record_string(index.to_string(), format_supported_formats(format));
        }
        node.record(pcm_formats_node);

        let configured_format = configured_formats.map(|(dai_format, pcm_format)| {
            ConfiguredFormatInspect::create(&node, dai_format, pcm_format)
        });

        let mut inner = self.inner.lock();
        let (started, device) = match &inner.active {
            Some(active) => (
                node.create_int("started", active.start_time_nanos),
                Some(create_device_node(&node, active)),
            ),
            None => (node.create_int("started", 0), None),
        };
        let old = inner.attached.replace(AttachedDaiDeviceInspect {
            node,
            configured_format,
            started,
            device,
        });
        drop(inner);
        drop(old);
        Ok(())
    }

    /// Updates the `configured_format` child node if inspect is attached.
    pub(crate) fn record_configured_format(&self, dai_format: &DaiFormat, pcm_format: &PcmFormat) {
        let mut inner = self.inner.lock();
        let Some(attached) = &mut inner.attached else {
            return;
        };
        match &attached.configured_format {
            Some(existing) => existing.update(dai_format, pcm_format),
            None => {
                attached.configured_format =
                    Some(ConfiguredFormatInspect::create(&attached.node, dai_format, pcm_format));
            }
        }
    }

    /// Records the device as started at `start_time` and returns a drop guard that clears it on
    /// task exit.
    pub(crate) fn record_started(
        &self,
        start_time: fasync::MonotonicInstant,
        name: &str,
        unique_id: [u8; 16],
        manufacturer: &str,
        product: &str,
    ) -> StartedGuard {
        let mut inner = self.inner.lock();
        let session_id = inner.next_session_id;
        inner.next_session_id = inner.next_session_id.wrapping_add(1);
        let active = ActiveDeviceInfo {
            session_id,
            start_time_nanos: start_time.into_nanos(),
            name: name.to_string(),
            unique_id,
            manufacturer: manufacturer.to_string(),
            product: product.to_string(),
        };
        let old_device = if let Some(attached) = &mut inner.attached {
            attached.started.set(active.start_time_nanos);
            attached.device.replace(create_device_node(&attached.node, &active))
        } else {
            None
        };
        inner.active = Some(active);
        drop(inner);
        drop(old_device);
        StartedGuard { state: Arc::downgrade(&self.inner), session_id }
    }

    /// Resets `started` to `0` and removes the `device` child node.
    pub(crate) fn record_stopped(&self) {
        let mut inner = self.inner.lock();
        let dropped_device = inner.clear_active();
        drop(inner);
        drop(dropped_device);
    }
}

fn create_device_node(parent: &inspect::Node, info: &ActiveDeviceInfo) -> inspect::Node {
    let node = parent.create_child("device");
    node.record_string("name", &info.name);
    node.record_string("unique_id", format_unique_id(&info.unique_id));
    node.record_string("manufacturer", &info.manufacturer);
    node.record_string("product", &info.product);
    node
}

fn format_dai_sample_format(format: DaiSampleFormat) -> &'static str {
    match format {
        DaiSampleFormat::Pdm => "PDM",
        DaiSampleFormat::PcmSigned => "signed",
        DaiSampleFormat::PcmUnsigned => "unsigned",
        DaiSampleFormat::PcmFloat => "float",
    }
}

fn format_pcm_sample_format(format: SampleFormat) -> &'static str {
    match format {
        SampleFormat::PcmSigned => "signed",
        SampleFormat::PcmUnsigned => "unsigned",
        SampleFormat::PcmFloat => "float",
    }
}

fn format_dai_frame_format(format: &DaiFrameFormat) -> String {
    match format {
        DaiFrameFormat::FrameFormatStandard(DaiFrameFormatStandard::None) => "None".to_string(),
        DaiFrameFormat::FrameFormatStandard(DaiFrameFormatStandard::I2S) => "I2S".to_string(),
        DaiFrameFormat::FrameFormatStandard(DaiFrameFormatStandard::StereoLeft) => {
            "StereoLeft".to_string()
        }
        DaiFrameFormat::FrameFormatStandard(DaiFrameFormatStandard::StereoRight) => {
            "StereoRight".to_string()
        }
        DaiFrameFormat::FrameFormatStandard(DaiFrameFormatStandard::Tdm1) => "TDM1".to_string(),
        DaiFrameFormat::FrameFormatStandard(DaiFrameFormatStandard::Tdm2) => "TDM2".to_string(),
        DaiFrameFormat::FrameFormatStandard(DaiFrameFormatStandard::Tdm3) => "TDM3".to_string(),
        DaiFrameFormat::FrameFormatCustom(custom) => format!(
            "Custom(left_justified={}, sclk_on_raising={}, offset={}, sync_size={})",
            custom.left_justified,
            custom.sclk_on_raising,
            custom.frame_sync_sclks_offset,
            custom.frame_sync_size,
        ),
    }
}

fn format_channel_count(channels: u32) -> String {
    if channels == 1 { "1 channel".to_string() } else { format!("{channels} channels") }
}

fn format_list<T: fmt::Display>(items: impl IntoIterator<Item = T>) -> String {
    let mut out = String::from("[");
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        let _ = write!(&mut out, "{item}");
    }
    out.push(']');
    out
}

fn format_dai_format(format: &DaiFormat) -> String {
    let bits = if format.bits_per_sample == format.bits_per_slot {
        format!("{}-bit", format.bits_per_sample)
    } else {
        format!("{}/{}-bit", format.bits_per_sample, format.bits_per_slot)
    };
    format!(
        "{} Hz, {bits} {}, {} (mask {:#x}), {}",
        format.frame_rate,
        format_dai_sample_format(format.sample_format),
        format_channel_count(format.number_of_channels),
        format.channels_to_use_bitmask,
        format_dai_frame_format(&format.frame_format),
    )
}

fn format_pcm_format(format: &PcmFormat) -> String {
    let container_bits = u16::from(format.bytes_per_sample) * 8;
    let bits = if u16::from(format.valid_bits_per_sample) == container_bits {
        format!("{}-bit", format.valid_bits_per_sample)
    } else {
        format!("{}/{container_bits}-bit", format.valid_bits_per_sample)
    };
    format!(
        "{} Hz, {bits} {}, {}",
        format.frame_rate,
        format_pcm_sample_format(format.sample_format),
        format_channel_count(u32::from(format.number_of_channels)),
    )
}

fn format_dai_supported_formats(formats: &DaiSupportedFormats) -> String {
    format!(
        "rates: {} Hz, formats: {}, bits/sample: {}, bits/slot: {}, channels: {}, frame_formats: {}",
        format_list(formats.frame_rates.iter()),
        format_list(formats.sample_formats.iter().copied().map(format_dai_sample_format)),
        format_list(formats.bits_per_sample.iter()),
        format_list(formats.bits_per_slot.iter()),
        format_list(formats.number_of_channels.iter()),
        format_list(formats.frame_formats.iter().map(format_dai_frame_format)),
    )
}

fn format_pcm_supported_formats(formats: &PcmSupportedFormats) -> String {
    let rates = formats.frame_rates.as_deref().unwrap_or(&[]);
    let sample_formats = formats.sample_formats.as_deref().unwrap_or(&[]);
    let valid_bits = formats.valid_bits_per_sample.as_deref().unwrap_or(&[]);
    let bytes_per_sample = formats.bytes_per_sample.as_deref().unwrap_or(&[]);
    let channels = formats
        .channel_sets
        .iter()
        .flatten()
        .filter_map(|set| set.attributes.as_ref().map(Vec::len));
    format!(
        "rates: {} Hz, formats: {}, valid_bits: {}, bytes/sample: {}, channels: {}",
        format_list(rates.iter()),
        format_list(sample_formats.iter().copied().map(format_pcm_sample_format)),
        format_list(valid_bits.iter()),
        format_list(bytes_per_sample.iter()),
        format_list(channels),
    )
}

fn format_supported_formats(formats: &SupportedFormats) -> String {
    match &formats.pcm_supported_formats {
        Some(pcm) => format_pcm_supported_formats(pcm),
        None => "none".to_string(),
    }
}

fn format_unique_id(unique_id: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for byte in unique_id {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    use diagnostics_assertions::assert_data_tree;
    use fidl_fuchsia_hardware_audio::{ChannelAttributes, ChannelSet, DaiFrameFormatCustom};

    #[fuchsia::test]
    fn format_dai_and_pcm_formats() {
        let dai_same_bits = DaiFormat {
            number_of_channels: 1,
            channels_to_use_bitmask: 0x1,
            sample_format: DaiSampleFormat::PcmSigned,
            frame_format: DaiFrameFormat::FrameFormatStandard(DaiFrameFormatStandard::Tdm1),
            frame_rate: 16000,
            bits_per_slot: 16,
            bits_per_sample: 16,
        };
        assert_eq!(
            format_dai_format(&dai_same_bits),
            "16000 Hz, 16-bit signed, 1 channel (mask 0x1), TDM1"
        );

        let dai_diff_bits = DaiFormat {
            number_of_channels: 2,
            channels_to_use_bitmask: 0x3,
            sample_format: DaiSampleFormat::PcmFloat,
            frame_format: DaiFrameFormat::FrameFormatCustom(DaiFrameFormatCustom {
                left_justified: true,
                sclk_on_raising: false,
                frame_sync_sclks_offset: 1,
                frame_sync_size: 32,
            }),
            frame_rate: 48000,
            bits_per_slot: 32,
            bits_per_sample: 24,
        };
        assert_eq!(
            format_dai_format(&dai_diff_bits),
            "48000 Hz, 24/32-bit float, 2 channels (mask 0x3), Custom(left_justified=true, sclk_on_raising=false, offset=1, sync_size=32)"
        );

        let pcm_same_bits = PcmFormat {
            number_of_channels: 1,
            sample_format: SampleFormat::PcmUnsigned,
            bytes_per_sample: 2,
            valid_bits_per_sample: 16,
            frame_rate: 16000,
        };
        assert_eq!(format_pcm_format(&pcm_same_bits), "16000 Hz, 16-bit unsigned, 1 channel");

        let pcm_diff_bits = PcmFormat {
            number_of_channels: 2,
            sample_format: SampleFormat::PcmSigned,
            bytes_per_sample: 4,
            valid_bits_per_sample: 24,
            frame_rate: 48000,
        };
        assert_eq!(format_pcm_format(&pcm_diff_bits), "48000 Hz, 24/32-bit signed, 2 channels");
    }

    #[fuchsia::test]
    fn format_supported_format_lists() {
        let dai_supported = DaiSupportedFormats {
            number_of_channels: vec![1, 2],
            sample_formats: vec![DaiSampleFormat::PcmSigned, DaiSampleFormat::Pdm],
            frame_formats: vec![
                DaiFrameFormat::FrameFormatStandard(DaiFrameFormatStandard::I2S),
                DaiFrameFormat::FrameFormatStandard(DaiFrameFormatStandard::Tdm1),
            ],
            frame_rates: vec![16000, 48000],
            bits_per_slot: vec![16, 32],
            bits_per_sample: vec![16, 24],
        };
        assert_eq!(
            format_dai_supported_formats(&dai_supported),
            "rates: [16000, 48000] Hz, formats: [signed, PDM], bits/sample: [16, 24], bits/slot: [16, 32], channels: [1, 2], frame_formats: [I2S, TDM1]"
        );

        let pcm_supported = SupportedFormats {
            pcm_supported_formats: Some(PcmSupportedFormats {
                channel_sets: Some(vec![
                    ChannelSet {
                        attributes: Some(vec![ChannelAttributes::default()]),
                        ..Default::default()
                    },
                    ChannelSet {
                        attributes: Some(vec![ChannelAttributes::default(); 2]),
                        ..Default::default()
                    },
                ]),
                sample_formats: Some(vec![SampleFormat::PcmSigned]),
                bytes_per_sample: Some(vec![2, 4]),
                valid_bits_per_sample: Some(vec![16, 24]),
                frame_rates: Some(vec![8000, 16000]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            format_supported_formats(&pcm_supported),
            "rates: [8000, 16000] Hz, formats: [signed], valid_bits: [16, 24], bytes/sample: [2, 4], channels: [1, 2]"
        );
        assert_eq!(format_supported_formats(&SupportedFormats::default()), "none");
    }

    #[fuchsia::test]
    fn format_unique_id_lowercase_hex() {
        let id = [0x00, 0x01, 0x02, 0x0a, 0xbc, 0xde, 0xf0, 7, 8, 9, 10, 11, 12, 13, 14, 0xff];
        assert_eq!(format_unique_id(&id), "0001020abcdef00708090a0b0c0d0eff");
    }

    #[fuchsia::test]
    async fn stale_started_guard_does_not_clear_newer_session() {
        let inspector = inspect::Inspector::default();
        let dai = DigitalAudioInterface::new(Path::new("/dev/class/dai/0"));
        let device_inspect = DaiDeviceInspect::default();
        device_inspect
            .attach(&dai, true, &[], &[], None, inspector.root(), "dai_audio_device")
            .expect("attaches inspect");

        let guard1 = device_inspect.record_started(
            fasync::MonotonicInstant::from_nanos(1_000),
            "Session 1",
            [0x11; 16],
            "Mfg 1",
            "Product 1",
        );
        let guard2 = device_inspect.record_started(
            fasync::MonotonicInstant::from_nanos(2_000),
            "Session 2",
            [0x22; 16],
            "Mfg 2",
            "Product 2",
        );

        drop(guard1);
        assert_data_tree!(inspector, root: {
            dai_audio_device: {
                driver: {
                    path: "/dev/class/dai/0",
                    connected: false,
                },
                is_input: true,
                dai_formats: {},
                pcm_formats: {},
                started: 2_000i64,
                device: {
                    name: "Session 2",
                    unique_id: "22222222222222222222222222222222",
                    manufacturer: "Mfg 2",
                    product: "Product 2",
                },
            }
        });

        drop(guard2);
        assert_data_tree!(inspector, root: {
            dai_audio_device: {
                driver: {
                    path: "/dev/class/dai/0",
                    connected: false,
                },
                is_input: true,
                dai_formats: {},
                pcm_formats: {},
                started: 0i64,
            }
        });
    }
}
