// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::thermal_zone::{SensorProps, ThermalZone};
use async_trait::async_trait;
use fuchsia_async as fasync;
use futures::StreamExt;
use futures::channel::mpsc::UnboundedSender;
use linux_uapi::{
    NLM_F_CAPPED, THERMAL_GENL_EVENT_GROUP_NAME, THERMAL_GENL_FAMILY_NAME,
    THERMAL_GENL_SAMPLING_GROUP_NAME,
};
use netlink::NETLINK_LOG_TAG;
use netlink::messaging::Sender;
use netlink_packet_core::{
    ErrorMessage, NETLINK_HEADER_LEN, NetlinkHeader, NetlinkMessage, NetlinkPayload,
};
use netlink_packet_generic::GenlMessage;
use netlink_packet_utils::traits::Emitable;
use starnix_logging::{log_debug, log_error, track_stub};
use starnix_modules_generic_netlink::{GenericMessage, GenericNetlinkFamily};
use starnix_uapi::EOPNOTSUPP;
use std::collections::HashMap;
use std::num::NonZero;
use thermal_netlink::{
    GenlThermal, GenlThermalCmd, GenlThermalPayload, ThermalAttr, celsius_to_millicelsius,
};

const SAMPLING_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
/// Temperatures at or below absolute zero (-273.15°C), such as `THERMAL_TEMP_INVALID` (-274.0°C),
/// indicate that a sensor's power domain is off and should not be emitted as netlink samples.
const ABSOLUTE_ZERO_C: f32 = -273.15;

/// Reads the temperature of the given thermal zone, in degrees Celsius. Returns `None` if the read
/// fails or the sensor's power domain is off.
async fn read_temperature_celsius(thermal_zone: &ThermalZone) -> Option<f32> {
    let temp_c = match thermal_zone.proxy.get_temperature_celsius().await {
        Ok((status, temp_c)) => {
            if let Err(e) = zx::Status::ok(status) {
                log_error!("get_temperature_celsius driver returned error: {:?}", e);
                return None;
            }
            temp_c
        }
        Err(e) => {
            log_error!("Failed get_temperature_celcius request: {:?}", e);
            return None;
        }
    };
    if temp_c <= ABSOLUTE_ZERO_C || temp_c.is_nan() {
        return None;
    }
    Some(temp_c)
}

/// Returns whether `group` is the name of the sampling multicast group.
fn is_sampling_group(group: &str) -> bool {
    group.as_bytes() == THERMAL_GENL_SAMPLING_GROUP_NAME.to_bytes()
}

/// Returns the netlink message that carries a temperature sample of the given thermal zone to the
/// sampling multicast group.
fn sampling_message(
    assigned_family_id: u16,
    thermal_zone_id: u32,
    temp_c: f32,
) -> NetlinkMessage<GenericMessage> {
    let mut header = NetlinkHeader::default();
    header.message_type = assigned_family_id;

    let thermal_msg = GenlMessage::from_payload(GenlThermal {
        family_id: assigned_family_id,
        payload: GenlThermalPayload {
            cmd: GenlThermalCmd::ThermalGenlSamplingTemp,
            nlas: vec![
                ThermalAttr::ThermalZoneId(thermal_zone_id),
                ThermalAttr::ThermalZoneTemp(celsius_to_millicelsius(temp_c) as u32),
            ],
        },
    });
    let mut buffer = vec![0u8; thermal_msg.buffer_len()];
    thermal_msg.emit(&mut buffer);

    let mut msg = NetlinkMessage::new(
        header,
        NetlinkPayload::InnerMessage(GenericMessage::Other {
            family: assigned_family_id,
            payload: buffer,
        }),
    );
    msg.finalize();
    msg
}

pub struct ThermalFamily {
    sensor_map: HashMap<SensorProps, ThermalZone>,
}

impl ThermalFamily {
    pub fn new(sensor_map: HashMap<SensorProps, ThermalZone>) -> Self {
        Self { sensor_map }
    }

