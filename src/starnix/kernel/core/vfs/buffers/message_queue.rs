// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::collections::VecDeque;

use super::message_types::{
    AncillaryData, Message, MessageData, OwnedMessageData, UnixControlData,
};
use crate::security;
use crate::vfs::buffers::{InputBuffer, OutputBuffer};
use crate::vfs::socket::SocketAddress;
use starnix_uapi::errors::Errno;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{error, uapi};

/// Controls whether `SO_PASSCRED` is enabled, which causes stream reads and peeks to break before
/// messages with differing credentials.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PasscredMode {
    #[default]
    Disabled,
    Enabled,
}

impl PasscredMode {
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

impl From<bool> for PasscredMode {
    fn from(enabled: bool) -> Self {
        if enabled { Self::Enabled } else { Self::Disabled }
    }
}

#[derive(Debug, Default, Clone)]
pub struct MessageReadInfo {
    pub bytes_read: usize,
    pub message_length: usize,
    pub address: Option<SocketAddress>,
    pub credentials: Option<uapi::ucred>,
    pub security_state: Option<security::SecurityContextToken>,
    pub ancillary_data: Vec<AncillaryData>,
}

impl MessageReadInfo {
    /// Appends `info` to self.
    pub fn append(&mut self, info: &mut MessageReadInfo) {
        self.bytes_read += info.bytes_read;
        self.message_length += info.message_length;
        if self.address.is_none() {
            self.address = info.address.take();
        }
        if self.credentials.is_none() {
            self.credentials = info.credentials.take();
        }
        if self.security_state.is_none() {
            self.security_state = info.security_state.take();
        }
        if self.ancillary_data.iter().any(AncillaryData::is_credentials) {
            info.ancillary_data.retain(|d| !d.is_credentials());
        }
        self.ancillary_data.append(&mut info.ancillary_data);
    }
}

/// A `MessageQueue` stores a FIFO sequence of messages.
#[derive(Debug)]
pub struct MessageQueue<D: MessageData = OwnedMessageData> {
    /// The messages stored in the message queue.
    ///
    /// Writes are added at the end of the queue. Reads consume from the front of the queue.
    messages: VecDeque<Message<D>>,

    /// The total number of bytes currently in the message queue.
    length: usize,

    /// The maximum number of bytes that can be stored inside this pipe.
    capacity: usize,
}

impl<D: MessageData> MessageQueue<D> {
    pub fn new(capacity: usize) -> Self {
        MessageQueue { messages: VecDeque::default(), length: 0, capacity }
    }

    /// Returns the number of bytes that can be written to the message queue before the buffer is
    /// full.
    pub fn available_capacity(&self) -> usize {
        self.capacity - self.length
    }

    /// Returns the total number of bytes this message queue can store, regardless of the current
    /// amount of data in the buffer.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn messages(&self) -> impl Iterator<Item = &Message<D>> {
        self.messages.iter()
    }

    /// Sets the capacity of the message queue to the provided number of bytes.
    ///
    /// Reurns an error if the requested capacity could not be set (e.g., if the requested capacity
    /// was less than the current number of bytes stored).
    pub fn set_capacity(&mut self, requested_capacity: usize) -> Result<(), Errno> {
        if requested_capacity < self.length {
            return error!(EBUSY);
        }
        self.capacity = requested_capacity;
        Ok(())
    }

    /// Returns true if the message queue is empty, or it only contains empty messages.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns whether at least one message (including zero-length messages) is queued.
    pub fn has_messages(&self) -> bool {
        !self.messages.is_empty()
    }

    /// Removes and returns all queued messages, resetting the queued byte length to zero.
    pub fn drain_all(&mut self) -> VecDeque<Message<D>> {
        self.length = 0;
        std::mem::take(&mut self.messages)
    }

    /// Returns the total length of all the messages in the message queue.
    pub fn len(&self) -> usize {
        self.length
    }

    fn update_address(message: &Message<D>, address: &mut Option<SocketAddress>) -> bool {
        if message.address.is_some() && *address != message.address {
            if address.is_some() {
                return false;
            }
            *address = message.address.clone();
        }
        true
    }

