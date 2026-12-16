// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::handle::HandleRef;
#[cfg(not(target_os = "fuchsia"))]
use crate::handle::ObjectType;
use anyhow::{Error, bail};
use fidl_fuchsia_overnet_protocol::{ChannelRights, EventPairRights, SocketRights, SocketType};

#[cfg(not(target_os = "fuchsia"))]
use crate::handle::EmulatedHandleRef;

#[cfg(target_os = "fuchsia")]
pub(crate) type HandleKey = crate::handle::Koid;

#[cfg(not(target_os = "fuchsia"))]
pub(crate) type HandleKey = u64;

/// When sending a datagram on a channel, contains information needed to establish streams
/// for any handles being sent.
#[derive(Copy, Clone, Debug)]
pub(crate) enum HandleType {
    /// A handle of type channel is being sent.
    Channel(ChannelRights),
    Socket(SocketType, SocketRights),
    EventPair,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct HandleInfo {
    pub(crate) handle_type: HandleType,
    pub(crate) this_handle_key: HandleKey,
    pub(crate) pair_handle_key: HandleKey,
}

#[cfg(not(target_os = "fuchsia"))]
pub(crate) fn handle_info(hdl: HandleRef<'_>) -> Result<HandleInfo, Error> {
    let handle_type = match hdl.object_type() {
        ObjectType::CHANNEL => HandleType::Channel(ChannelRights::READ | ChannelRights::WRITE),
        ObjectType::SOCKET => {
            HandleType::Socket(SocketType::Stream, SocketRights::READ | SocketRights::WRITE)
        }
        ObjectType::EVENTPAIR => HandleType::EventPair,
        _ => bail!("Unsupported handle type"),
    };
    let (this_handle_key, pair_handle_key) = hdl.koid_pair();
    Ok(HandleInfo { handle_type, this_handle_key, pair_handle_key })
}

#[cfg(target_os = "fuchsia")]
pub(crate) fn handle_info(handle: HandleRef<'_>) -> Result<HandleInfo, Error> {
    let basic_info = handle.basic_info()?;

    let handle_type = match basic_info.object_type {
        crate::handle::ObjectType::CHANNEL => {
            let mut rights = ChannelRights::empty();
            rights
                .set(ChannelRights::READ, basic_info.rights.contains(crate::handle::Rights::READ));
            rights.set(
                ChannelRights::WRITE,
                basic_info.rights.contains(crate::handle::Rights::WRITE),
            );
            HandleType::Channel(rights)
        }
        crate::handle::ObjectType::SOCKET => {
            let socket = handle.cast::<crate::handle::Socket>();
            let info = socket.info()?;
            let socket_type = match info.options {
                crate::handle::SocketOpts::STREAM => SocketType::Stream,
                crate::handle::SocketOpts::DATAGRAM => SocketType::Datagram,
                _ => bail!("Unhandled socket options"),
            };
            let mut rights = SocketRights::empty();
            rights.set(SocketRights::READ, basic_info.rights.contains(crate::handle::Rights::READ));
            rights
                .set(SocketRights::WRITE, basic_info.rights.contains(crate::handle::Rights::WRITE));
            HandleType::Socket(socket_type, rights)
        }
        crate::handle::ObjectType::EVENTPAIR => HandleType::EventPair,
        _ => bail!("Handle type not proxyable {:?}", handle.basic_info()?.object_type),
    };

    Ok(HandleInfo {
        handle_type,
        this_handle_key: basic_info.koid,
        pair_handle_key: basic_info.related_koid,
    })
}

pub(crate) trait WithRights {
    type Rights;
    fn with_rights(self, rights: Self::Rights) -> Result<Self, Error>
    where
        Self: Sized;
}

#[cfg(target_os = "fuchsia")]
impl WithRights for crate::handle::Channel {
    type Rights = ChannelRights;
    fn with_rights(self, rights: ChannelRights) -> Result<Self, Error> {
        let mut zx_rights = self.basic_info()?.rights;
        zx_rights.set(crate::handle::Rights::READ, rights.contains(ChannelRights::READ));
        zx_rights.set(crate::handle::Rights::WRITE, rights.contains(ChannelRights::WRITE));
        zx_rights.insert(crate::handle::Rights::TRANSFER);
        Ok(self.replace_handle(zx_rights)?)
    }
}

#[cfg(target_os = "fuchsia")]
impl WithRights for crate::handle::Socket {
    type Rights = SocketRights;
    fn with_rights(self, rights: SocketRights) -> Result<Self, Error> {
        let mut zx_rights = self.basic_info()?.rights;
        zx_rights.set(crate::handle::Rights::READ, rights.contains(SocketRights::READ));
        zx_rights.set(crate::handle::Rights::WRITE, rights.contains(SocketRights::WRITE));
        zx_rights.insert(crate::handle::Rights::TRANSFER);
        Ok(self.replace_handle(zx_rights)?)
    }
}

#[cfg(not(target_os = "fuchsia"))]
impl WithRights for crate::handle::Channel {
    type Rights = ChannelRights;
    fn with_rights(self, rights: ChannelRights) -> Result<Self, Error> {
        if rights != ChannelRights::READ | ChannelRights::WRITE {
            bail!("Restricted rights not supported on non-Fuchsia platforms");
        }
        Ok(self)
    }
}

#[cfg(not(target_os = "fuchsia"))]
impl WithRights for crate::handle::Socket {
    type Rights = SocketRights;
    fn with_rights(self, rights: SocketRights) -> Result<Self, Error> {
        if rights != SocketRights::READ | SocketRights::WRITE {
            bail!("Restricted rights not supported on non-Fuchsia platforms");
        }
        Ok(self)
    }
}

impl WithRights for crate::handle::EventPair {
    type Rights = EventPairRights;
    fn with_rights(self, rights: EventPairRights) -> Result<Self, Error> {
        if !rights.is_empty() {
            bail!("Non-empty rights ({:?}) not supported for event pair", rights);
        }
        Ok(self)
    }
}
