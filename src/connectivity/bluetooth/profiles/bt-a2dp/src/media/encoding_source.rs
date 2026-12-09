// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Context as _;
use bt_a2dp::codec::MediaCodecConfig;
use bt_a2dp::media_task::*;
use bt_avdtp::MediaStream;
use fidl_fuchsia_bluetooth_bredr::AudioOffloadExtProxy;
use fidl_fuchsia_media::{AudioChannelId2, AudioPcmMode2, PcmFormat2};
use fuchsia_async as fasync;
use fuchsia_audio_device::AudioStreamItem;
use fuchsia_bluetooth::inspect::DataStreamInspect;
use fuchsia_bluetooth::types::PeerId;
use fuchsia_inspect::{self as inspect, Node, NumericProperty as _};
use fuchsia_inspect_derive::{AttachError, Inspect};
use fuchsia_sync::Mutex;
use fuchsia_trace as trace;
use futures::channel::oneshot;
use futures::future::{BoxFuture, Shared, WeakShared};
use futures::task::{Context, Poll};
use futures::{FutureExt, SinkExt, Stream, StreamExt, TryFutureExt, TryStreamExt};
use log::{info, trace, warn};
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::encoding::EncodedStream;
use crate::media::AudioSourceType;

pub mod audio_out_stream;
pub mod big_ben_stream;

/// Additional scheduling and encoder IPC jitter tolerance beyond one packet duration before
/// treating a late packet batch as an underflow.
///
/// The per-batch tolerance is `last_packet_duration + UNDERFLOW_JITTER_TOLERANCE`:
/// - One packet duration absorbs the natural sawtooth beat between 10 ms `AudioOutStream` reads
///   and `EncodedStream` flushes (for example, up to ~20.34 ms for AAC at 44.1 kHz, where
///   1024-sample frames are flushed on 30 ms boundaries with a 1, 1, 1, 2 cadence).
/// - Adding 25 ms absorbs encoder IPC and scheduler jitter while staying well below
///   `DEFAULT_SOURCE_FLUSH_TIMEOUT` (100 ms).
const UNDERFLOW_JITTER_TOLERANCE: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(25);

/// Converts a sample count at `sampling_frequency` (Hz) into a duration without cumulative
/// rounding drift.
fn samples_to_duration(samples: u64, sampling_frequency: NonZeroU32) -> zx::MonotonicDuration {
    let nanos = (u128::from(samples) * 1_000_000_000) / u128::from(sampling_frequency.get());
    zx::MonotonicDuration::from_nanos(nanos.min(i64::MAX as u128) as i64)
}

/// Component-level Inspect metrics for A2DP source streaming.
#[derive(Default, Inspect)]
pub struct SourceMetrics {
    /// Cumulative A2DP source RTP packets sent.
    packets_sent: inspect::UintProperty,
    /// Cumulative active source streaming time in nanoseconds.
    streaming_duration_ns: inspect::UintProperty,
    /// Cumulative count of source cadence underflows.
    underflow_count: inspect::UintProperty,
    /// Cumulative duration in nanoseconds by which packets missed their expected cadence time
    /// during underflows.
    underflow_duration_ns: inspect::UintProperty,
    inspect_node: inspect::Node,
}

impl SourceMetrics {
    fn record_sent(&self, packets: u64, streaming_duration_ns: u64) {
        let _ = self.packets_sent.add(packets);
        if streaming_duration_ns > 0 {
            let _ = self.streaming_duration_ns.add(streaming_duration_ns);
        }
    }

    fn record_underflow(&self, duration_ns: u64) {
        let _ = self.underflow_count.add(1);
        let _ = self.underflow_duration_ns.add(duration_ns);
    }
}

struct CadenceAnchor {
    /// Timestamp at which the current cadence anchor began.
    start_time: fasync::MonotonicInstant,
    /// Total audio samples emitted since `start_time`.
    samples_since_anchor: u64,
    /// Timestamp of the most recent packet batch sent.
    last_sent_at: fasync::MonotonicInstant,
    /// Audio duration represented by the most recent packet batch.
    last_packet_duration: zx::MonotonicDuration,
}

impl CadenceAnchor {
    fn new(
        now: fasync::MonotonicInstant,
        emitted_samples: u64,
        batch_duration: zx::MonotonicDuration,
    ) -> Self {
        Self {
            start_time: now,
            samples_since_anchor: emitted_samples,
            last_sent_at: now,
            last_packet_duration: batch_duration,
        }
    }
}

/// Tracks A2DP source RTP packet cadence for a single active `RunningTask` and reports
/// cumulative streaming and underflow metrics to `SourceMetrics`.
///
/// A fresh tracker is created for each `RunningTask`, so stream pauses (`AudioDisabled`) and
/// peer disconnects reset the cadence anchor rather than counting idle gaps as underflows.
struct SourceCadenceTracker {
    sampling_frequency: NonZeroU32,
    metrics: Arc<SourceMetrics>,
    anchor: Option<CadenceAnchor>,
}

impl SourceCadenceTracker {
    fn new(sampling_frequency: NonZeroU32, metrics: Arc<SourceMetrics>) -> Self {
        Self { sampling_frequency, metrics, anchor: None }
    }

