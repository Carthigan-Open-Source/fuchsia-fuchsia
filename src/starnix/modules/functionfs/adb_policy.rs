// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![allow(dead_code)]

use starnix_logging::{log_info, log_warn};

pub(crate) const EVENT_HOST_RECONNECTED_CNXN_IN_PLACE: &str = "host_reconnected: CNXN in-place";
pub(crate) const EVENT_HOST_RECONNECTED_CNXN_RX_BUSY: &str = "host_reconnected: CNXN rx-busy";
pub(crate) const EVENT_HOST_RECONNECTED_CNXN_TX_BUSY: &str = "host_reconnected: CNXN tx-busy";

const ADB_HEADER_SIZE: usize = 24;
const ADB_COMMAND_CNXN: u32 = u32::from_le_bytes(*b"CNXN");
const ADB_COMMAND_AUTH: u32 = u32::from_le_bytes(*b"AUTH");
const ADB_COMMAND_STLS: u32 = u32::from_le_bytes(*b"STLS");
const ADB_PROTOCOL_VERSION_MIN: u32 = 0x01000000;
const ADB_CNXN_MAX_DATA_LEN: u32 = 4096;
const ADB_MAX_PAYLOAD: u32 = 1024 * 1024;
const DEFAULT_BULK_MAX_PACKET_SIZE: usize = 512;

/// Action requested by [`AdbSessionPolicy`] after inspecting a completed bulk OUT transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RxPolicyAction {
    /// Deliver the transfer to userspace readers, optionally recording a lifecycle Inspect event.
    Deliver { event: Option<&'static str> },
    /// Drop the transfer and tear down the USB session, optionally recording an Inspect event.
    ResetSession { event: Option<&'static str> },
}

/// Snapshot of bulk endpoint queue activity at the moment a bulk OUT completion is inspected.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EndpointActivity {
    pub(crate) ready_rx_len: usize,
    pub(crate) in_flight_tx_slots: usize,
    pub(crate) queued_tx_ops: usize,
}

struct AdbHeader {
    command: u32,
    arg0: u32,
    data_length: u32,
    magic: u32,
}

impl AdbHeader {
    fn from_bytes(bytes: &[u8]) -> Self {
        debug_assert!(bytes.len() >= ADB_HEADER_SIZE);
        Self {
            command: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            arg0: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            data_length: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            magic: u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]),
        }
    }

    fn is_valid(&self) -> bool {
        self.magic == (self.command ^ 0xffffffff) && self.data_length <= ADB_MAX_PAYLOAD
    }
}

fn is_handshake_response_command(command: u32) -> bool {
    matches!(command, ADB_COMMAND_CNXN | ADB_COMMAND_AUTH | ADB_COMMAND_STLS)
}

/// Tracks ADB packet boundaries across a stream of transfers that may split or coalesce packets.
///
/// Returns how many payload bytes of the current packet remain after `data`. A header split across
/// two transfers cannot be parsed; tracking resumes at the next transfer starting with a header.
fn payload_remaining_after(mut remaining: usize, mut data: &[u8]) -> usize {
    while !data.is_empty() {
        if remaining > 0 {
            let consumed = remaining.min(data.len());
            remaining -= consumed;
            data = &data[consumed..];
            continue;
        }
        if data.len() < ADB_HEADER_SIZE {
            return 0;
        }
        let header = AdbHeader::from_bytes(data);
        if !header.is_valid() {
            return 0;
        }
        remaining = header.data_length as usize;
        data = &data[ADB_HEADER_SIZE..];
    }
    remaining
}

/// ADB session policy implementing idle in-place `CNXN` reset and busy-session USB teardown.
///
/// When the host restarts its ADB server without a USB disconnect and sends a new `CNXN`:
/// - If nothing is in flight in either direction, resets the session in place: passes the `CNXN`
///   through to userspace and drops stale writes from the previous session until the client has
///   read the complete `CNXN` and responds with a valid `CNXN`, `AUTH`, or `STLS` header.
/// - If bulk OUT or bulk IN is busy (partial packet, undelivered RX, stale prefix bytes ahead of
///   the `CNXN`, in-flight or queued TX, incomplete outgoing packet, or an unanswered prior
///   in-place `CNXN`), requests a full USB session reset so both sides restart cleanly.
pub(crate) struct AdbSessionPolicy {
    bulk_max_packet_size: usize,
    host_data_received: bool,
    host_session_started: bool,
    rx_remaining_payload_bytes: usize,
    tx_remaining_payload_bytes: usize,
    awaiting_new_session_tx: bool,
}

impl Default for AdbSessionPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl AdbSessionPolicy {
    pub(crate) fn new() -> Self {
        Self::with_bulk_max_packet_size(DEFAULT_BULK_MAX_PACKET_SIZE)
    }

    fn with_bulk_max_packet_size(bulk_max_packet_size: usize) -> Self {
        assert!(bulk_max_packet_size > 0, "bulk_max_packet_size must be non-zero");
        Self {
            bulk_max_packet_size,
            host_data_received: false,
            host_session_started: false,
            rx_remaining_payload_bytes: 0,
            tx_remaining_payload_bytes: 0,
            awaiting_new_session_tx: false,
        }
    }