    fn update_creds(
        passcred: PasscredMode,
        message: &Message<D>,
        creds: &mut Option<uapi::ucred>,
    ) -> bool {
        if passcred.is_enabled() {
            let message_creds = message.credentials.unwrap_or_else(UnixControlData::unknown_ucred);
            if let Some(existing_creds) = *creds {
                if existing_creds != message_creds {
                    return false;
                }
            } else {
                *creds = Some(message_creds);
            }
        }
        true
    }

    /// Returns whether the next message in the queue (if any) can be coalesced into `info`.
    pub fn can_coalesce_with(&self, info: &MessageReadInfo, passcred: PasscredMode) -> bool {
        if info.bytes_read == 0 {
            return true;
        }
        if info.ancillary_data.iter().any(|d| !d.is_credentials()) {
            return false;
        }
        if passcred.is_enabled() != info.credentials.is_some() {
            return false;
        }
        let Some(message) = self.peek_message() else {
            return true;
        };
        let mut address = info.address.clone();
        let mut creds = info.credentials;
        Self::update_address(message, &mut address)
            && Self::update_creds(passcred, message, &mut creds)
    }

    /// Reads messages until there are no more messages, a message with ancillary data is
    /// encountered, or `data` are full.
    ///
    /// To read data from the queue without consuming the messages, see `peek_stream`.
    ///
    /// # Parameters
    /// - `data`: The `OutputBuffer` to write the data to.
    ///
    /// Returns the message information containing the number of bytes read, the address, and any
    /// ancillary data. Also returns a boolean indicating if any messages were read.
    pub fn read_stream(
        &mut self,
        data: &mut dyn OutputBuffer,
    ) -> Result<(MessageReadInfo, bool), Errno> {
        self.read_stream_with_passcred(data, PasscredMode::Disabled)
    }

    /// Reads messages from a stream until there are no more messages, a message with ancillary
    /// data is encountered, a message with differing credentials is encountered (when `passcred`
    /// is `PasscredMode::Enabled`), or `data` are full.
    ///
    /// # Parameters
    /// - `data`: The `OutputBuffer` to write the data to.
    /// - `passcred`: Whether `SO_PASSCRED` is enabled on the receiving socket.
    pub fn read_stream_with_passcred(
        &mut self,
        data: &mut dyn OutputBuffer,
        passcred: PasscredMode,
    ) -> Result<(MessageReadInfo, bool), Errno> {
        let mut total_bytes_read = 0;
        let mut address = None;
        let mut ancillary_data = vec![];
        let mut creds = None;

        let mut messages_read = 0;
        loop {
            let mut message = match self.read_message() {
                Some(m) => m,
                None => break,
            };
            if !Self::update_address(&message, &mut address)
                || !Self::update_creds(passcred, &message, &mut creds)
            {
                // We've already locked onto an address or credentials for this batch of messages,
                // but we have found a message that doesn't match. We put it back for now and
                // return the messages we have so far.
                self.write_front(message);
                break;
            }
            let bytes_read = match message.data.copy_to_user(data) {
                Ok(bytes_read) => bytes_read,
                Err(e) => {
                    self.write_front(message);
                    if total_bytes_read > 0 {
                        break;
                    }
                    return Err(e);
                }
            };
            messages_read += 1;
            total_bytes_read += bytes_read;

            if message.data.consume(bytes_read) {
                // If not all the message data could fit, return the ancillary data now,
                // and put the remaining data back with its address and credentials preserved.
                ancillary_data.append(&mut message.ancillary_data);
                self.write_front(message);
                break;
            }

            if !message.ancillary_data.is_empty() {
                ancillary_data.append(&mut message.ancillary_data);
                break;
            }

            if data.available() == 0 {
                break;
            }
        }

        Ok((
            MessageReadInfo {
                bytes_read: total_bytes_read,
                message_length: total_bytes_read,
                address,
                credentials: creds,
                security_state: None,
                ancillary_data,
            },
            messages_read > 0,
        ))
    }

