// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use ieee80211::MacAddr;
use netlink_packet_utils::DecodeError;
use netlink_packet_utils::nla::{Nla, NlaBuffer};
use netlink_packet_utils::parsers::{parse_i32, parse_mac, parse_u32, parse_u64};
use netlink_packet_utils::traits::Parseable;

// mac80211_hwsim Generic Netlink attributes (Linux mac80211_hwsim.h / wmediumd.h).
pub const HWSIM_ATTR_ADDR_RECEIVER: u16 = 1;
pub const HWSIM_ATTR_ADDR_TRANSMITTER: u16 = 2;
pub const HWSIM_ATTR_FRAME: u16 = 3;
pub const HWSIM_ATTR_FLAGS: u16 = 4;
pub const HWSIM_ATTR_RX_RATE: u16 = 5;
pub const HWSIM_ATTR_SIGNAL: u16 = 6;
pub const HWSIM_ATTR_TX_INFO: u16 = 7;
pub const HWSIM_ATTR_COOKIE: u16 = 8;
pub const HWSIM_ATTR_FREQ: u16 = 19;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HwsimAttrs {
    AddrReceiver(MacAddr),
    AddrTransmitter(MacAddr),
    Frame(Vec<u8>),
    Flags(u32),
    RxRate(u32),
    Signal(i32),
    TxInfo(Vec<u8>),
    Cookie(u64),
    Freq(u32),
    Unknown(u16, Vec<u8>),
}

impl Nla for HwsimAttrs {
    fn value_len(&self) -> usize {
        match self {
            Self::AddrReceiver(_) | Self::AddrTransmitter(_) => 6,
            Self::Frame(bytes) | Self::TxInfo(bytes) | Self::Unknown(_, bytes) => bytes.len(),
            Self::Flags(_) | Self::RxRate(_) | Self::Signal(_) | Self::Freq(_) => 4,
            Self::Cookie(_) => 8,
        }
    }

    fn kind(&self) -> u16 {
        match self {
            Self::AddrReceiver(_) => HWSIM_ATTR_ADDR_RECEIVER,
            Self::AddrTransmitter(_) => HWSIM_ATTR_ADDR_TRANSMITTER,
            Self::Frame(_) => HWSIM_ATTR_FRAME,
            Self::Flags(_) => HWSIM_ATTR_FLAGS,
            Self::RxRate(_) => HWSIM_ATTR_RX_RATE,
            Self::Signal(_) => HWSIM_ATTR_SIGNAL,
            Self::TxInfo(_) => HWSIM_ATTR_TX_INFO,
            Self::Cookie(_) => HWSIM_ATTR_COOKIE,
            Self::Freq(_) => HWSIM_ATTR_FREQ,
            Self::Unknown(kind, _) => *kind,
        }
    }

    fn emit_value(&self, buffer: &mut [u8]) {
        match self {
            Self::AddrReceiver(mac) | Self::AddrTransmitter(mac) => {
                buffer.copy_from_slice(mac.as_slice())
            }
            Self::Frame(bytes) | Self::TxInfo(bytes) | Self::Unknown(_, bytes) => {
                buffer.copy_from_slice(bytes)
            }
            Self::Flags(v) | Self::RxRate(v) | Self::Freq(v) => {
                buffer.copy_from_slice(&v.to_ne_bytes())
            }
            Self::Signal(sig) => buffer.copy_from_slice(&sig.to_ne_bytes()),
            Self::Cookie(cookie) => buffer.copy_from_slice(&cookie.to_ne_bytes()),
        }
    }
}

impl<'a, T: AsRef<[u8]> + ?Sized> Parseable<NlaBuffer<&'a T>> for HwsimAttrs {
    type Error = DecodeError;

    fn parse(buf: &NlaBuffer<&'a T>) -> Result<Self, Self::Error> {
        let payload = buf.value();
        Ok(match buf.kind() {
            HWSIM_ATTR_ADDR_RECEIVER => Self::AddrReceiver(parse_mac(payload)?.into()),
            HWSIM_ATTR_ADDR_TRANSMITTER => Self::AddrTransmitter(parse_mac(payload)?.into()),
            HWSIM_ATTR_FRAME => Self::Frame(payload.to_vec()),
            HWSIM_ATTR_FLAGS => Self::Flags(parse_u32(payload)?),
            HWSIM_ATTR_RX_RATE => Self::RxRate(parse_u32(payload)?),
            HWSIM_ATTR_SIGNAL => Self::Signal(parse_i32(payload)?),
            HWSIM_ATTR_TX_INFO => Self::TxInfo(payload.to_vec()),
            HWSIM_ATTR_COOKIE => Self::Cookie(parse_u64(payload)?),
            HWSIM_ATTR_FREQ => Self::Freq(parse_u32(payload)?),
            kind => Self::Unknown(kind, payload.to_vec()),
        })
    }
}