    fn record_sent(&mut self, packets: u64, emitted_samples: u64, now: fasync::MonotonicInstant) {
        if packets == 0 {
            return;
        }

        let batch_duration = samples_to_duration(emitted_samples, self.sampling_frequency);
        let Some(anchor) = self.anchor.as_mut() else {
            self.metrics.record_sent(packets, 0);
            self.anchor = Some(CadenceAnchor::new(now, emitted_samples, batch_duration));
            return;
        };

        if now < anchor.last_sent_at {
            self.metrics.record_sent(packets, 0);
            *anchor = CadenceAnchor::new(now, emitted_samples, batch_duration);
            return;
        }

        let elapsed_ns = u64::try_from((now - anchor.last_sent_at).into_nanos()).unwrap_or(0);
        self.metrics.record_sent(packets, elapsed_ns);

        let expected_at = anchor.start_time
            + samples_to_duration(anchor.samples_since_anchor, self.sampling_frequency);
        let tolerance = anchor.last_packet_duration + UNDERFLOW_JITTER_TOLERANCE;
        if now > expected_at + tolerance {
            let underflow_ns = u64::try_from((now - expected_at).into_nanos()).unwrap_or(0);
            self.metrics.record_underflow(underflow_ns);
            *anchor = CadenceAnchor::new(now, emitted_samples, batch_duration);
        } else if now < expected_at {
            // Re-anchor when packets arrive ahead of schedule (e.g. a ring-buffer catch-up burst
            // or the second frame of a double-frame sawtooth flush) so early packets do not
            // accumulate unbounded future credit that would mask subsequent stalls.
            *anchor = CadenceAnchor::new(now, emitted_samples, batch_duration);
        } else {
            anchor.samples_since_anchor =
                anchor.samples_since_anchor.saturating_add(emitted_samples);
            anchor.last_sent_at = now;
            anchor.last_packet_duration = batch_duration;
        }
    }
}

pub trait AudioSourceStream:
    Stream<Item = fuchsia_audio_device::Result<AudioStreamItem>> + Send + Unpin
{
    fn watch_active(&self) -> BoxFuture<'static, bool> {
        futures::future::ready(true).boxed()
    }
}

pub trait AudioSourceStreamBuilder: Send + Sync {
    fn build(
        &self,
        peer_id: &PeerId,
        pcm_format: PcmFormat2,
        external_delay: std::time::Duration,
        inspect_parent: &mut Node,
    ) -> Result<Box<dyn AudioSourceStream>, MediaTaskError>;
}

/// Builder is a MediaTaskBuilder will build `ConfiguredTask`s when configured.
/// `source_type` determines where the source of audio is provided.
/// `aac_available` determines whether AAC is advertised as supported.
/// When configured, a test stream is created to confirm that it is possible to stream audio using
/// the configuration.  This stream is discarded and the stream is restarted when the resulting
/// `ConfiguredTask` is started.
/// TODO(https://fxbug.dev/42145257): Avoid this creation / destruction on configure
#[derive(Clone)]
pub struct Builder {
    /// The type of source audio, for inspecting.
    source_type: AudioSourceType,
    /// The builder for the audio source stream.
    stream_builder: Arc<Box<dyn AudioSourceStreamBuilder>>,
    /// Whether AAC has been detected to be available
    aac_available: bool,
    /// Inspect metrics shared across all source tasks.
    source_metrics: Arc<SourceMetrics>,
}

fn build_sbc_source() -> MediaCodecConfig {
    use bt_a2dp::media_types::*;
    let sbc_codec_info = SbcCodecInfo::new(
        SbcSamplingFrequency::FREQ48000HZ,
        SbcChannelMode::JOINT_STEREO,
        SbcBlockCount::MANDATORY_SRC,
        SbcSubBands::MANDATORY_SRC,
        SbcAllocation::MANDATORY_SRC,
        SbcCodecInfo::BITPOOL_MIN,
        51, // Recommended bitpool value for 48khz Joint Stereo High Quality according to A2DP 1.4 Table 4.7
    )
    .unwrap();

    let codec_cap = bt_avdtp::ServiceCapability::MediaCodec {
        media_type: bt_avdtp::MediaType::Audio,
        codec_type: bt_avdtp::MediaCodecType::AUDIO_SBC,
        codec_extra: sbc_codec_info.to_bytes().to_vec(),
    };

    (&codec_cap).try_into().unwrap()
}

fn build_aac_source(bitrate: u32) -> MediaCodecConfig {
    use bt_a2dp::media_types::*;
    let codec_info = AacCodecInfo::new(
        AacObjectType::MANDATORY_SRC,
        AacSamplingFrequency::FREQ48000HZ,
        AacChannels::TWO,
        true,
        bitrate,
    )
    .unwrap();
    (&bt_avdtp::ServiceCapability::MediaCodec {
        media_type: bt_avdtp::MediaType::Audio,
        codec_type: bt_avdtp::MediaCodecType::AUDIO_AAC,
        codec_extra: codec_info.to_bytes().to_vec(),
    })
        .try_into()
        .unwrap()
}

fn pcm_format_for_codec_config(config: &MediaCodecConfig) -> Result<PcmFormat2, MediaTaskError> {
    let channel_map = match config.channel_count() {
        Ok(1) => vec![AudioChannelId2::Fc],
        Ok(2) => vec![AudioChannelId2::Fl, AudioChannelId2::Fr],
        Ok(_) | Err(_) => return Err(MediaTaskError::NotSupported),
    };
    Ok(PcmFormat2 {
        pcm_mode: Some(AudioPcmMode2::Linear),
        bits_per_sample: Some(16),
        frames_per_second: Some(config.sampling_frequency()?),
        channel_map: Some(channel_map),
        ..Default::default()
    })
}