    /// Peeks messages until there are no more messages, a message with ancillary data is
    /// encountered, a message with differing credentials is encountered (when `passcred` is
    /// `PasscredMode::Enabled`), or `data` are full.
    ///
    /// Unlike `read_stream`, this function does not remove the messages from the queue.
    ///
    /// Used to implement MSG_PEEK.
    ///
    /// # Parameters
    /// - `data`: The `OutputBuffer` to write the data to.
    /// - `passcred`: Whether `SO_PASSCRED` is enabled on the receiving socket.
    ///
    /// Returns the message information containing the number of bytes read, the address, and any
    /// ancillary data. Also returns a boolean indicating if any messages were read.
    pub fn peek_stream(
        &self,
        data: &mut dyn OutputBuffer,
        passcred: PasscredMode,
    ) -> Result<(MessageReadInfo, bool), Errno> {
        let mut total_bytes_read = 0;
        let mut address = None;
        let mut ancillary_data = vec![];
        let mut creds = None;

        let mut messages_peeked = 0;
        for (index, message) in self.messages.iter().enumerate() {
            if index > 0 && data.available() == 0 {
                break;
            }

            if !Self::update_address(message, &mut address)
                || !Self::update_creds(passcred, message, &mut creds)
            {
                break;
            }
            let bytes_read = match message.data.copy_to_user(data) {
                Ok(bytes_read) => bytes_read,
                Err(e) => {
                    if total_bytes_read > 0 {
                        break;
                    }
                    return Err(e);
                }
            };
            messages_peeked += 1;
            ancillary_data.extend(message.ancillary_data.iter().cloned());
            total_bytes_read += bytes_read;

            if bytes_read < message.len() || !message.ancillary_data.is_empty() {
                break;
            }
        }

        Ok((
            MessageReadInfo {
                bytes_read: total_bytes_read,
                message_length: total_bytes_read,
                address,
                credentials: creds,
                security_state: None,
                ancillary_data,
            },
            messages_peeked > 0,
        ))
    }

    pub fn read_datagram(
        &mut self,
        data: &mut dyn OutputBuffer,
    ) -> Result<(MessageReadInfo, bool), Errno> {
        if let Some(message) = self.read_message() {
            Ok((
                MessageReadInfo {
                    bytes_read: message.data.copy_to_user(data)?,
                    message_length: message.len(),
                    address: message.address,
                    credentials: message.credentials,
                    security_state: message.security_state,
                    ancillary_data: message.ancillary_data,
                },
                true,
            ))
        } else {
            Ok((MessageReadInfo::default(), false))
        }
    }

    pub fn peek_datagram(
        &mut self,
        data: &mut dyn OutputBuffer,
    ) -> Result<(MessageReadInfo, bool), Errno> {
        if let Some(message) = self.peek_message() {
            Ok((
                MessageReadInfo {
                    bytes_read: message.data.copy_to_user(data)?,
                    message_length: message.len(),
                    address: message.address.clone(),
                    credentials: message.credentials,
                    security_state: message.security_state,
                    ancillary_data: message.ancillary_data.clone(),
                },
                true,
            ))
        } else {
            Ok((MessageReadInfo::default(), false))
        }
    }

    /// Reads the next message in the buffer, if such a message exists.
    pub fn read_message(&mut self) -> Option<Message<D>> {
        self.messages.pop_front().map(|message| {
            self.length -= message.len();
            message
        })
    }

    pub fn peek_queue(&self) -> &VecDeque<Message<D>> {
        &self.messages
    }

    /// Peeks the next message in the buffer, if such a message exists.
    fn peek_message(&self) -> Option<&Message<D>> {
        self.messages.front()
    }