    /// Samples every thermal sensor once per `SAMPLING_DELAY` and sends the samples to
    /// `message_sink`, until dropped.
    async fn stream_samples(
        &self,
        assigned_family_id: u16,
        message_sink: UnboundedSender<NetlinkMessage<GenericMessage>>,
    ) {
        futures::stream::iter(self.sensor_map.values())
            .for_each_concurrent(None, |thermal_zone| {
                let message_sink = &message_sink;
                async move {
                    loop {
                        fasync::Timer::new(SAMPLING_DELAY).await;
                        let Some(temp_c) = read_temperature_celsius(thermal_zone).await else {
                            continue;
                        };
                        let message = sampling_message(assigned_family_id, thermal_zone.id, temp_c);
                        if let Err(e) = message_sink.unbounded_send(message) {
                            log_error!(
                                tag = NETLINK_LOG_TAG;
                                "Failed to send sampling message: {:?}: {:?}",
                                e,
                                assigned_family_id,
                            );
                            if e.is_disconnected() {
                                return;
                            }
                        }
                    }
                }
            })
            .await;
    }
}

#[async_trait]
impl<S: Sender<GenericMessage>> GenericNetlinkFamily<S> for ThermalFamily {
    fn name(&self) -> String {
        THERMAL_GENL_FAMILY_NAME.to_str().expect("family name is not valid UTF-8.").to_string()
    }

    fn multicast_groups(&self) -> Vec<String> {
        // These constants use UTF-8 compatible characters, so it should be safe
        // to unwrap them without checking.
        vec![
            THERMAL_GENL_SAMPLING_GROUP_NAME
                .to_str()
                .expect("group name is not valid UTF-8.")
                .to_string(),
            THERMAL_GENL_EVENT_GROUP_NAME
                .to_str()
                .expect("group name is not valid UTF-8.")
                .to_string(),
        ]
    }

    fn stream_multicast_on_demand(&self, group: &str) -> bool {
        // Only read the sensors while somebody receives the samples. Linux similarly skips
        // sampling messages that have no listeners.
        is_sampling_group(group)
    }

    async fn stream_multicast_messages(
        &self,
        group: String,
        assigned_family_id: u16,
        message_sink: UnboundedSender<NetlinkMessage<GenericMessage>>,
    ) {
        if is_sampling_group(&group) {
            // The generic netlink server only polls this while the sampling group has
            // subscribers, and drops it once the last subscriber leaves.
            self.stream_samples(assigned_family_id, message_sink).await;
        } else {
            // Netlink expects this to never return. Normally,
            // it would handle multicast messages, but since this is a no-op
            // implementation it intentionally hangs forever so the protocol
            // is kept alive.
            track_stub!(
                TODO("https://fxbug.dev/419596416"),
                "THERMAL_GENL_EVENT_GROUP_NAME stream_multicast_messages"
            );
            std::future::pending::<()>().await;
        }
    }