async fn test_encodable(config: &MediaCodecConfig) -> Result<(), MediaTaskError> {
    // all sinks must support these options for audio input
    let required_format = pcm_format_for_codec_config(config)?;
    EncodedStream::test(required_format, config).await
}

impl MediaTaskBuilder for Builder {
    fn configure(
        &self,
        peer_id: &PeerId,
        codec_config: &MediaCodecConfig,
    ) -> Result<Box<dyn MediaTaskRunner>, MediaTaskError> {
        let res = self.configure_task(&peer_id, codec_config);
        Ok::<Box<dyn MediaTaskRunner>, _>(Box::new(res?))
    }

    fn direction(&self) -> bt_avdtp::EndpointType {
        bt_avdtp::EndpointType::Source
    }

    fn supported_configs(
        &self,
        _peer_id: &PeerId,
        _offload: Option<AudioOffloadExtProxy>,
    ) -> BoxFuture<'static, Result<Vec<MediaCodecConfig>, MediaTaskError>> {
        // SBC is required to be supported to use this Builder
        let media_configs = if self.aac_available {
            vec![build_aac_source(crate::MAX_BITRATE_AAC), build_sbc_source()]
        } else {
            vec![build_sbc_source()]
        };
        futures::future::ready(Ok(media_configs)).boxed()
    }
}

impl Builder {
    /// Make a new builder that will source audio from `source_type`.
    pub async fn new(
        source_type: AudioSourceType,
        mut aac_available: bool,
        source_metrics: Arc<SourceMetrics>,
    ) -> Result<Self, MediaTaskError> {
        let stream_builder: Box<dyn AudioSourceStreamBuilder> = match source_type {
            AudioSourceType::AudioOut => Box::new(audio_out_stream::AudioOutStream {}),
            AudioSourceType::BigBen => Box::new(big_ben_stream::BigBenStream::default()),
            AudioSourceType::Offload => {
                return Err(MediaTaskError::Other("Offload source not supported".to_string()));
            }
        };

        // Check to see that we can encode SBC audio.
        // This is a requirement of A2DP 1.3: Section 4.2
        test_encodable(&MediaCodecConfig::min_sbc()).await?;
        if aac_available {
            if let Err(e) = test_encodable(&build_aac_source(0)).await {
                warn!("AAC enabled by configuration but is not encodable: {e:?}, disabling");
                aac_available = false;
            }
        }
        Ok(Self {
            source_type,
            stream_builder: Arc::new(stream_builder),
            aac_available,
            source_metrics,
        })
    }

    pub(crate) fn configure_task(
        &self,
        peer_id: &PeerId,
        codec_config: &MediaCodecConfig,
    ) -> Result<ConfiguredTask, MediaTaskError> {
        let pcm_format = pcm_format_for_codec_config(codec_config)?;
        let test_stream = self.stream_builder.build(
            peer_id,
            pcm_format.clone(),
            Duration::ZERO,
            &mut Default::default(),
        )?;
        if let Err(e) = EncodedStream::build(&pcm_format, Box::pin(test_stream), codec_config) {
            trace!("inband_source::Builder: can't build encoded stream: {e:?}");
            return Err(e.context("Building test stream").into());
        }
        Ok(ConfiguredTask::build(
            pcm_format,
            self.source_type,
            self.stream_builder.clone(),
            peer_id.clone(),
            codec_config,
            self.source_metrics.clone(),
        ))
    }
}

#[derive(Clone)]
struct SharedSourceStream(Arc<Mutex<Box<dyn AudioSourceStream>>>);

impl From<Box<dyn AudioSourceStream>> for SharedSourceStream {
    fn from(stream: Box<dyn AudioSourceStream>) -> Self {
        Self(Arc::new(Mutex::new(stream)))
    }
}

impl Stream for SharedSourceStream {
    type Item = fuchsia_audio_device::Result<AudioStreamItem>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.lock().poll_next_unpin(cx)
    }
}

/// Provides audio from this to the MediaStream when started. Streams are created when first needed
/// and preserved across stream starts and stops.
pub(crate) struct ConfiguredTask {
    /// The peer for this task
    peer_id: PeerId,
    /// The builder for the source_stream.
    stream_builder: Arc<Box<dyn AudioSourceStreamBuilder>>,
    /// The type of source audio.
    source_type: AudioSourceType,
    /// Audio source stream if started, preserved to restart on AudioDisabled.
    /// Shared with any RunningTask
    source_stream: OnceLock<SharedSourceStream>,
    /// Format the source audio should be produced in.
    pub(crate) pcm_format: PcmFormat2,
    /// Configuration providing the format of encoded audio requested by the peer.
    codec_config: MediaCodecConfig,
    /// Delay reported from the peer. Defaults to zero. Passed on to the Audio source.
    delay: Duration,
    /// Future if the task is running or has ran and and the shared future has not been dropped.
    /// Used to indicate errors for set_delay as we currently do not support updating delays dynamically.
    running: Option<WeakShared<BoxFuture<'static, Result<MediaTaskStatus, MediaTaskError>>>>,
    /// Inspect metrics shared across all source tasks.
    source_metrics: Arc<SourceMetrics>,
    /// Inspect node
    inspect: fuchsia_inspect::Node,
}

impl ConfiguredTask {
    /// Build a new ConfiguredTask. Usually only called by Builder.
    pub(crate) fn build(
        pcm_format: PcmFormat2,
        source_type: AudioSourceType,
        stream_builder: Arc<Box<dyn AudioSourceStreamBuilder>>,
        peer_id: PeerId,
        codec_config: &MediaCodecConfig,
        source_metrics: Arc<SourceMetrics>,
    ) -> Self {
        Self {
            peer_id,
            stream_builder,
            pcm_format,
            source_type,
            source_stream: OnceLock::new(),
            codec_config: codec_config.clone(),
            delay: Duration::ZERO,
            running: None,
            source_metrics,
            inspect: Default::default(),
        }
    }

