// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use netlink_packet_core::{NetlinkHeader, NetlinkMessage, NetlinkPayload};
use netlink_packet_generic::message::EmptyDeserializeOptions;
use netlink_packet_generic::{GenlFamily, GenlHeader, GenlMessage};
use netlink_packet_utils::nla::NlasIterator;
use netlink_packet_utils::{DecodeError, Emitable, Parseable, ParseableParametrized};

pub mod nlas;

pub use nlas::HwsimAttrs;

/// Arbitrary non-reserved Generic Netlink family ID used when encoding packets.
/// Over the virtio-hwsim transport there is no kernel `nlctrl` resolver; Linux's
/// virtio RX path (`hwsim_virtio_handle_cmd`) ignores `nlmsg_type` and `wmediumd`
/// sends `0` when unbound to host netlink.
pub const HWSIM_GENL_FAMILY_ID: u16 = 42;

// mac80211_hwsim Generic Netlink commands (Linux mac80211_hwsim.h / wmediumd.h).
const HWSIM_CMD_UNSPEC: u8 = 0;
const HWSIM_CMD_FRAME: u8 = 2;
const HWSIM_CMD_TX_INFO_FRAME: u8 = 3;
const HWSIM_CMD_ADD_MAC_ADDR: u8 = 7;
const HWSIM_CMD_DEL_MAC_ADDR: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwsimCmd {
    Unspec,
    Frame,
    TxInfoFrame,
    AddMacAddr,
    DelMacAddr,
    Unknown(u8),
}

impl From<HwsimCmd> for u8 {
    fn from(cmd: HwsimCmd) -> u8 {
        match cmd {
            HwsimCmd::Unspec => HWSIM_CMD_UNSPEC,
            HwsimCmd::Frame => HWSIM_CMD_FRAME,
            HwsimCmd::TxInfoFrame => HWSIM_CMD_TX_INFO_FRAME,
            HwsimCmd::AddMacAddr => HWSIM_CMD_ADD_MAC_ADDR,
            HwsimCmd::DelMacAddr => HWSIM_CMD_DEL_MAC_ADDR,
            HwsimCmd::Unknown(cmd) => cmd,
        }
    }
}

impl From<u8> for HwsimCmd {
    fn from(value: u8) -> Self {
        match value {
            HWSIM_CMD_UNSPEC => HwsimCmd::Unspec,
            HWSIM_CMD_FRAME => HwsimCmd::Frame,
            HWSIM_CMD_TX_INFO_FRAME => HwsimCmd::TxInfoFrame,
            HWSIM_CMD_ADD_MAC_ADDR => HwsimCmd::AddMacAddr,
            HWSIM_CMD_DEL_MAC_ADDR => HwsimCmd::DelMacAddr,
            cmd => HwsimCmd::Unknown(cmd),
        }
    }
}

/// Payload of the Generic Netlink `MAC80211_HWSIM` family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwsimPayload {
    pub cmd: HwsimCmd,
    pub nlas: Vec<HwsimAttrs>,
}

impl GenlFamily for HwsimPayload {
    fn family_name() -> &'static str {
        "MAC80211_HWSIM"
    }

    fn family_id(&self) -> u16 {
        HWSIM_GENL_FAMILY_ID
    }

    fn command(&self) -> u8 {
        self.cmd.into()
    }

    fn version(&self) -> u8 {
        1
    }
}

impl Emitable for HwsimPayload {
    fn emit(&self, buffer: &mut [u8]) {
        self.nlas.as_slice().emit(buffer)
    }

    fn buffer_len(&self) -> usize {
        self.nlas.as_slice().buffer_len()
    }
}

impl ParseableParametrized<[u8], GenlHeader> for HwsimPayload {
    type Error = DecodeError;

    fn parse_with_param(buf: &[u8], header: GenlHeader) -> Result<Self, DecodeError> {
        Ok(Self { cmd: header.cmd.into(), nlas: parse_hwsim_nlas(buf)? })
    }
}

fn parse_hwsim_nlas(buf: &[u8]) -> Result<Vec<HwsimAttrs>, DecodeError> {
    NlasIterator::new(buf).map(|nla| HwsimAttrs::parse(&nla.map_err(DecodeError::Nla)?)).collect()
}