    async fn handle_message(
        &self,
        mut netlink_header: NetlinkHeader,
        payload: Vec<u8>,
        sender: &mut S,
    ) {
        track_stub!(TODO("https://fxbug.dev/419596416"), "ThermalFamily handle_message");
        log_debug!(
            tag = NETLINK_LOG_TAG;
            "Received thermal netlink protocol message: {:?}  -- {:?}",
            netlink_header,
            payload
        );

        // Message handling is not implemented so just return an error.
        let mut buffer = [0; NETLINK_HEADER_LEN];
        netlink_header.emit(&mut buffer[..NETLINK_HEADER_LEN]);
        let mut error = ErrorMessage::default();
        error.code = NonZero::new(-(EOPNOTSUPP as i32));
        error.header = buffer.to_vec();
        netlink_header.flags = NLM_F_CAPPED as u16;
        let mut netlink_message = NetlinkMessage::new(netlink_header, NetlinkPayload::Error(error));
        netlink_message.finalize();
        sender.send(netlink_message, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl_fuchsia_hardware_temperature as ftemperature;
    use futures::channel::mpsc;
    use netlink::multicast_groups::ModernGroup;
    use netlink_packet_generic::message::EmptyDeserializeOptions;
    use std::ffi::CStr;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Poll;
    use thermal_netlink::GenlThermalPayload;

    const FAKE_TEMP_C: f32 = 25.0;
    const FAMILY_ID: u16 = 42;

    #[derive(Clone)]
    struct FakeSender;

    impl Sender<GenericMessage> for FakeSender {
        fn send(&mut self, _message: NetlinkMessage<GenericMessage>, _group: Option<ModernGroup>) {}
    }

    /// Returns a thermal zone whose sensor counts its reads in `reads`, and the future serving it.
    fn fake_thermal_zone(
        id: u32,
        reads: Arc<AtomicUsize>,
    ) -> (ThermalZone, impl Future<Output = ()>) {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<ftemperature::DeviceMarker>();
        let server = async move {
            while let Some(Ok(request)) = stream.next().await {
                if let ftemperature::DeviceRequest::GetTemperatureCelsius { responder } = request {
                    reads.fetch_add(1, Ordering::SeqCst);
                    responder
                        .send(zx::sys::ZX_OK, FAKE_TEMP_C)
                        .expect("Failed to send temperature");
                }
            }
        };
        (ThermalZone { id, proxy }, server)
    }

    /// Returns a thermal zone whose sensor leaves reads unanswered, the future serving it, and the
    /// receiver of the unanswered reads.
    fn stalled_thermal_zone(
        id: u32,
    ) -> (
        ThermalZone,
        impl Future<Output = ()>,
        mpsc::UnboundedReceiver<ftemperature::DeviceGetTemperatureCelsiusResponder>,
    ) {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<ftemperature::DeviceMarker>();
        let (pending_reads_sender, pending_reads) = mpsc::unbounded();
        let server = async move {
            while let Some(Ok(request)) = stream.next().await {
                if let ftemperature::DeviceRequest::GetTemperatureCelsius { responder } = request {
                    pending_reads_sender.unbounded_send(responder).expect("Failed to stash read");
                }
            }
        };
        (ThermalZone { id, proxy }, server, pending_reads)
    }

    fn group_name(group: &CStr) -> &str {
        group.to_str().expect("group name is not valid UTF-8.")
    }

    /// Advances fake time by `duration`, running `fut` until stalled before and after.
    fn advance<F: Future + Unpin>(
        exec: &mut fasync::TestExecutor,
        fut: &mut F,
        duration: zx::MonotonicDuration,
    ) {
        assert!(exec.run_until_stalled(fut).is_pending());
        exec.set_fake_time(exec.now() + duration);
        exec.wake_expired_timers();
        assert!(exec.run_until_stalled(fut).is_pending());
    }

    /// Returns the (thermal zone ID, temperature) samples sent to `messages` so far.
    fn take_samples(
        messages: &mut mpsc::UnboundedReceiver<NetlinkMessage<GenericMessage>>,
    ) -> Vec<(u32, u32)> {
        let mut samples = vec![];
        while let Ok(message) = messages.try_recv() {
            assert_eq!(message.header.message_type, FAMILY_ID);
            let mut buffer = vec![0; message.buffer_len()];
            message.serialize(&mut buffer);
            let message = NetlinkMessage::<GenlMessage<GenlThermalPayload>>::deserialize(
                &buffer,
                EmptyDeserializeOptions,
            )
            .expect("Failed to deserialize sampling message");
            let NetlinkPayload::InnerMessage(genl_message) = message.payload else {
                panic!("Unexpected payload: {:?}", message.payload);
            };
            assert_eq!(genl_message.payload.cmd, GenlThermalCmd::ThermalGenlSamplingTemp);
            match genl_message.payload.nlas[..] {
                [ThermalAttr::ThermalZoneId(id), ThermalAttr::ThermalZoneTemp(temp)] => {
                    samples.push((id, temp))
                }
                ref nlas => panic!("Unexpected attributes: {nlas:?}"),
            }
        }
        samples.sort();
        samples
    }

    #[fuchsia::test]
    fn test_only_sampling_group_is_streamed_on_demand() {
        let family = ThermalFamily::new(HashMap::new());
        assert!(GenericNetlinkFamily::<FakeSender>::stream_multicast_on_demand(
            &family,
            group_name(THERMAL_GENL_SAMPLING_GROUP_NAME)
        ));
        assert!(!GenericNetlinkFamily::<FakeSender>::stream_multicast_on_demand(
            &family,
            group_name(THERMAL_GENL_EVENT_GROUP_NAME)
        ));
    }

    #[fuchsia::test]
    fn test_sampling_stream_samples_every_sensor_until_dropped() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let reads = Arc::new(AtomicUsize::new(0));
        let (zone_0, server_0) = fake_thermal_zone(0, Arc::clone(&reads));
        let (zone_1, server_1) = fake_thermal_zone(1, Arc::clone(&reads));
        let scope = fasync::Scope::new();
        scope.spawn(server_0);
        scope.spawn(server_1);
        let family = ThermalFamily::new(HashMap::from([
            (SensorProps { name: "sensor0".to_string() }, zone_0),
            (SensorProps { name: "sensor1".to_string() }, zone_1),
        ]));
        let (message_sink, mut messages) = mpsc::unbounded();
        let temp_mc = celsius_to_millicelsius(FAKE_TEMP_C) as u32;
        let sampling_delay = zx::MonotonicDuration::from(SAMPLING_DELAY);

        {
            let mut stream = pin!(GenericNetlinkFamily::<FakeSender>::stream_multicast_messages(
                &family,
                group_name(THERMAL_GENL_SAMPLING_GROUP_NAME).to_string(),
                FAMILY_ID,
                message_sink,
            ));

            // Every sensor is sampled once per sampling period, starting one period after the
            // stream starts.
            advance(&mut exec, &mut stream, sampling_delay - zx::MonotonicDuration::from_nanos(1));
            assert_eq!(reads.load(Ordering::SeqCst), 0);
            advance(&mut exec, &mut stream, zx::MonotonicDuration::from_nanos(1));
            assert_eq!(reads.load(Ordering::SeqCst), 2);
            assert_eq!(take_samples(&mut messages), vec![(0, temp_mc), (1, temp_mc)]);
            advance(&mut exec, &mut stream, sampling_delay);
            assert_eq!(reads.load(Ordering::SeqCst), 4);
            assert_eq!(take_samples(&mut messages), vec![(0, temp_mc), (1, temp_mc)]);
        }

        // Once the stream is dropped, no timer stays armed and no sensor is read.
        assert!(exec.run_until_stalled(&mut std::future::pending::<()>()).is_pending());
        assert_eq!(fasync::TestExecutor::next_timer(), None);
        advance(&mut exec, &mut std::future::pending::<()>(), sampling_delay * 5);
        assert_eq!(reads.load(Ordering::SeqCst), 4);
        assert!(take_samples(&mut messages).is_empty());
    }

    #[fuchsia::test]
    fn test_sampling_stream_restarts_after_being_dropped_during_read() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (zone, server, mut pending_reads) = stalled_thermal_zone(0);
        let scope = fasync::Scope::new();
        scope.spawn(server);
        let family = ThermalFamily::new(HashMap::from([(
            SensorProps { name: "sensor0".to_string() },
            zone,
        )]));
        let sampling_group = group_name(THERMAL_GENL_SAMPLING_GROUP_NAME).to_string();
        let sampling_delay = zx::MonotonicDuration::from(SAMPLING_DELAY);
        let mut next_read = |exec: &mut fasync::TestExecutor| {
            let Poll::Ready(Some(responder)) = exec.run_until_stalled(&mut pending_reads.next())
            else {
                panic!("Expected a read in progress");
            };
            responder
        };

        // Drop a stream while its read is in progress.
        let (message_sink_1, mut messages_1) = mpsc::unbounded();
        let stale_read = {
            let mut stream = pin!(GenericNetlinkFamily::<FakeSender>::stream_multicast_messages(
                &family,
                sampling_group.clone(),
                FAMILY_ID,
                message_sink_1,
            ));
            advance(&mut exec, &mut stream, sampling_delay);
            next_read(&mut exec)
        };
        // Answering the cancelled read neither delivers a sample nor breaks the sensor proxy.
        stale_read.send(zx::sys::ZX_OK, FAKE_TEMP_C).expect("Failed to send temperature");
        assert!(take_samples(&mut messages_1).is_empty());

        // A new stream reads the same sensor again and delivers its samples.
        let (message_sink_2, mut messages_2) = mpsc::unbounded();
        let mut stream = pin!(GenericNetlinkFamily::<FakeSender>::stream_multicast_messages(
            &family,
            sampling_group,
            FAMILY_ID,
            message_sink_2,
        ));
        advance(&mut exec, &mut stream, sampling_delay);
        next_read(&mut exec).send(zx::sys::ZX_OK, FAKE_TEMP_C).expect("Failed to send temperature");
        assert!(exec.run_until_stalled(&mut stream).is_pending());
        let temp_mc = celsius_to_millicelsius(FAKE_TEMP_C) as u32;
        assert_eq!(take_samples(&mut messages_2), vec![(0, temp_mc)]);
    }
}