    fn get_or_build_stream(&mut self) -> Result<&SharedSourceStream, MediaTaskError> {
        if self.source_stream.get().is_none() {
            // If this fails, it's because it already got set, we can throw out the new stream.
            let _ = self.source_stream.set(
                self.stream_builder
                    .build(&self.peer_id, self.pcm_format.clone(), self.delay, &mut self.inspect)?
                    .into(),
            );
        }
        Ok(self.source_stream.get().expect("initialized if none"))
    }

    fn update_inspect(&self) {
        self.inspect.record_string("source_type", &format!("{}", self.source_type));
        self.inspect.record_string("codec_config", &format!("{:?}", self.codec_config));
    }
}

impl Inspect for &mut ConfiguredTask {
    fn iattach(
        self,
        parent: &fuchsia_inspect::Node,
        name: impl AsRef<str>,
    ) -> Result<(), AttachError> {
        self.inspect = parent.create_child(name.as_ref());
        self.update_inspect();
        Ok(())
    }
}

impl MediaTaskRunner for ConfiguredTask {
    fn start(
        &mut self,
        stream: MediaStream,
        _offload: Option<AudioOffloadExtProxy>,
    ) -> Result<Box<dyn MediaTask>, MediaTaskError> {
        let source_stream = self.get_or_build_stream()?.clone();
        let encoded_stream =
            EncodedStream::build(&self.pcm_format, Box::pin(source_stream), &self.codec_config)
                .context("Building EncodedStream")?;
        let mut data_stream_inspect = DataStreamInspect::default();
        let _ = data_stream_inspect.iattach(&self.inspect, "data_stream");
        let stream_task = RunningTask::build(
            self.codec_config.clone(),
            encoded_stream,
            stream,
            data_stream_inspect,
            self.source_metrics.clone(),
        );
        self.running = stream_task.result_fut.downgrade();
        Ok(Box::new(stream_task))
    }

    fn set_delay(&mut self, delay: Duration) -> Result<(), MediaTaskError> {
        if let Some(fut) = self.running.as_ref().and_then(WeakShared::upgrade) {
            // If the Shared isn't done, we are still running and can't update the delay.
            if fut.now_or_never().is_none() {
                return Err(MediaTaskError::NotSupported);
            }
        }
        self.delay = delay;
        Ok(())
    }

    fn watch_active(&mut self) -> BoxFuture<'static, bool> {
        let Some(stream) = self.source_stream.get() else {
            return futures::future::ready(true).boxed();
        };
        let stream = stream.clone();
        async move {
            let fut = stream.0.lock().watch_active();
            fut.await
        }
        .boxed()
    }

    /// the running media task to the tree (i.e. data transferred, jitter, etc)
    fn iattach(&mut self, parent: &Node, name: &str) -> Result<(), AttachError> {
        fuchsia_inspect_derive::Inspect::iattach(self, parent, name)
    }
}

struct RunningTask {
    stream_task: Option<fasync::Task<()>>,
    result_fut: Shared<BoxFuture<'static, Result<MediaTaskStatus, MediaTaskError>>>,
}

impl RunningTask {
    /// The main streaming task. Reads encoded audio from the encoded_stream and packages into RTP
    /// packets, sending the resulting RTP packets using `media_stream`.
    async fn stream_task(
        codec_config: MediaCodecConfig,
        mut encoded_stream: EncodedStream,
        mut media_stream: MediaStream,
        mut data_stream_inspect: DataStreamInspect,
        source_metrics: Arc<SourceMetrics>,
    ) -> Result<MediaTaskStatus, MediaTaskError> {
        data_stream_inspect.start();
        let sampling_frequency = NonZeroU32::new(codec_config.sampling_frequency()?)
            .ok_or(bt_avdtp::Error::OutOfRange)?;
        let frames_per_encoded = codec_config.pcm_frames_per_encoded_frame() as u32;
        let max_tx_size = media_stream.max_tx_size()?;
        let mut packet_builder = codec_config.make_packet_builder(max_tx_size)?;
        let mut cadence_tracker = SourceCadenceTracker::new(sampling_frequency, source_metrics);
        while let Some(item) =
            encoded_stream.try_next().await.map_err(|e| MediaTaskError::Other(e.to_string()))?
        {
            let encoded = match item {
                AudioStreamItem::Data(encoded) => encoded,
                AudioStreamItem::AudioDisabled => {
                    return Ok(MediaTaskStatus::AudioDisabled);
                }
            };

            let prev_buffered = u64::from(packet_builder.buffered_samples());
            let packets = match packet_builder.add_frame(encoded, frames_per_encoded) {
                Err(e) => {
                    warn!("Can't add packet to RTP packet: {:?}", e);
                    continue;
                }
                Ok(packets) => packets,
            };
            if packets.is_empty() {
                continue;
            }
            let after_buffered = u64::from(packet_builder.buffered_samples());
            let emitted_samples = prev_buffered
                .saturating_add(u64::from(frames_per_encoded))
                .saturating_sub(after_buffered);
            let packets_count = packets.len() as u64;

            for packet in packets {
                trace::duration_begin!("bt-a2dp", "Media:PacketSent");
                if let Err(e) = media_stream.send(packet.to_vec()).await {
                    info!("Failed sending packet to peer: {}", e);
                    trace::duration_end!("bt-a2dp", "Media:PacketSent");
                    return Err(e.into());
                }
                data_stream_inspect
                    .record_transferred(packet.len(), fasync::MonotonicInstant::now());
                trace::duration_end!("bt-a2dp", "Media:PacketSent");
            }
            cadence_tracker.record_sent(
                packets_count,
                emitted_samples,
                fasync::MonotonicInstant::now(),
            );
        }
        Ok(MediaTaskStatus::Stopped)
    }