    /// Writes bytes from `data` into this stream queue after passing the message through `filter`.
    ///
    /// Returns `EAGAIN` if `data` is non-empty and the queue has no available capacity. If `data`
    /// is empty, discards `ancillary_data` without invoking `filter` or enqueuing a message and
    /// returns `Ok(0)`. If `filter` returns `None` or truncates the message to zero bytes, no
    /// message is enqueued.
    ///
    /// Returns the number of bytes consumed from `data`.
    pub fn write_stream_with_filter(
        &mut self,
        data: &mut dyn InputBuffer,
        address: Option<SocketAddress>,
        default_credentials: Option<uapi::ucred>,
        ancillary_data: &mut Vec<AncillaryData>,
        filter: impl FnOnce(Message<D>) -> Option<Message<D>>,
    ) -> Result<usize, Errno> {
        let available = data.available();
        if available == 0 {
            // Per `unix(7)`:
            // > "To pass file descriptors or credentials over a `SOCK_STREAM` socket, you must
            // > send or receive at least one byte of nonancillary data in the same `sendmsg(2)`
            // > or `recvmsg(2)` call."
            //
            // Zero-length stream writes must not enqueue empty messages, which would otherwise
            // bypass queue capacity accounting and cause stream reads to return 0 bytes (EOF).
            ancillary_data.clear();
            return Ok(0);
        }
        let actual = std::cmp::min(self.available_capacity(), available);
        if actual == 0 {
            return error!(EAGAIN);
        }
        let message_data = MessageData::copy_from_user(data, actual)?;
        let explicit_creds = ancillary_data.iter().rev().find_map(AncillaryData::credentials);
        let mut message_ancillary_data = std::mem::take(ancillary_data);
        message_ancillary_data.retain(|d| !d.is_credentials());
        if data.available() > 0 {
            if let Some(creds) = explicit_creds {
                ancillary_data.push(AncillaryData::Unix(UnixControlData::Credentials(creds)));
            }
        }
        let message = Message::new(
            message_data,
            address,
            explicit_creds.or(default_credentials),
            message_ancillary_data,
        );
        if let Some(message) = filter(message) {
            if message.len() > 0 {
                self.write_message(message);
            }
        }
        Ok(actual)
    }

    /// Writes the the contents of `InputBuffer` into this socket as
    /// single message. Will return EAGAIN if not enough capacity is available.
    ///
    /// # Parameters
    /// - `task`: The task to read memory from.
    /// - `data`: The `InputBuffer` to read the data from.
    ///
    /// Returns the number of bytes that were written to the socket.
    pub fn write_datagram(
        &mut self,
        data: &mut dyn InputBuffer,
        address: Option<SocketAddress>,
        default_credentials: Option<uapi::ucred>,
        ancillary_data: &mut Vec<AncillaryData>,
    ) -> Result<usize, Errno> {
        self.write_datagram_with_filter(data, address, default_credentials, ancillary_data, Some)
    }

    /// Writes the the contents of `InputBuffer` into this socket as
    /// single message. Will return EAGAIN if not enough capacity is available.
    ///
    /// # Parameters
    /// - `task`: The task to read memory from.
    /// - `data`: The `InputBuffer` to read the data from.
    /// - `filter`: A filter to run on the message before inserting it into the queue. If it
    ///             returns None, no message is enqueued.
    ///
    /// Returns the number of bytes that were written to the socket.
    pub fn write_datagram_with_filter(
        &mut self,
        data: &mut dyn InputBuffer,
        address: Option<SocketAddress>,
        default_credentials: Option<uapi::ucred>,
        ancillary_data: &mut Vec<AncillaryData>,
        filter: impl FnOnce(Message<D>) -> Option<Message<D>>,
    ) -> Result<usize, Errno> {
        let actual = data.available();
        if actual > self.capacity() {
            return error!(EMSGSIZE);
        }
        if actual > self.available_capacity() {
            return error!(EAGAIN);
        }
        let message_data = MessageData::copy_from_user(data, actual)?;
        let explicit_creds = ancillary_data.iter().rev().find_map(AncillaryData::credentials);
        let mut message_ancillary_data = std::mem::take(ancillary_data);
        message_ancillary_data.retain(|d| !d.is_credentials());
        let message = Message::new(
            message_data,
            address,
            explicit_creds.or(default_credentials),
            message_ancillary_data,
        );
        if let Some(message) = filter(message) {
            self.write_message(message);
        }
        Ok(actual)
    }

    /// Writes a message to the front of the message queue.
    pub fn write_front(&mut self, message: Message<D>) {
        self.length += message.len();
        debug_assert!(self.length <= self.capacity);
        self.messages.push_front(message);
    }

    /// Writes a message to the back of the message queue.
    pub fn write_message(&mut self, message: Message<D>) {
        self.length += message.len();
        debug_assert!(self.length <= self.capacity);
        self.messages.push_back(message);
    }