    /// Checks whether `packet` ends with a valid ADB `CNXN` header aligned to
    /// `self.bulk_max_packet_size`.
    ///
    /// A host sends a `CNXN` header as a single short packet. If a previous host transfer was
    /// interrupted mid-flight, the bulk OUT buffer may already hold whole max-packet-sized chunks
    /// ahead of the `CNXN`, so the header can only start at a multiple of `bulk_max_packet_size`.
    fn is_adb_connect(&self, packet: &[u8], slot_size: usize) -> bool {
        if packet.len() < ADB_HEADER_SIZE
            || packet.len() > slot_size
            || (packet.len() - ADB_HEADER_SIZE) % self.bulk_max_packet_size != 0
        {
            return false;
        }
        let header = AdbHeader::from_bytes(&packet[packet.len() - ADB_HEADER_SIZE..]);
        header.command == ADB_COMMAND_CNXN
            && header.magic == (ADB_COMMAND_CNXN ^ 0xffffffff)
            && header.data_length <= ADB_CNXN_MAX_DATA_LEN
            && header.arg0 >= ADB_PROTOCOL_VERSION_MIN
    }

    /// Resets per-connection protocol state on USB online/offline transitions.
    pub(crate) fn on_status_changed(&mut self, was_online: bool, new_online: bool) {
        if was_online != new_online {
            self.host_data_received = false;
            self.host_session_started = false;
            self.rx_remaining_payload_bytes = 0;
            self.tx_remaining_payload_bytes = 0;
            self.awaiting_new_session_tx = false;
        }
    }

    /// Inspects a completed bulk OUT transfer before it is enqueued for userspace readers.
    pub(crate) fn on_rx_completed(
        &mut self,
        packet: &[u8],
        slot_size: usize,
        activity: EndpointActivity,
    ) -> RxPolicyAction {
        let mut event = None;
        if (self.host_session_started || self.rx_remaining_payload_bytes > 0)
            && self.is_adb_connect(packet, slot_size)
        {
            let rx_busy = self.rx_remaining_payload_bytes > 0
                || activity.ready_rx_len > 0
                || packet.len() > ADB_HEADER_SIZE;
            let tx_busy = activity.in_flight_tx_slots > 0
                || activity.queued_tx_ops > 0
                || self.tx_remaining_payload_bytes > 0
                || self.awaiting_new_session_tx;
            if !rx_busy && !tx_busy {
                log_info!(
                    "Received adb CNXN during an existing host session with nothing in flight; \
                     resetting the session without restarting USB"
                );
                self.awaiting_new_session_tx = true;
                event = Some(EVENT_HOST_RECONNECTED_CNXN_IN_PLACE);
            } else {
                let reason = if rx_busy {
                    EVENT_HOST_RECONNECTED_CNXN_RX_BUSY
                } else {
                    EVENT_HOST_RECONNECTED_CNXN_TX_BUSY
                };
                log_warn!(
                    "Received adb CNXN during an existing host session with data in flight \
                     (bulk OUT: {} payload bytes to deliver, {} undelivered transfers, \
                     {} stale bytes; bulk IN: {} requests in flight, {} queued transfers, \
                     {} payload bytes to queue{}); resetting USB session",
                    self.rx_remaining_payload_bytes,
                    activity.ready_rx_len,
                    packet.len().saturating_sub(ADB_HEADER_SIZE),
                    activity.in_flight_tx_slots,
                    activity.queued_tx_ops,
                    self.tx_remaining_payload_bytes,
                    if self.awaiting_new_session_tx {
                        ", answer to a previous CNXN not sent yet"
                    } else {
                        ""
                    }
                );
                return RxPolicyAction::ResetSession { event: Some(reason) };
            }
        }
        self.host_data_received = true;
        RxPolicyAction::Deliver { event }
    }

    /// Updates RX packet-boundary tracking as bytes are delivered to userspace readers.
    pub(crate) fn on_rx_delivered(&mut self, bytes: &[u8]) {
        self.rx_remaining_payload_bytes =
            payload_remaining_after(self.rx_remaining_payload_bytes, bytes);
    }

    /// Returns `true` if an incoming online bulk IN write belongs to a superseded session and
    /// should be dropped with `Ok(len)` instead of being transmitted.
    pub(crate) fn should_drop_tx(&mut self, data: &[u8], ready_rx_empty: bool) -> bool {
        if !self.awaiting_new_session_tx {
            return false;
        }
        // After an in-place session reset, the client's first packet for the new session answers
        // the CNXN (with CNXN, AUTH, or STLS), starts with a 24-byte header, and is queued only
        // after the full CNXN has been delivered. Anything else belongs to the previous session,
        // including any orphaned payload after a cancelled header.
        if self.rx_remaining_payload_bytes > 0 || !ready_rx_empty || data.len() != ADB_HEADER_SIZE {
            return true;
        }
        let header = AdbHeader::from_bytes(data);
        if !header.is_valid() || !is_handshake_response_command(header.command) {
            return true;
        }
        self.awaiting_new_session_tx = false;
        false
    }