    fn build(
        codec_config: MediaCodecConfig,
        encoded_stream: EncodedStream,
        media_stream: MediaStream,
        inspect: DataStreamInspect,
        source_metrics: Arc<SourceMetrics>,
    ) -> Self {
        let (sender, receiver) = oneshot::channel();
        let stream_task_fut =
            Self::stream_task(codec_config, encoded_stream, media_stream, inspect, source_metrics);
        let wrapped_task = fasync::Task::spawn(async move {
            trace::instant!("bt-a2dp", "Media:Start", trace::Scope::Thread);
            let result = stream_task_fut.await;
            let _ = sender.send(result);
        });
        let result_fut = receiver
            .map_ok_or_else(|_err| Ok(MediaTaskStatus::Stopped), |result| result)
            .boxed()
            .shared();
        Self { stream_task: Some(wrapped_task), result_fut }
    }
}

impl MediaTask for RunningTask {
    fn finished(&mut self) -> BoxFuture<'static, Result<MediaTaskStatus, MediaTaskError>> {
        self.result_fut.clone().boxed()
    }

    fn stop(&mut self) -> Result<MediaTaskStatus, MediaTaskError> {
        if let Some(task) = self.stream_task.take() {
            trace::instant!("bt-a2dp", "Media:Stopped", trace::Scope::Thread);
            drop(task);
        }
        // Either a result already happened, or we will just have sent an Ok(MediaTaskStatus::Stopped) by dropping the result
        // sender
        self.result().unwrap_or(Ok(MediaTaskStatus::Stopped))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use diagnostics_assertions::assert_data_tree;

    const FREQ_48KHZ: NonZeroU32 = NonZeroU32::new(48_000).unwrap();
    const FREQ_44_1KHZ: NonZeroU32 = NonZeroU32::new(44_100).unwrap();

    fn attach_source_metrics(inspector: &inspect::Inspector) -> Arc<SourceMetrics> {
        let mut metrics = SourceMetrics::default();
        inspector.root().record_child("audio_metrics", |metrics_node| {
            metrics.iattach(metrics_node, "source").expect("attach source metrics");
        });
        Arc::new(metrics)
    }

    #[cfg(not(feature = "test_encoding"))]
    #[fuchsia::test]
    async fn test_encoding_fails_in_non_encoding_test_environment() {
        let builder_result =
            Builder::new(AudioSourceType::BigBen, false, Arc::new(SourceMetrics::default())).await;

        assert!(builder_result.is_err());
    }

    #[fuchsia::test]
    async fn cadence_tracker_steady_sbc_and_aac() {
        // Steady SBC at 48 kHz, 5 frames * 128 samples = 640 samples/packet (13.333 ms).
        let sbc_inspector = inspect::Inspector::default();
        let sbc_metrics = attach_source_metrics(&sbc_inspector);
        let mut sbc_tracker = SourceCadenceTracker::new(FREQ_48KHZ, sbc_metrics);
        let t0 = fasync::MonotonicInstant::from_nanos(1_000_000_000);
        for i in 0..100u64 {
            let now = t0 + samples_to_duration(640 * i, FREQ_48KHZ);
            sbc_tracker.record_sent(1, 640, now);
        }
        assert_data_tree!(sbc_inspector, root: {
            audio_metrics: {
                source: {
                    packets_sent: 100u64,
                    streaming_duration_ns: 1_320_000_000u64,
                    underflow_count: 0u64,
                    underflow_duration_ns: 0u64,
                },
            },
        });

        // Steady AAC at 44.1 kHz, 1024 samples/packet (~23.22 ms).
        let aac_inspector = inspect::Inspector::default();
        let aac_metrics = attach_source_metrics(&aac_inspector);
        let mut aac_tracker = SourceCadenceTracker::new(FREQ_44_1KHZ, aac_metrics);
        for i in 0..100u64 {
            let now = t0 + samples_to_duration(1024 * i, FREQ_44_1KHZ);
            aac_tracker.record_sent(1, 1024, now);
        }
        let expected_aac_duration_ns =
            u64::try_from(samples_to_duration(1024 * 99, FREQ_44_1KHZ).into_nanos()).unwrap();
        assert_data_tree!(aac_inspector, root: {
            audio_metrics: {
                source: {
                    packets_sent: 100u64,
                    streaming_duration_ns: expected_aac_duration_ns,
                    underflow_count: 0u64,
                    underflow_duration_ns: 0u64,
                },
            },
        });
    }

    #[fuchsia::test]
    async fn cadence_tracker_aac_44100_sawtooth_no_underflow() {
        let inspector = inspect::Inspector::default();
        let metrics = attach_source_metrics(&inspector);
        let mut tracker = SourceCadenceTracker::new(FREQ_44_1KHZ, metrics);

        // Simulate 10 ms AudioOutStream reads (441 PCM frames) feeding EncodedStream, which
        // flushes whenever >= 1024 unflushed frames accumulate (every 30 ms, emitting a 1, 1, 1, 2
        // frame sawtooth peaking at ~20.34 ms behind ideal cadence).
        let t0 = fasync::MonotonicInstant::from_nanos(1_000_000_000);
        let mut encoder_buffered_samples = 0u64;
        let mut unflushed_samples = 0u64;
        let mut first_sent_at = None;
        let mut last_sent_at = t0;
        let mut total_packets = 0u64;

        for tick in 0..60u64 {
            let now = t0 + zx::MonotonicDuration::from_millis((tick * 10) as i64);
            encoder_buffered_samples += 441;
            unflushed_samples += 441;
            if unflushed_samples >= 1024 {
                unflushed_samples = 0;
                while encoder_buffered_samples >= 1024 {
                    encoder_buffered_samples -= 1024;
                    tracker.record_sent(1, 1024, now);
                    if first_sent_at.is_none() {
                        first_sent_at = Some(now);
                    }
                    last_sent_at = now;
                    total_packets += 1;
                }
            }
        }

        let expected_duration_ns =
            u64::try_from((last_sent_at - first_sent_at.unwrap()).into_nanos()).unwrap();
        assert_eq!(total_packets, 25);
        assert_data_tree!(inspector, root: {
            audio_metrics: {
                source: {
                    packets_sent: 25u64,
                    streaming_duration_ns: expected_duration_ns,
                    underflow_count: 0u64,
                    underflow_duration_ns: 0u64,
                },
            },
        });
    }

    #[fuchsia::test]
    async fn cadence_tracker_catch_up_burst_does_not_mask_stall() {
        let inspector = inspect::Inspector::default();
        let metrics = attach_source_metrics(&inspector);
        let mut tracker = SourceCadenceTracker::new(FREQ_48KHZ, metrics);

        // Simulate a ~110 ms ring-buffer catch-up burst (8 SBC packets of 640 samples = 106.7 ms)
        // drained at dt = 0, such as after resuming from AudioDisabled or a stall. Re-anchoring on
        // early packets ensures the burst cannot bank ~93 ms of future credit.
        // (Note: BigBen's 1-second test bursts intentionally leave ~1 s gaps that exceed the
        // 100 ms source flush timeout.)
        let t0 = fasync::MonotonicInstant::from_nanos(1_000_000_000);
        for _ in 0..8 {
            tracker.record_sent(1, 640, t0);
        }

        // Two normal packets at steady 48 kHz SBC cadence (13.333 ms per packet).
        let t1 = t0 + samples_to_duration(640, FREQ_48KHZ);
        let t2 = t0 + samples_to_duration(1280, FREQ_48KHZ);
        tracker.record_sent(1, 640, t1);
        tracker.record_sent(1, 640, t2);

        // Next packet is expected at t0 + 40 ms (1920 samples) with deadline ~78.33 ms.
        // A 70 ms stall after t2 (arriving at ~96.67 ms) must not be masked by the initial burst.
        let expected_at = t0 + samples_to_duration(1920, FREQ_48KHZ);
        let stall_time = t2 + zx::MonotonicDuration::from_millis(70);
        tracker.record_sent(1, 640, stall_time);

        // Subsequent steady packets relative to the resynced anchor must not false-trigger.
        tracker.record_sent(1, 640, stall_time + samples_to_duration(640, FREQ_48KHZ));
        let final_time = stall_time + samples_to_duration(1280, FREQ_48KHZ);
        tracker.record_sent(1, 640, final_time);

        let expected_underflow_ns = u64::try_from((stall_time - expected_at).into_nanos()).unwrap();
        let expected_streaming_ns = u64::try_from((final_time - t0).into_nanos()).unwrap();
        assert_data_tree!(inspector, root: {
            audio_metrics: {
                source: {
                    packets_sent: 13u64,
                    streaming_duration_ns: expected_streaming_ns,
                    underflow_count: 1u64,
                    underflow_duration_ns: expected_underflow_ns,
                },
            },
        });
    }

    #[fuchsia::test]
    async fn cadence_tracker_detects_stall_and_resyncs() {
        let inspector = inspect::Inspector::default();
        let metrics = attach_source_metrics(&inspector);
        let mut tracker = SourceCadenceTracker::new(FREQ_48KHZ, metrics);

        // SBC 48 kHz, 640 samples/packet = 13,333,333 ns; tolerance = 38,333,333 ns.
        let t0 = fasync::MonotonicInstant::from_nanos(1_000_000_000);
        tracker.record_sent(1, 640, t0);
        tracker.record_sent(1, 640, t0 + samples_to_duration(640, FREQ_48KHZ));

        // Expected at t0 + 26,666,666 ns; deadline is t0 + 64,999,999 ns.
        // Stall until t0 + 100,000,000 ns -> underflow of 73,333,334 ns and anchor resync.
        let stall_time = t0 + zx::MonotonicDuration::from_millis(100);
        tracker.record_sent(1, 640, stall_time);

        // Subsequent steady packets relative to the resynced anchor must not false-trigger.
        tracker.record_sent(1, 640, stall_time + samples_to_duration(640, FREQ_48KHZ));
        tracker.record_sent(1, 640, stall_time + samples_to_duration(1280, FREQ_48KHZ));

        let expected_underflow_ns = 100_000_000u64
            - u64::try_from(samples_to_duration(1280, FREQ_48KHZ).into_nanos()).unwrap();
        let expected_streaming_ns = 100_000_000u64
            + u64::try_from(samples_to_duration(1280, FREQ_48KHZ).into_nanos()).unwrap();
        assert_data_tree!(inspector, root: {
            audio_metrics: {
                source: {
                    packets_sent: 5u64,
                    streaming_duration_ns: expected_streaming_ns,
                    underflow_count: 1u64,
                    underflow_duration_ns: expected_underflow_ns,
                },
            },
        });
    }

    #[fuchsia::test]
    async fn cadence_tracker_multiple_sessions_ignore_pause_gap() {
        let inspector = inspect::Inspector::default();
        let metrics = attach_source_metrics(&inspector);
        let t0 = fasync::MonotonicInstant::from_nanos(1_000_000_000);

        // First streaming session (3 packets over 40 ms).
        {
            let mut session1 = SourceCadenceTracker::new(FREQ_48KHZ, metrics.clone());
            session1.record_sent(1, 1024, t0);
            session1.record_sent(1, 1024, t0 + zx::MonotonicDuration::from_millis(20));
            session1.record_sent(1, 1024, t0 + zx::MonotonicDuration::from_millis(40));
        }

        // Long 60-second idle pause (e.g. AudioDisabled or peer disconnect) before next session.
        let session2_start = t0 + zx::MonotonicDuration::from_seconds(60);
        {
            let mut session2 = SourceCadenceTracker::new(FREQ_48KHZ, metrics.clone());
            session2.record_sent(1, 1024, session2_start);
            session2.record_sent(1, 1024, session2_start + zx::MonotonicDuration::from_millis(20));
            session2.record_sent(1, 1024, session2_start + zx::MonotonicDuration::from_millis(40));
        }

        assert_data_tree!(inspector, root: {
            audio_metrics: {
                source: {
                    packets_sent: 6u64,
                    streaming_duration_ns: 80_000_000u64,
                    underflow_count: 0u64,
                    underflow_duration_ns: 0u64,
                },
            },
        });
    }

    #[fuchsia::test]
    async fn cadence_tracker_guards_backwards_time() {
        let t0 = fasync::MonotonicInstant::from_nanos(500_000_000);
        let backwards_inspector = inspect::Inspector::default();
        let backwards_metrics = attach_source_metrics(&backwards_inspector);
        let mut backwards_tracker = SourceCadenceTracker::new(FREQ_48KHZ, backwards_metrics);
        backwards_tracker.record_sent(1, 1024, t0);
        // Backwards timestamp must not underflow duration arithmetic or record an underflow.
        let earlier = t0 - zx::MonotonicDuration::from_millis(100);
        backwards_tracker.record_sent(1, 1024, earlier);
        backwards_tracker.record_sent(1, 1024, earlier + zx::MonotonicDuration::from_millis(20));
        assert_data_tree!(backwards_inspector, root: {
            audio_metrics: {
                source: {
                    packets_sent: 3u64,
                    streaming_duration_ns: 20_000_000u64,
                    underflow_count: 0u64,
                    underflow_duration_ns: 0u64,
                },
            },
        });
    }

    #[cfg(feature = "test_encoding")]
    mod encoding {
        use super::*;

        use bt_a2dp::media_types::*;
        use bt_avdtp::MediaCodecType;
        use bt_channel_test_support::{Transport, create_test_channels};
        use fuchsia_sync::{Mutex, RwLock};
        use futures::StreamExt;
        use std::sync::Arc;
        use test_case::test_case;
        use test_util::assert_gt;

        #[fuchsia::test]
        async fn configures_source_from_codec_config() {
            let builder =
                Builder::new(AudioSourceType::BigBen, false, Arc::new(SourceMetrics::default()))
                    .await
                    .expect("can encode");

            // Minimum SBC requirements are mono, 48kHz
            let mono_config = MediaCodecConfig::min_sbc();
            let task = builder.configure_task(&PeerId(1), &mono_config).expect("should build okay");
            assert_eq!(Some(48000), task.pcm_format.frames_per_second);
            assert_eq!(1, task.pcm_format.channel_map.as_ref().unwrap().len());

            // A standard SBC audio config which is stereo and 44.1kHz
            let sbc_codec_info = SbcCodecInfo::new(
                SbcSamplingFrequency::FREQ44100HZ,
                SbcChannelMode::JOINT_STEREO,
                SbcBlockCount::SIXTEEN,
                SbcSubBands::EIGHT,
                SbcAllocation::LOUDNESS,
                SbcCodecInfo::BITPOOL_MIN,
                SbcCodecInfo::BITPOOL_MAX,
            )
            .unwrap();
            let stereo_config = MediaCodecConfig::build(
                MediaCodecType::AUDIO_SBC,
                &sbc_codec_info.to_bytes().to_vec(),
            )
            .unwrap();

            let task =
                builder.configure_task(&PeerId(1), &stereo_config).expect("should build okay");
            assert_eq!(Some(44100), task.pcm_format.frames_per_second);
            assert_eq!(2, task.pcm_format.channel_map.as_ref().unwrap().len());
        }

        #[test_case(Transport::Socket ; "socket")]
        #[test_case(Transport::Fidl ; "fidl")]
        #[fuchsia::test]
        async fn source_media_stream_stats(transport: Transport) {
            let inspector = inspect::Inspector::default();
            let root = inspector.root();
            let source_metrics = attach_source_metrics(&inspector);
            let builder = Builder::new(AudioSourceType::BigBen, false, source_metrics)
                .await
                .expect("can encode");

            // Minimum SBC requirements are mono, 48kHz
            let mono_config = MediaCodecConfig::min_sbc();
            let mut task =
                builder.configure_task(&PeerId(1), &mono_config).expect("should build okay");
            MediaTaskRunner::iattach(&mut task, &root, "source_task").expect("should attach okay");

            let (local, mut remote) = create_test_channels(transport);
            let local = Arc::new(RwLock::new(local));
            let weak_local = Arc::downgrade(&local);
            let stream = MediaStream::new(Arc::new(Mutex::new(true)), weak_local);

            let _running_task = task.start(stream, None).expect("media should start");

            let _ = remote.next().await;

            // Yield to let the sender task complete its continuation and update inspect.
            fasync::Timer::new(std::time::Duration::from_millis(50)).await;

            let hierarchy = inspect::reader::read(&inspector).await.expect("read the inspect");

            // We don't know exactly how many were sent at this point, but make sure we got at
            // least some recorded.
            let total_bytes = hierarchy
                .get_property_by_path(&vec!["source_task", "data_stream", "total_bytes"])
                .expect("missing property");
            assert_gt!(total_bytes.uint().expect("uint"), 0);

            let bytes_per_second_current = hierarchy
                .get_property_by_path(&vec![
                    "source_task",
                    "data_stream",
                    "bytes_per_second_current",
                ])
                .expect("missing property");
            assert_gt!(bytes_per_second_current.uint().expect("uint"), 0);

            let packets_sent = hierarchy
                .get_property_by_path(&vec!["audio_metrics", "source", "packets_sent"])
                .expect("missing packets_sent property");
            assert_gt!(packets_sent.uint().expect("uint"), 0);
        }

        struct MockAudioSourceStream {
            item_rx: Arc<Mutex<futures::channel::mpsc::UnboundedReceiver<AudioStreamItem>>>,
            active_rx: Arc<Mutex<futures::channel::mpsc::UnboundedReceiver<bool>>>,
        }

        impl Stream for MockAudioSourceStream {
            type Item = fuchsia_audio_device::Result<AudioStreamItem>;
            fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                match self.item_rx.lock().poll_next_unpin(cx) {
                    Poll::Ready(Some(item)) => Poll::Ready(Some(Ok(item))),
                    Poll::Ready(None) => Poll::Ready(None),
                    Poll::Pending => Poll::Pending,
                }
            }
        }

        impl AudioSourceStream for MockAudioSourceStream {
            fn watch_active(&self) -> BoxFuture<'static, bool> {
                let rx = self.active_rx.clone();
                futures::future::poll_fn(move |cx| match rx.lock().poll_next_unpin(cx) {
                    Poll::Ready(Some(v)) => Poll::Ready(v),
                    Poll::Ready(None) => Poll::Ready(false),
                    Poll::Pending => Poll::Pending,
                })
                .boxed()
            }
        }

        struct MockAudioSourceStreamBuilder {
            item_rx: Arc<Mutex<futures::channel::mpsc::UnboundedReceiver<AudioStreamItem>>>,
            active_rx: Arc<Mutex<futures::channel::mpsc::UnboundedReceiver<bool>>>,
        }

        impl AudioSourceStreamBuilder for MockAudioSourceStreamBuilder {
            fn build(
                &self,
                _peer_id: &PeerId,
                _pcm_format: PcmFormat2,
                _external_delay: std::time::Duration,
                _inspect_parent: &mut Node,
            ) -> Result<Box<dyn AudioSourceStream>, MediaTaskError> {
                Ok(Box::new(MockAudioSourceStream {
                    item_rx: self.item_rx.clone(),
                    active_rx: self.active_rx.clone(),
                }))
            }
        }

        #[test_case(Transport::Socket ; "socket")]
        #[test_case(Transport::Fidl ; "fidl")]
        #[fuchsia::test]
        async fn running_task_ends_on_audio_disabled(transport: Transport) {
            let (item_tx, item_rx) = futures::channel::mpsc::unbounded();
            let (active_tx, active_rx) = futures::channel::mpsc::unbounded();
            let builder = MockAudioSourceStreamBuilder {
                item_rx: Arc::new(Mutex::new(item_rx)),
                active_rx: Arc::new(Mutex::new(active_rx)),
            };

            let mono_config = MediaCodecConfig::min_sbc();
            let pcm_format = PcmFormat2 {
                pcm_mode: Some(AudioPcmMode2::Linear),
                bits_per_sample: Some(16),
                frames_per_second: Some(48000),
                channel_map: Some(vec![AudioChannelId2::Fc]),
                ..Default::default()
            };

            let mut task = ConfiguredTask::build(
                pcm_format,
                AudioSourceType::AudioOut,
                Arc::new(Box::new(builder)),
                PeerId(1),
                &mono_config,
                Arc::new(SourceMetrics::default()),
            );

            let (local, _remote) = create_test_channels(transport);
            let local = Arc::new(RwLock::new(local));
            let weak_local = Arc::downgrade(&local);
            let stream = MediaStream::new(Arc::new(Mutex::new(true)), weak_local);

            let mut running_task = task.start(stream, None).expect("media should start");

            // Disable audio channels via stream event
            item_tx.unbounded_send(AudioStreamItem::AudioDisabled).expect("send active status");

            // Task should end with AudioDisabled
            let result = running_task.finished().await;
            assert_eq!(result.expect("finished ok"), MediaTaskStatus::AudioDisabled);

            // Calling watch_active on the task waits for reactivation
            let watch_active_fut = task.watch_active();
            active_tx.unbounded_send(true).expect("send active status");
            assert_eq!(watch_active_fut.await, true);
        }
    }
}