    pub fn query_events(&self) -> FdEvents {
        let mut events = FdEvents::empty();
        if self.available_capacity() > 0 {
            events |= FdEvents::POLLOUT;
        }
        if !self.is_empty() {
            events |= FdEvents::POLLIN;
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::buffers::{VecInputBuffer, VecOutputBuffer};

    /// Tests that a write followed by a read returns the written message.
    #[::fuchsia::test]
    fn test_read_write() {
        let mut message_queue = MessageQueue::new(usize::MAX);
        let bytes: Vec<u8> = vec![1, 2, 3];
        let message: Message = bytes.into();
        message_queue.write_message(message.clone());
        assert_eq!(message_queue.len(), 3);
        assert_eq!(message_queue.read_message(), Some(message));
        assert!(message_queue.is_empty());
    }

    /// Tests that ancillary data does not contribute to the message queue length.
    #[::fuchsia::test]
    fn test_control_len() {
        let mut message_queue: MessageQueue = MessageQueue::new(usize::MAX);
        let bytes: Vec<u8> = vec![1, 2, 3];
        let ancillary_data =
            vec![AncillaryData::Unix(UnixControlData::Security(bytes.clone().into()))];
        let message = Message::new(vec![].into(), None, None, ancillary_data);
        message_queue.write_message(message);
        assert_eq!(message_queue.len(), 0);
        message_queue.write_message(bytes.clone().into());
        assert_eq!(message_queue.len(), bytes.len());
    }

    /// Tests that multiple writes followed by multiple reads return the data in the correct order.
    #[::fuchsia::test]
    fn test_read_write_multiple() {
        let mut message_queue: MessageQueue = MessageQueue::new(usize::MAX);
        let first_bytes: Vec<u8> = vec![1, 2, 3];
        let second_bytes: Vec<u8> = vec![3, 4, 5];

        for message in [first_bytes.clone().into(), second_bytes.clone().into()] {
            message_queue.write_message(message);
        }

        assert_eq!(message_queue.len(), first_bytes.len() + second_bytes.len());
        assert_eq!(message_queue.read_message(), Some(first_bytes.into()));
        assert_eq!(message_queue.len(), second_bytes.len());
        assert_eq!(message_queue.read_message(), Some(second_bytes.into()));
        assert_eq!(message_queue.read_message(), None);
    }

    #[::fuchsia::test]
    fn test_can_coalesce_with_passcred_toggled() {
        let mut message_queue: MessageQueue = MessageQueue::new(usize::MAX);
        let creds = uapi::ucred { pid: 1, uid: 2, gid: 3 };
        message_queue.write_message(Message::new(vec![1, 2].into(), None, Some(creds), Vec::new()));

        let info_with_creds = MessageReadInfo {
            bytes_read: 2,
            message_length: 2,
            address: None,
            credentials: Some(creds),
            security_state: None,
            ancillary_data: Vec::new(),
        };
        assert!(message_queue.can_coalesce_with(&info_with_creds, PasscredMode::Enabled));
        assert!(!message_queue.can_coalesce_with(&info_with_creds, PasscredMode::Disabled));

        let info_without_creds = MessageReadInfo {
            bytes_read: 2,
            message_length: 2,
            address: None,
            credentials: None,
            security_state: None,
            ancillary_data: Vec::new(),
        };
        assert!(message_queue.can_coalesce_with(&info_without_creds, PasscredMode::Disabled));
        assert!(!message_queue.can_coalesce_with(&info_without_creds, PasscredMode::Enabled));
    }

    #[::fuchsia::test]
    fn test_has_messages_and_drain_all() {
        let mut message_queue: MessageQueue = MessageQueue::new(usize::MAX);
        assert!(!message_queue.has_messages());
        assert!(message_queue.is_empty());

        // A zero-length message is still tracked by `has_messages()`.
        message_queue.write_message(Message::new(vec![].into(), None, None, Vec::new()));
        assert!(message_queue.has_messages());
        assert!(message_queue.is_empty());
        assert_eq!(message_queue.len(), 0);

        message_queue.write_message(vec![1, 2, 3].into());
        assert!(message_queue.has_messages());
        assert_eq!(message_queue.len(), 3);

        let drained = message_queue.drain_all();
        assert_eq!(drained.len(), 2);
        assert!(!message_queue.has_messages());
        assert!(message_queue.is_empty());
        assert_eq!(message_queue.len(), 0);
    }

    #[::fuchsia::test]
    fn test_write_stream_zero_length_discards_ancillary_and_metadata() {
        let mut message_queue: MessageQueue = MessageQueue::new(4);
        let creds = uapi::ucred { pid: 1, uid: 2, gid: 3 };
        let address = Some(SocketAddress::Unix(b"\0sender".into()));

        // Zero-length stream writes discard ancillary data, credentials, and address without
        // invoking the filter or enqueuing an empty message.
        let mut empty_input = VecInputBuffer::new(b"");
        let mut ancillary = vec![
            AncillaryData::Unix(UnixControlData::Security(b"label".into())),
            AncillaryData::Unix(UnixControlData::Credentials(creds)),
        ];
        let mut filter_called = false;
        let written = message_queue
            .write_stream_with_filter(
                &mut empty_input,
                address.clone(),
                Some(creds),
                &mut ancillary,
                |message| {
                    filter_called = true;
                    Some(message)
                },
            )
            .expect("zero-length stream write");
        assert_eq!(written, 0);
        assert!(!filter_called);
        assert!(ancillary.is_empty());
        assert!(!message_queue.has_messages());
        assert!(message_queue.is_empty());

        // A filter truncating a non-empty stream message to zero bytes must not enqueue an empty
        // message either.
        let mut truncated_input = VecInputBuffer::new(b"xyz");
        let mut truncated_ancillary =
            vec![AncillaryData::Unix(UnixControlData::Security(b"label".into()))];
        let written = message_queue
            .write_stream_with_filter(
                &mut truncated_input,
                address.clone(),
                Some(creds),
                &mut truncated_ancillary,
                |mut message| {
                    message.truncate(0);
                    Some(message)
                },
            )
            .expect("filtered stream write");
        assert_eq!(written, 3);
        assert!(truncated_ancillary.is_empty());
        assert!(!message_queue.has_messages());

        // When the queue is full, zero-length stream writes still succeed and discard ancillary
        // data without growing the queue, while non-empty writes return `EAGAIN` and preserve
        // ancillary data for retry.
        let mut full_input = VecInputBuffer::new(b"abcd");
        assert_eq!(
            message_queue
                .write_stream_with_filter(&mut full_input, None, None, &mut Vec::new(), Some)
                .expect("fill"),
            4
        );
        assert_eq!(message_queue.available_capacity(), 0);
        assert_eq!(message_queue.peek_queue().len(), 1);

        let mut empty_input = VecInputBuffer::new(b"");
        let mut full_zero_ancillary =
            vec![AncillaryData::Unix(UnixControlData::Security(b"drop".into()))];
        assert_eq!(
            message_queue
                .write_stream_with_filter(
                    &mut empty_input,
                    address.clone(),
                    None,
                    &mut full_zero_ancillary,
                    Some,
                )
                .expect("zero-length write on full queue"),
            0
        );
        assert!(full_zero_ancillary.is_empty());
        assert_eq!(message_queue.peek_queue().len(), 1);

        let mut blocked_input = VecInputBuffer::new(b"e");
        let mut blocked_ancillary =
            vec![AncillaryData::Unix(UnixControlData::Security(b"keep".into()))];
        assert_eq!(
            message_queue.write_stream_with_filter(
                &mut blocked_input,
                address,
                None,
                &mut blocked_ancillary,
                Some,
            ),
            error!(EAGAIN)
        );
        assert_eq!(blocked_ancillary.len(), 1);
    }

    #[::fuchsia::test]
    fn test_read_stream_partial_consumes_preserve_data_and_buffer() {
        let mut message_queue: MessageQueue = MessageQueue::new(usize::MAX);
        let payload: Vec<u8> = (0..(64 * 1024)).map(|i| (i % 251) as u8).collect();
        let expected = payload.clone();
        let base_ptr = payload.as_ptr();
        message_queue.write_message(payload.into());
        assert_eq!(message_queue.len(), expected.len());

        // Read a 24-byte header slice first.
        let mut header_out = VecOutputBuffer::new(24);
        let (info, read) = message_queue.read_stream(&mut header_out).expect("read header");
        assert!(read);
        assert_eq!(info.bytes_read, 24);
        assert_eq!(header_out.data(), &expected[..24]);
        assert_eq!(message_queue.len(), expected.len() - 24);

        // Verify the remaining message in the queue points into the original buffer at offset 24
        // and that `peek_stream` observes the unconsumed slice.
        let front_ptr = message_queue.peek_queue().front().unwrap().data.ptr().unwrap();
        assert_eq!(front_ptr, base_ptr.wrapping_add(24));

        let mut peek_out = VecOutputBuffer::new(16);
        let (peek_info, peeked) =
            message_queue.peek_stream(&mut peek_out, PasscredMode::Disabled).expect("peek stream");
        assert!(peeked);
        assert_eq!(peek_info.bytes_read, 16);
        assert_eq!(peek_out.data(), &expected[24..40]);

        // Drain the rest in 4 KiB slices and verify exact byte contents and ordering.
        let mut offset = 24;
        while offset < expected.len() {
            let chunk_len = std::cmp::min(4096, expected.len() - offset);
            let mut chunk_out = VecOutputBuffer::new(chunk_len);
            let (info, read) = message_queue.read_stream(&mut chunk_out).expect("read chunk");
            assert!(read);
            assert_eq!(info.bytes_read, chunk_len);
            assert_eq!(chunk_out.data(), &expected[offset..offset + chunk_len]);
            offset += chunk_len;
            assert_eq!(message_queue.len(), expected.len() - offset);
        }
        assert!(message_queue.is_empty());
    }

    #[::fuchsia::test]
    fn test_read_stream_partial_consumes_preserve_metadata_and_ancillary() {
        let mut message_queue: MessageQueue = MessageQueue::new(usize::MAX);
        let creds_a = uapi::ucred { pid: 10, uid: 20, gid: 30 };
        let creds_b = uapi::ucred { pid: 11, uid: 21, gid: 31 };
        let addr_a = SocketAddress::Unix(b"addr_a".as_slice().into());
        let addr_b = SocketAddress::Unix(b"addr_b".as_slice().into());
        let ancillary = vec![AncillaryData::Unix(UnixControlData::Security(b"sec".into()))];

        message_queue.write_message(Message::new(
            b"abcdef".to_vec().into(),
            Some(addr_a.clone()),
            Some(creds_a),
            ancillary.clone(),
        ));
        message_queue.write_message(Message::new(
            b"ghij".to_vec().into(),
            Some(addr_b.clone()),
            Some(creds_b),
            Vec::new(),
        ));

        // First partial read delivers ancillary data once along with address and credentials.
        let mut out1 = VecOutputBuffer::new(2);
        let (info1, read1) = message_queue
            .read_stream_with_passcred(&mut out1, PasscredMode::Enabled)
            .expect("first partial read");
        assert!(read1);
        assert_eq!(out1.data(), b"ab");
        assert_eq!(info1.address, Some(addr_a.clone()));
        assert_eq!(info1.credentials, Some(creds_a));
        assert_eq!(info1.ancillary_data, ancillary);

        // Peeking the remaining tail sees no duplicated ancillary data and preserves metadata.
        let mut peek_out = VecOutputBuffer::new(10);
        let (peek_info, peeked) =
            message_queue.peek_stream(&mut peek_out, PasscredMode::Enabled).expect("peek tail");
        assert!(peeked);
        assert_eq!(peek_out.data(), b"cdef");
        assert_eq!(peek_info.address, Some(addr_a.clone()));
        assert_eq!(peek_info.credentials, Some(creds_a));
        assert!(peek_info.ancillary_data.is_empty());

        // Reading more than the first message's remaining bytes stops at the credential boundary.
        let mut out2 = VecOutputBuffer::new(10);
        let (info2, read2) = message_queue
            .read_stream_with_passcred(&mut out2, PasscredMode::Enabled)
            .expect("second read");
        assert!(read2);
        assert_eq!(out2.data(), b"cdef");
        assert_eq!(info2.address, Some(addr_a));
        assert_eq!(info2.credentials, Some(creds_a));
        assert!(info2.ancillary_data.is_empty());

        // Next read returns the second message with its own address and credentials.
        let mut out3 = VecOutputBuffer::new(10);
        let (info3, read3) = message_queue
            .read_stream_with_passcred(&mut out3, PasscredMode::Enabled)
            .expect("third read");
        assert!(read3);
        assert_eq!(out3.data(), b"ghij");
        assert_eq!(info3.address, Some(addr_b));
        assert_eq!(info3.credentials, Some(creds_b));
        assert!(info3.ancillary_data.is_empty());
        assert!(message_queue.is_empty());
    }
}