    /// Updates TX packet-boundary and session-activity tracking when a non-cancelled write commits
    /// its first chunk to bulk IN hardware.
    pub(crate) fn on_tx_committed(&mut self, data: &[u8], is_online: bool) {
        if is_online {
            if self.host_data_received {
                self.host_session_started = true;
            }
            self.tx_remaining_payload_bytes =
                payload_remaining_after(self.tx_remaining_payload_bytes, data);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::FunctionFsStats;
    use crate::endpoint_actor::tests::{
        make_completion, make_pending_read, make_pending_write, setup_test_actor_with_policy,
    };
    use crate::endpoint_actor::{EndpointActor, RxCompletionOutcome};
    use crate::slot_pool::BULK_RX_SG_SLOT_SIZE;
    use crate::slot_pool::tests::TestEndpoint;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    const ADB_COMMAND_WRTE: u32 = u32::from_le_bytes(*b"WRTE");

    pub(crate) fn make_adb_header(
        command: u32,
        arg0: u32,
        data_length: u32,
    ) -> [u8; ADB_HEADER_SIZE] {
        let mut hdr = [0u8; ADB_HEADER_SIZE];
        hdr[0..4].copy_from_slice(&command.to_le_bytes());
        hdr[4..8].copy_from_slice(&arg0.to_le_bytes());
        hdr[8..12].copy_from_slice(&(256 * 1024u32).to_le_bytes());
        hdr[12..16].copy_from_slice(&data_length.to_le_bytes());
        hdr[20..24].copy_from_slice(&(command ^ 0xffffffff).to_le_bytes());
        hdr
    }

    pub(crate) fn make_adb_cnxn_header(arg0: u32, data_length: u32) -> [u8; ADB_HEADER_SIZE] {
        make_adb_header(ADB_COMMAND_CNXN, arg0, data_length)
    }

    async fn start_host_session(
        actor: &mut EndpointActor,
        bulk_out_ep: &mut TestEndpoint,
        bulk_in_ep: &mut TestEndpoint,
    ) -> Vec<fidl_fuchsia_hardware_usb_request::Request> {
        actor.on_status_changed(true);
        let rx_slots = bulk_out_ep.next_queued_batch().await;

        let cnxn = make_adb_cnxn_header(0x01000001, 0);
        bulk_out_ep.write_request_data(&rx_slots[0], &cnxn);
        let (r_req, r_res, _) = make_pending_read(128);
        actor.on_read_request(r_req);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[0], Ok(()), cnxn.len())]),
            RxCompletionOutcome::default()
        );
        assert_eq!(r_res.take_or_cancel(Ok(())).expect("initial cnxn"), cnxn);

        let (w_req, w, _) = make_pending_write(&cnxn);
        actor.push_write(w_req);
        actor.pump_tx();
        let tx_batch = bulk_in_ep.next_queued_batch().await;
        actor.on_tx_completions(vec![make_completion(&tx_batch[0], Ok(()), cnxn.len())]);
        assert_eq!(w.take_or_cancel(Ok(())), Ok(cnxn.len()));
        assert!(actor.policy().expect("adb policy").host_session_started);
        rx_slots
    }

    #[fuchsia::test]
    fn test_is_adb_connect_validates_alignment_and_fields() {
        let policy = AdbSessionPolicy::new();
        let cnxn = make_adb_cnxn_header(0x01000001, 64);
        assert!(policy.is_adb_connect(&cnxn, BULK_RX_SG_SLOT_SIZE));

        let mut trailing_aligned = vec![0xaau8; 2 * DEFAULT_BULK_MAX_PACKET_SIZE];
        trailing_aligned.extend_from_slice(&cnxn);
        assert!(policy.is_adb_connect(&trailing_aligned, BULK_RX_SG_SLOT_SIZE));

        let mut misaligned = vec![0xbbu8; DEFAULT_BULK_MAX_PACKET_SIZE + 100];
        misaligned.extend_from_slice(&cnxn);
        assert!(!policy.is_adb_connect(&misaligned, BULK_RX_SG_SLOT_SIZE));

        assert!(
            !policy.is_adb_connect(&make_adb_cnxn_header(0x00fffffe, 64), BULK_RX_SG_SLOT_SIZE)
        );
        assert!(!policy.is_adb_connect(
            &make_adb_cnxn_header(0x01000001, ADB_CNXN_MAX_DATA_LEN + 1),
            BULK_RX_SG_SLOT_SIZE
        ));
        assert!(!policy.is_adb_connect(&cnxn, 16));

        let mut bad_magic = cnxn;
        bad_magic[20] ^= 0xff;
        assert!(!policy.is_adb_connect(&bad_magic, BULK_RX_SG_SLOT_SIZE));

        let ss_policy = AdbSessionPolicy::with_bulk_max_packet_size(1024);
        let mut hs_only_aligned = vec![0xccu8; 512];
        hs_only_aligned.extend_from_slice(&cnxn);
        assert!(!ss_policy.is_adb_connect(&hs_only_aligned, BULK_RX_SG_SLOT_SIZE));
        assert!(ss_policy.is_adb_connect(&trailing_aligned, BULK_RX_SG_SLOT_SIZE));
    }

    #[fuchsia::test]
    fn test_adb_policy_on_status_changed_resets_session_and_payload_latches() {
        let mut policy = AdbSessionPolicy::new();
        let idle = EndpointActivity { ready_rx_len: 0, in_flight_tx_slots: 0, queued_tx_ops: 0 };
        let cnxn = make_adb_cnxn_header(0x01000001, 32);
        let wrte = make_adb_header(ADB_COMMAND_WRTE, 1, 64);

        // Drive every latch into a non-zero / active state.
        assert_eq!(
            policy.on_rx_completed(&cnxn, BULK_RX_SG_SLOT_SIZE, idle),
            RxPolicyAction::Deliver { event: None }
        );
        policy.on_rx_delivered(&cnxn);
        policy.on_tx_committed(&wrte, true);
        assert!(policy.host_data_received);
        assert!(policy.host_session_started);
        assert_eq!(policy.rx_remaining_payload_bytes, 32);
        assert_eq!(policy.tx_remaining_payload_bytes, 64);

        // No-op transition (same online state) must preserve all latches.
        policy.on_status_changed(true, true);
        assert!(policy.host_data_received);
        assert!(policy.host_session_started);
        assert_eq!(policy.rx_remaining_payload_bytes, 32);
        assert_eq!(policy.tx_remaining_payload_bytes, 64);

        // Also latch `awaiting_new_session_tx` via an idle mid-session CNXN.
        policy.on_rx_delivered(&[0u8; 32]);
        policy.on_tx_committed(&[0u8; 64], true);
        assert_eq!(
            policy.on_rx_completed(
                &make_adb_cnxn_header(0x01000001, 0),
                BULK_RX_SG_SLOT_SIZE,
                idle
            ),
            RxPolicyAction::Deliver { event: Some(EVENT_HOST_RECONNECTED_CNXN_IN_PLACE) }
        );
        assert!(policy.awaiting_new_session_tx);
        policy.on_rx_delivered(&cnxn);
        policy.on_tx_committed(&wrte, true);

        // Going offline clears every latch cleanly.
        policy.on_status_changed(true, false);
        assert!(!policy.host_data_received);
        assert!(!policy.host_session_started);
        assert_eq!(policy.rx_remaining_payload_bytes, 0);
        assert_eq!(policy.tx_remaining_payload_bytes, 0);
        assert!(!policy.awaiting_new_session_tx);

        // Reconnecting (false -> true) starts a fresh session without treating the first CNXN as a
        // mid-session reconnect.
        policy.on_status_changed(false, true);
        assert_eq!(
            policy.on_rx_completed(&cnxn, BULK_RX_SG_SLOT_SIZE, idle),
            RxPolicyAction::Deliver { event: None }
        );
    }

    #[fuchsia::test]
    async fn test_adb_policy_idle_cnxn_resets_in_place_and_drops_stale_tx_until_answer() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, stats) =
            setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;
        let rx_slots = start_host_session(&mut actor, &mut bulk_out_ep, &mut bulk_in_ep).await;

        let banner_len = 32u32;
        let new_cnxn_hdr = make_adb_cnxn_header(0x01000001, banner_len);
        let new_cnxn_banner = vec![b'h'; banner_len as usize];
        let stale_wrte_hdr = make_adb_header(ADB_COMMAND_WRTE, 1, 22);
        let stale_wrte_payload = vec![0xcdu8; 22];

        let mut expected_drops = 0u64;
        let mut slot_idx = 1usize;

        let expect_tx_dropped = |actor: &mut EndpointActor,
                                 stats: &Arc<FunctionFsStats>,
                                 data: &[u8],
                                 expected_drops: &mut u64| {
            let (req, pending, _) = make_pending_write(data);
            actor.push_write(req);
            actor.pump_tx();
            assert_eq!(pending.take_or_cancel(Ok(())), Ok(data.len()));
            assert!(!actor.has_pending_tx(), "dropped stale TX must not remain in tx_ops");
            *expected_drops += 1;
            assert_eq!(stats.ep2_dropped_stale_tx.load(Ordering::Relaxed), *expected_drops);
        };

        for answer_cmd in [ADB_COMMAND_AUTH, ADB_COMMAND_STLS, ADB_COMMAND_CNXN] {
            let answer_hdr = make_adb_header(answer_cmd, 1, 16);
            let answer_payload = vec![b'd'; 16];

            // 1. Host sends CNXN header while idle -> in-place reset, no USB teardown.
            bulk_out_ep.write_request_data(&rx_slots[slot_idx], &new_cnxn_hdr);
            let outcome = actor.on_rx_completions(vec![make_completion(
                &rx_slots[slot_idx],
                Ok(()),
                new_cnxn_hdr.len(),
            )]);
            slot_idx += 1;
            assert_eq!(
                outcome,
                RxCompletionOutcome {
                    reset_session: false,
                    events: vec![EVENT_HOST_RECONNECTED_CNXN_IN_PLACE],
                }
            );

            // Until the client reads both the CNXN header and its banner, even a valid answer
            // header is treated as belonging to the previous session and dropped.
            expect_tx_dropped(&mut actor, &stats, &answer_hdr, &mut expected_drops);

            let (r_hdr, hdr_res, _) = make_pending_read(128);
            actor.on_read_request(r_hdr);
            assert_eq!(hdr_res.take_or_cancel(Ok(())).expect("cnxn hdr"), new_cnxn_hdr);
            expect_tx_dropped(&mut actor, &stats, &answer_hdr, &mut expected_drops);

            bulk_out_ep.write_request_data(&rx_slots[slot_idx], &new_cnxn_banner);
            assert_eq!(
                actor.on_rx_completions(vec![make_completion(
                    &rx_slots[slot_idx],
                    Ok(()),
                    new_cnxn_banner.len(),
                )]),
                RxCompletionOutcome::default()
            );
            slot_idx += 1;
            let (r_banner, banner_res, _) = make_pending_read(128);
            actor.on_read_request(r_banner);
            assert_eq!(banner_res.take_or_cancel(Ok(())).expect("cnxn banner"), new_cnxn_banner);

            // 2. Stale packets queued before answering the new CNXN are dropped, including an
            // orphaned header whose payload was cancelled by adbd.
            expect_tx_dropped(&mut actor, &stats, &stale_wrte_hdr, &mut expected_drops);
            expect_tx_dropped(&mut actor, &stats, &stale_wrte_payload, &mut expected_drops);
            expect_tx_dropped(&mut actor, &stats, &stale_wrte_hdr, &mut expected_drops);

            // 3. The client's answer to the new CNXN (AUTH, STLS, or CNXN) and its payload pass
            // through to bulk IN hardware.
            let (ans_hdr_req, ans_hdr_res, _) = make_pending_write(&answer_hdr);
            let (ans_pay_req, ans_pay_res, _) = make_pending_write(&answer_payload);
            actor.push_write(ans_hdr_req);
            actor.push_write(ans_pay_req);
            actor.pump_tx();

            let tx_batch = bulk_in_ep.next_queued_batch().await;
            assert_eq!(tx_batch.len(), 2);
            assert_eq!(bulk_in_ep.read_request_data(&tx_batch[0]), answer_hdr);
            assert_eq!(bulk_in_ep.read_request_data(&tx_batch[1]), answer_payload);
            actor.on_tx_completions(vec![
                make_completion(&tx_batch[0], Ok(()), answer_hdr.len()),
                make_completion(&tx_batch[1], Ok(()), answer_payload.len()),
            ]);
            assert_eq!(ans_hdr_res.take_or_cancel(Ok(())), Ok(answer_hdr.len()));
            assert_eq!(ans_pay_res.take_or_cancel(Ok(())), Ok(answer_payload.len()));
        }
    }

    #[fuchsia::test]
    async fn test_adb_policy_cancelled_handshake_reply_keeps_awaiting_new_session_tx() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, stats) =
            setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;
        let rx_slots = start_host_session(&mut actor, &mut bulk_out_ep, &mut bulk_in_ep).await;
        let cnxn = make_adb_cnxn_header(0x01000001, 0);

        // Trigger idle in-place reset and deliver the CNXN to userspace.
        bulk_out_ep.write_request_data(&rx_slots[1], &cnxn);
        let (r1, r1_res, _) = make_pending_read(128);
        actor.on_read_request(r1);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[1], Ok(()), cnxn.len())]),
            RxCompletionOutcome {
                reset_session: false,
                events: vec![EVENT_HOST_RECONNECTED_CNXN_IN_PLACE],
            }
        );
        assert_eq!(r1_res.take_or_cancel(Ok(())).expect("cnxn"), cnxn);

        // Queue a valid AUTH reply and cancel it BEFORE pump_tx(). Because `should_drop_tx` runs
        // in `pump_tx()` after the cancel pass, `awaiting_new_session_tx` stays true and a
        // subsequent stale WRTE is still dropped.
        let auth_hdr = make_adb_header(ADB_COMMAND_AUTH, 1, 0);
        let (auth_req, auth_res, auth_cancel) = make_pending_write(&auth_hdr);
        actor.push_write(auth_req);
        auth_cancel.store(true, Ordering::Release);

        let stale_wrte = make_adb_header(ADB_COMMAND_WRTE, 1, 0);
        let (stale_req, stale_res, _) = make_pending_write(&stale_wrte);
        actor.push_write(stale_req);

        actor.pump_tx();
        assert!(auth_res.is_waiting());
        assert_eq!(stale_res.take_or_cancel(Ok(())), Ok(stale_wrte.len()));
        assert_eq!(stats.ep2_dropped_stale_tx.load(Ordering::Relaxed), 1);
        assert!(actor.policy().expect("adb policy").awaiting_new_session_tx);
    }

    #[fuchsia::test]
    async fn test_adb_policy_cnxn_before_client_answers_previous_cnxn_resets_tx_busy() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) =
            setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;
        let rx_slots = start_host_session(&mut actor, &mut bulk_out_ep, &mut bulk_in_ep).await;
        let cnxn = make_adb_cnxn_header(0x01000001, 0);

        // First mid-session CNXN resets in place and is delivered to the client.
        bulk_out_ep.write_request_data(&rx_slots[1], &cnxn);
        let (r1, r1_res, _) = make_pending_read(128);
        actor.on_read_request(r1);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[1], Ok(()), cnxn.len())]),
            RxCompletionOutcome {
                reset_session: false,
                events: vec![EVENT_HOST_RECONNECTED_CNXN_IN_PLACE],
            }
        );
        assert_eq!(r1_res.take_or_cancel(Ok(())).expect("first cnxn"), cnxn);

        // A second CNXN arrives before the client answers the first -> tx-busy reset.
        bulk_out_ep.write_request_data(&rx_slots[2], &cnxn);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[2], Ok(()), cnxn.len())]),
            RxCompletionOutcome {
                reset_session: true,
                events: vec![EVENT_HOST_RECONNECTED_CNXN_TX_BUSY],
            }
        );
    }

    #[fuchsia::test]
    async fn test_adb_policy_cnxn_while_bulk_in_busy_resets_tx_busy() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) =
            setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;
        let rx_slots = start_host_session(&mut actor, &mut bulk_out_ep, &mut bulk_in_ep).await;

        let stale_hdr = make_adb_header(ADB_COMMAND_WRTE, 1, 22);
        let (stale_req, stale_done, _) = make_pending_write(&stale_hdr);
        actor.push_write(stale_req);
        actor.pump_tx();
        let _in_flight = bulk_in_ep.next_queued_batch().await;
        assert!(stale_done.is_waiting());

        let cnxn = make_adb_cnxn_header(0x01000001, 0);
        bulk_out_ep.write_request_data(&rx_slots[1], &cnxn);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[1], Ok(()), cnxn.len())]),
            RxCompletionOutcome {
                reset_session: true,
                events: vec![EVENT_HOST_RECONNECTED_CNXN_TX_BUSY],
            }
        );
    }

    #[fuchsia::test]
    async fn test_adb_policy_cnxn_while_outgoing_packet_incomplete_resets_tx_busy() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) =
            setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;
        let rx_slots = start_host_session(&mut actor, &mut bulk_out_ep, &mut bulk_in_ep).await;

        // Client sends WRTE header (data_length = 100) and finishes TX, leaving payload unsent.
        let wrte_hdr = make_adb_header(ADB_COMMAND_WRTE, 1, 100);
        let (hdr_req, hdr_done, _) = make_pending_write(&wrte_hdr);
        actor.push_write(hdr_req);
        actor.pump_tx();
        let tx_batch = bulk_in_ep.next_queued_batch().await;
        actor.on_tx_completions(vec![make_completion(&tx_batch[0], Ok(()), wrte_hdr.len())]);
        assert_eq!(hdr_done.take_or_cancel(Ok(())), Ok(wrte_hdr.len()));

        let cnxn = make_adb_cnxn_header(0x01000001, 0);
        bulk_out_ep.write_request_data(&rx_slots[1], &cnxn);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[1], Ok(()), cnxn.len())]),
            RxCompletionOutcome {
                reset_session: true,
                events: vec![EVENT_HOST_RECONNECTED_CNXN_TX_BUSY],
            }
        );
    }

    #[fuchsia::test]
    async fn test_adb_policy_offline_queued_tx_tracked_and_cancelled_tx_does_not_poison() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) =
            setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;

        // 1. Queue an incomplete WRTE header while offline, plus a second WRTE header that gets
        // cancelled before going online.
        let wrte_hdr = make_adb_header(ADB_COMMAND_WRTE, 1, 100);
        let (hdr_req, hdr_done, _) = make_pending_write(&wrte_hdr);
        actor.push_write(hdr_req);

        let cancelled_hdr = make_adb_header(ADB_COMMAND_WRTE, 2, 500);
        let (cancelled_req, _cancelled_done, cancel_flag) = make_pending_write(&cancelled_hdr);
        actor.push_write(cancelled_req);
        cancel_flag.store(true, Ordering::Release);

        // 2. Going online commits only the non-cancelled WRTE header; host sends first CNXN.
        actor.on_status_changed(true);
        let rx_slots = bulk_out_ep.next_queued_batch().await;
        let tx_batch1 = bulk_in_ep.next_queued_batch().await;
        assert_eq!(tx_batch1.len(), 1);
        actor.on_tx_completions(vec![make_completion(&tx_batch1[0], Ok(()), wrte_hdr.len())]);
        assert_eq!(hdr_done.take_or_cancel(Ok(())), Ok(wrte_hdr.len()));
        assert!(!actor.policy().expect("adb policy").host_session_started);
        assert_eq!(actor.policy().expect("adb policy").tx_remaining_payload_bytes, 100);

        let cnxn = make_adb_cnxn_header(0x01000001, 0);
        bulk_out_ep.write_request_data(&rx_slots[0], &cnxn);
        let (r0, r0_res, _) = make_pending_read(128);
        actor.on_read_request(r0);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[0], Ok(()), cnxn.len())]),
            RxCompletionOutcome::default()
        );
        assert_eq!(r0_res.take_or_cancel(Ok(())).expect("first cnxn"), cnxn);

        // 3. Client sends 60 of the 100 payload bytes -> host_session_started = true, 40 remaining.
        let part_payload = vec![0xabu8; 60];
        let (part_req, part_done, _) = make_pending_write(&part_payload);
        actor.push_write(part_req);
        actor.pump_tx();
        let tx_batch2 = bulk_in_ep.next_queued_batch().await;
        actor.on_tx_completions(vec![make_completion(&tx_batch2[0], Ok(()), part_payload.len())]);
        assert_eq!(part_done.take_or_cancel(Ok(())), Ok(part_payload.len()));
        assert_eq!(actor.policy().expect("adb policy").tx_remaining_payload_bytes, 40);

        // 4. New CNXN arrives while bulk IN is idle but outgoing packet has 40 bytes remaining.
        bulk_out_ep.write_request_data(&rx_slots[1], &cnxn);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[1], Ok(()), cnxn.len())]),
            RxCompletionOutcome {
                reset_session: true,
                events: vec![EVENT_HOST_RECONNECTED_CNXN_TX_BUSY],
            }
        );
    }

    #[fuchsia::test]
    async fn test_adb_policy_rx_busy_cases_reset_session() {
        // Case 1: Incomplete RX payload (coalesced complete WRTE + partial second WRTE).
        {
            let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) =
                setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;
            let rx_slots = start_host_session(&mut actor, &mut bulk_out_ep, &mut bulk_in_ep).await;

            let mut transfer = make_adb_header(ADB_COMMAND_WRTE, 1, 512).to_vec();
            transfer.resize(transfer.len() + 512, 0xab);
            transfer.extend_from_slice(&make_adb_header(ADB_COMMAND_WRTE, 2, 100));
            transfer.resize(transfer.len() + 10, 0xcd);
            bulk_out_ep.write_request_data(&rx_slots[1], &transfer);
            let (r1, r1_res, _) = make_pending_read(4096);
            actor.on_read_request(r1);
            assert_eq!(
                actor.on_rx_completions(vec![make_completion(
                    &rx_slots[1],
                    Ok(()),
                    transfer.len()
                )]),
                RxCompletionOutcome::default()
            );
            assert_eq!(r1_res.take_or_cancel(Ok(())).expect("coalesced").len(), transfer.len());
            assert_eq!(actor.policy().expect("adb policy").rx_remaining_payload_bytes, 90);

            let cnxn = make_adb_cnxn_header(0x01000001, 0);
            bulk_out_ep.write_request_data(&rx_slots[2], &cnxn);
            assert_eq!(
                actor.on_rx_completions(vec![make_completion(&rx_slots[2], Ok(()), cnxn.len())]),
                RxCompletionOutcome {
                    reset_session: true,
                    events: vec![EVENT_HOST_RECONNECTED_CNXN_RX_BUSY],
                }
            );
        }

        // Case 2: Undelivered transfer sitting in ready_rx when CNXN arrives.
        {
            let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) =
                setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;
            let rx_slots = start_host_session(&mut actor, &mut bulk_out_ep, &mut bulk_in_ep).await;

            let wrte_hdr = make_adb_header(ADB_COMMAND_WRTE, 1, 0);
            bulk_out_ep.write_request_data(&rx_slots[1], &wrte_hdr);
            assert_eq!(
                actor.on_rx_completions(vec![make_completion(
                    &rx_slots[1],
                    Ok(()),
                    wrte_hdr.len()
                )]),
                RxCompletionOutcome::default()
            );
            assert_eq!(actor.ready_rx_len(), 1);

            let cnxn = make_adb_cnxn_header(0x01000001, 0);
            bulk_out_ep.write_request_data(&rx_slots[2], &cnxn);
            assert_eq!(
                actor.on_rx_completions(vec![make_completion(&rx_slots[2], Ok(()), cnxn.len())]),
                RxCompletionOutcome {
                    reset_session: true,
                    events: vec![EVENT_HOST_RECONNECTED_CNXN_RX_BUSY],
                }
            );
        }

        // Case 3: MPS-aligned CNXN preceded by stale bytes in the same transfer (actual_len > 24).
        {
            let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) =
                setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;
            let rx_slots = start_host_session(&mut actor, &mut bulk_out_ep, &mut bulk_in_ep).await;
            let cnxn = make_adb_cnxn_header(0x01000001, 32);

            // Misaligned CNXN-like bytes (512 + 100 + 24) pass through normally.
            let mut misaligned = vec![0xabu8; 512 + 100];
            misaligned.extend_from_slice(&cnxn);
            bulk_out_ep.write_request_data(&rx_slots[1], &misaligned);
            let (r1, r1_res, _) = make_pending_read(4096);
            actor.on_read_request(r1);
            assert_eq!(
                actor.on_rx_completions(vec![make_completion(
                    &rx_slots[1],
                    Ok(()),
                    misaligned.len()
                )]),
                RxCompletionOutcome::default()
            );
            assert_eq!(r1_res.take_or_cancel(Ok(())).expect("misaligned").len(), misaligned.len());

            // MPS-aligned CNXN with 1024 stale prefix bytes resets as rx-busy.
            let mut aligned = vec![0xcdu8; 1024];
            aligned.extend_from_slice(&cnxn);
            bulk_out_ep.write_request_data(&rx_slots[2], &aligned);
            assert_eq!(
                actor.on_rx_completions(vec![make_completion(&rx_slots[2], Ok(()), aligned.len())]),
                RxCompletionOutcome {
                    reset_session: true,
                    events: vec![EVENT_HOST_RECONNECTED_CNXN_RX_BUSY],
                }
            );
        }

        // Case 4: Initial CNXN header delivered with unfinished banner, before any TX reply.
        {
            let (mut actor, mut bulk_out_ep, _bulk_in_ep, _stats) =
                setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;
            actor.on_status_changed(true);
            let rx_slots = bulk_out_ep.next_queued_batch().await;

            let first_cnxn = make_adb_cnxn_header(0x01000001, 32);
            bulk_out_ep.write_request_data(&rx_slots[0], &first_cnxn);
            let (r0, r0_res, _) = make_pending_read(128);
            actor.on_read_request(r0);
            assert_eq!(
                actor.on_rx_completions(vec![make_completion(
                    &rx_slots[0],
                    Ok(()),
                    first_cnxn.len()
                )]),
                RxCompletionOutcome::default()
            );
            assert_eq!(r0_res.take_or_cancel(Ok(())).expect("first cnxn"), first_cnxn);
            assert!(!actor.policy().expect("adb policy").host_session_started);
            assert_eq!(actor.policy().expect("adb policy").rx_remaining_payload_bytes, 32);

            let second_cnxn = make_adb_cnxn_header(0x01000001, 0);
            bulk_out_ep.write_request_data(&rx_slots[1], &second_cnxn);
            assert_eq!(
                actor.on_rx_completions(vec![make_completion(
                    &rx_slots[1],
                    Ok(()),
                    second_cnxn.len()
                )]),
                RxCompletionOutcome {
                    reset_session: true,
                    events: vec![EVENT_HOST_RECONNECTED_CNXN_RX_BUSY],
                }
            );
        }
    }

    #[fuchsia::test]
    async fn test_none_policy_passes_mid_session_cnxn_and_tx_through() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, stats) =
            setup_test_actor_with_policy(true, None).await;
        actor.on_status_changed(true);
        let rx_slots = bulk_out_ep.next_queued_batch().await;

        let cnxn = make_adb_cnxn_header(0x01000001, 32);
        // Deliver initial CNXN with unfinished 32-byte banner and send a TX packet.
        bulk_out_ep.write_request_data(&rx_slots[0], &cnxn);
        let (r0, r0_res, _) = make_pending_read(128);
        actor.on_read_request(r0);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[0], Ok(()), cnxn.len())]),
            RxCompletionOutcome::default()
        );
        assert_eq!(r0_res.take_or_cancel(Ok(())).expect("first"), cnxn);

        let (w0_req, w0, _) = make_pending_write(&cnxn);
        actor.push_write(w0_req);
        actor.pump_tx();
        let tx_batch = bulk_in_ep.next_queued_batch().await;
        actor.on_tx_completions(vec![make_completion(&tx_batch[0], Ok(()), cnxn.len())]);
        assert_eq!(w0.take_or_cancel(Ok(())), Ok(cnxn.len()));

        // A second CNXN arrives while rx/tx would look busy under ADB policy, but `policy: None`
        // passes both the CNXN and subsequent writes straight through without resetting or dropping.
        bulk_out_ep.write_request_data(&rx_slots[1], &cnxn);
        let (r1, r1_res, _) = make_pending_read(128);
        actor.on_read_request(r1);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[1], Ok(()), cnxn.len())]),
            RxCompletionOutcome::default()
        );
        assert_eq!(r1_res.take_or_cancel(Ok(())).expect("second"), cnxn);

        let (w1_req, w1, _) = make_pending_write(b"passthrough");
        actor.push_write(w1_req);
        actor.pump_tx();
        let tx_batch2 = bulk_in_ep.next_queued_batch().await;
        assert_eq!(bulk_in_ep.read_request_data(&tx_batch2[0]), b"passthrough");
        actor.on_tx_completions(vec![make_completion(&tx_batch2[0], Ok(()), 11)]);
        assert_eq!(w1.take_or_cancel(Ok(())), Ok(11));
        assert_eq!(stats.ep2_dropped_stale_tx.load(Ordering::Relaxed), 0);
    }

    #[fuchsia::test]
    fn test_run_endpoint_actor_adb_policy_records_events_and_drops_undrained_write_rx() {
        use crate::FunctionFsState;
        use crate::endpoint_actor::tests::clone_vmo_id_request;
        use crate::endpoint_actor::{ActorHandle, run_endpoint_actor};
        use fidl::endpoints::RequestStream;
        use fidl_fuchsia_hardware_adb as fadb;
        use fidl_fuchsia_hardware_usb_endpoint as fendpoint;
        use fuchsia_async as fasync;
        use futures::FutureExt as _;
        use futures::future::Fuse;
        use starnix_sync::LockDepMutex;

        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));
        let (adb_proxy, adb_stream) =
            fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
        let (bulk_out_proxy, bulk_out_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let (bulk_in_proxy, bulk_in_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
        let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
        let (handle, receivers) = ActorHandle::new_pair();
        let state = Arc::new(LockDepMutex::new(FunctionFsState {
            session_id: 1,
            has_input_output_endpoints: true,
            ..Default::default()
        }));
        let stats = Arc::new(FunctionFsStats::default());
        let mut next_session: Fuse<futures::future::Pending<()>> = Fuse::terminated();

        let mut actor_fut = Box::pin(
            run_endpoint_actor(
                adb_proxy,
                None,
                bulk_out_proxy,
                None,
                bulk_in_proxy,
                &receivers,
                &mut next_session,
                Arc::clone(&state),
                Arc::clone(&stats),
                1,
                Some(AdbSessionPolicy::new()),
            )
            .fuse(),
        );

        {
            let mut init_driver = Box::pin(
                async {
                    futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                }
                .fuse(),
            );
            let mut combined = Box::pin(async {
                futures::select! {
                    _ = actor_fut => panic!("actor exited during init"),
                    _ = init_driver => {}
                }
            });
            assert!(exec.run_until_stalled(&mut combined).is_ready());
        }

        adb_stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let rx_slots = match exec.run_until_stalled(&mut Box::pin(bulk_out_ep.next_queued_batch()))
        {
            std::task::Poll::Ready(b) => b,
            std::task::Poll::Pending => panic!("expected initial RX batch"),
        };

        // Establish initial host session (RX CNXN + TX CNXN reply).
        let cnxn = make_adb_cnxn_header(0x01000001, 0);
        let (r0, r0_res, _) = make_pending_read(128);
        handle.read_tx.send_blocking(r0).expect("send r0");
        bulk_out_ep.write_request_data(&rx_slots[0], &cnxn);
        bulk_out_ep.complete(clone_vmo_id_request(&rx_slots[0]), Ok(()), cnxn.len() as u64);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(r0_res.take_or_cancel(Ok(())), Ok(cnxn.to_vec()));

        let (w0_req, w0, _) = make_pending_write(&cnxn);
        handle.write_tx.send_blocking(w0_req).expect("send w0");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let tx_batch = match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch())) {
            std::task::Poll::Ready(b) => b,
            std::task::Poll::Pending => panic!("expected tx batch"),
        };
        bulk_in_ep.complete(clone_vmo_id_request(&tx_batch[0]), Ok(()), cnxn.len() as u64);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(w0.take_or_cancel(Ok(())), Ok(cnxn.len()));

        // Send an idle CNXN on bulk OUT and verify in-place event is recorded without exiting.
        let (r1, r1_res, _) = make_pending_read(128);
        handle.read_tx.send_blocking(r1).expect("send r1");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        bulk_out_ep.write_request_data(&rx_slots[1], &cnxn);
        bulk_out_ep.complete(clone_vmo_id_request(&rx_slots[1]), Ok(()), cnxn.len() as u64);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(r1_res.take_or_cancel(Ok(())), Ok(cnxn.to_vec()));

        // A stale WRTE queued before answering CNXN is dropped and increments dropped_stale_tx.
        let stale_wrte = make_adb_header(ADB_COMMAND_WRTE, 1, 0);
        let (stale_req, stale_res, _) = make_pending_write(&stale_wrte);
        handle.write_tx.send_blocking(stale_req).expect("send stale wrte");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(stale_res.take_or_cancel(Ok(())), Ok(stale_wrte.len()));
        assert_eq!(stats.ep2_dropped_stale_tx.load(Ordering::Relaxed), 1);

        // A second CNXN before the client answers triggers tx-busy reset and UNBIND.
        bulk_out_ep.write_request_data(&rx_slots[2], &cnxn);
        bulk_out_ep.complete(clone_vmo_id_request(&rx_slots[2]), Ok(()), cnxn.len() as u64);
        assert!(exec.run_until_stalled(&mut actor_fut).is_ready());

        let events = state.lock().event_names();
        assert!(events.contains(&EVENT_HOST_RECONNECTED_CNXN_IN_PLACE.to_string()));
        assert!(events.contains(&EVENT_HOST_RECONNECTED_CNXN_TX_BUSY.to_string()));
        assert!(events.contains(&"UNBIND".to_string()));
    }
}