/// Encodes a `MAC80211_HWSIM` Generic Netlink message into a complete Netlink packet buffer.
pub fn encode_hwsim_message(cmd: HwsimCmd, nlas: Vec<HwsimAttrs>) -> Vec<u8> {
    let genl_msg = GenlMessage::from_payload(HwsimPayload { cmd, nlas });
    let mut netlink_msg =
        NetlinkMessage::new(NetlinkHeader::default(), NetlinkPayload::from(genl_msg));
    netlink_msg.finalize();

    let mut buf = vec![0u8; netlink_msg.buffer_len()];
    netlink_msg.serialize(&mut buf);
    buf
}

/// Decodes a complete Netlink packet buffer into its `MAC80211_HWSIM` payload.
pub fn decode_hwsim_message(buf: &[u8]) -> Result<HwsimPayload, DecodeError> {
    let msg: NetlinkMessage<GenlMessage<HwsimPayload>> =
        NetlinkMessage::deserialize(buf, EmptyDeserializeOptions)?;
    match msg.payload {
        NetlinkPayload::InnerMessage(genl_msg) => Ok(genl_msg.payload),
        _ => Err(DecodeError::from(format!(
            "unexpected non-hwsim netlink message type: {}",
            msg.header.message_type
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ieee80211::{BROADCAST_ADDR, MacAddr};
    use netlink_packet_core::{NETLINK_HEADER_LEN, NetlinkBuffer};

    #[fuchsia::test]
    fn test_frame_roundtrip_and_family_id() {
        // Minimal 802.11 Probe Request (FC = 0x0040 in little-endian: [0x40, 0x00]).
        let probe_req = vec![
            0x40, 0x00, // Frame Control: Probe Request
            0x00, 0x00, // Duration
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // DA: broadcast
            0x02, 0x15, 0xb2, 0x00, 0x00, 0x00, // SA
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // BSSID: wildcard
            0x00, 0x00, // Sequence Control
            0x00, 0x00, // Wildcard SSID IE (Tag 0, Len 0)
        ];
        let nlas = vec![
            HwsimAttrs::AddrReceiver(BROADCAST_ADDR),
            HwsimAttrs::AddrTransmitter(MacAddr::from([0x02, 0x15, 0xb2, 0x00, 0x00, 0x00])),
            HwsimAttrs::Flags(0x01),
            HwsimAttrs::RxRate(7),
            HwsimAttrs::Signal(-67),
            HwsimAttrs::Cookie(0xdead_beef_1234_5678),
            HwsimAttrs::Freq(5180),
            HwsimAttrs::Frame(probe_req),
        ];

        let buf = encode_hwsim_message(HwsimCmd::Frame, nlas.clone());
        let header = NetlinkBuffer::new(&buf).expect("encoded buffer must be a valid netlink msg");
        assert_eq!(header.message_type(), HWSIM_GENL_FAMILY_ID);
        assert_eq!(header.length() as usize, buf.len());

        let decoded = decode_hwsim_message(&buf).expect("failed to decode frame message");
        assert_eq!(decoded, HwsimPayload { cmd: HwsimCmd::Frame, nlas });
    }

    #[fuchsia::test]
    fn test_tx_info_frame_and_mac_addr_commands_roundtrip() {
        let tx_info_nlas = vec![
            HwsimAttrs::AddrTransmitter(MacAddr::from([0x02, 0x15, 0xb2, 0x00, 0x00, 0x00])),
            HwsimAttrs::Flags(0x04),
            HwsimAttrs::Signal(-95),
            HwsimAttrs::TxInfo(vec![0, 1, 0xff, 0]),
            HwsimAttrs::Cookie(42),
        ];
        let tx_info_buf = encode_hwsim_message(HwsimCmd::TxInfoFrame, tx_info_nlas.clone());
        assert_eq!(
            decode_hwsim_message(&tx_info_buf).expect("failed to decode TxInfoFrame"),
            HwsimPayload { cmd: HwsimCmd::TxInfoFrame, nlas: tx_info_nlas }
        );

        let mac_nlas = vec![
            HwsimAttrs::AddrTransmitter(MacAddr::from([0x02, 0x15, 0xb2, 0x00, 0x00, 0x00])),
            HwsimAttrs::AddrReceiver(MacAddr::from([0x02, 0x15, 0xb2, 0x00, 0x00, 0x01])),
        ];
        for cmd in [HwsimCmd::AddMacAddr, HwsimCmd::DelMacAddr] {
            let buf = encode_hwsim_message(cmd, mac_nlas.clone());
            assert_eq!(
                decode_hwsim_message(&buf).expect("failed to decode MAC addr command"),
                HwsimPayload { cmd, nlas: mac_nlas.clone() }
            );
        }

        let unspec_buf = encode_hwsim_message(HwsimCmd::Unspec, vec![]);
        assert_eq!(
            decode_hwsim_message(&unspec_buf).expect("failed to decode Unspec"),
            HwsimPayload { cmd: HwsimCmd::Unspec, nlas: vec![] }
        );
    }

    #[fuchsia::test]
    fn test_unknown_command_and_attribute_and_zero_family_id() {
        let nlas =
            vec![HwsimAttrs::Freq(2462), HwsimAttrs::Unknown(99, vec![0xde, 0xad, 0xbe, 0xef])];
        let mut buf = encode_hwsim_message(HwsimCmd::Unknown(77), nlas.clone());

        let decoded = decode_hwsim_message(&buf).expect("unknown cmd/attr should decode cleanly");
        assert_eq!(decoded, HwsimPayload { cmd: HwsimCmd::Unknown(77), nlas: nlas.clone() });

        // wmediumd in vhost-user mode without a host netlink socket sends nlmsg_type == 0.
        NetlinkBuffer::new_unchecked(buf.as_mut_slice()).set_message_type(0);
        let decoded_zero_type =
            decode_hwsim_message(&buf).expect("zero nlmsg_type from wmediumd should decode");
        assert_eq!(decoded_zero_type, HwsimPayload { cmd: HwsimCmd::Unknown(77), nlas });
    }

    #[fuchsia::test]
    fn test_decode_malformed_and_truncated_packets() {
        // Empty buffer and truncated netlink header.
        assert!(decode_hwsim_message(&[]).is_err());
        assert!(decode_hwsim_message(&[0u8; NETLINK_HEADER_LEN - 1]).is_err());

        // Truncated payload (netlink header length exceeds actual buffer length).
        let valid_buf = encode_hwsim_message(HwsimCmd::Frame, vec![HwsimAttrs::Signal(-50)]);
        assert!(decode_hwsim_message(&valid_buf[..valid_buf.len() - 4]).is_err());

        // Valid netlink header with no generic netlink header payload.
        let mut header_only = vec![0u8; NETLINK_HEADER_LEN];
        {
            let mut pkt = NetlinkBuffer::new_unchecked(header_only.as_mut_slice());
            pkt.set_length(NETLINK_HEADER_LEN as u32);
            pkt.set_message_type(HWSIM_GENL_FAMILY_ID);
        }
        assert!(decode_hwsim_message(&header_only).is_err());

        // Non-generic Netlink control message (NLMSG_NOOP).
        let mut noop_msg = NetlinkMessage::<GenlMessage<HwsimPayload>>::new(
            NetlinkHeader::default(),
            NetlinkPayload::Noop,
        );
        noop_msg.finalize();
        let mut noop_buf = vec![0u8; noop_msg.buffer_len()];
        noop_msg.serialize(&mut noop_buf);
        assert!(decode_hwsim_message(&noop_buf).is_err());

        // Invalid NLA payload length for fixed-size attributes (Signal expects 4B, MAC expects 6B).
        let bad_signal = encode_hwsim_message(
            HwsimCmd::Frame,
            vec![HwsimAttrs::Unknown(nlas::HWSIM_ATTR_SIGNAL, vec![0x01, 0x02])],
        );
        assert!(decode_hwsim_message(&bad_signal).is_err());

        let bad_mac = encode_hwsim_message(
            HwsimCmd::Frame,
            vec![HwsimAttrs::Unknown(nlas::HWSIM_ATTR_ADDR_RECEIVER, vec![0xaa, 0xbb, 0xcc])],
        );
        assert!(decode_hwsim_message(&bad_mac).is_err());

        // Malformed NLA header claiming length < NLA_HEADER_SIZE (4).
        let mut bad_nla_len = encode_hwsim_message(HwsimCmd::Frame, vec![]);
        bad_nla_len.extend_from_slice(&[0x02, 0x00, 0x03, 0x00]);
        let total_len = bad_nla_len.len() as u32;
        NetlinkBuffer::new_unchecked(bad_nla_len.as_mut_slice()).set_length(total_len);
        assert!(decode_hwsim_message(&bad_nla_len).is_err());
    }
}
