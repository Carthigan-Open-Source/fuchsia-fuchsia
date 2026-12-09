// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_bluetooth::types::Channel;
use fuchsia_sync::Mutex;

use futures::ready;
use futures::stream::{FusedStream, Stream, StreamExt};
use futures::task::{Context, Poll, Waker};
use log::{info, trace, warn};
use packet_encoding::{Decodable, Encodable};
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::task::Wake;

#[cfg(test)]
mod tests;
mod types;

use crate::{Error, Result};

use self::types::AV_REMOTE_PROFILE;

pub use self::types::{Header, MessageType, PacketType, TxLabel};

/// Peer connection to a remote device uses AVCTP protocol over an L2CAP socket. Used by the AVC
/// peer that encapsulates this peer connection and directly in AVRCP for non AV\C connections like
/// the browse channel.
#[derive(Debug)]
pub struct Peer {
    inner: Arc<PeerInner>,
}

#[derive(Debug)]
struct PeerInner {
    /// Channel to the remote device owned by this peer object.
    channel: Mutex<Channel>,

    channel_closed: AtomicBool,

    /// Shared waker registered on `channel` that wakes all waiting streams when data arrives.
    channel_waker: Waker,

    /// A map of transaction ids that have been sent but the response has not
    /// been received and/or processed yet.
    ///
    /// Waiters are added with `add_response_waiter` and get removed when they are
    /// polled or they are removed with `remove_response_interest`.
    response_waiters: Mutex<ResponseWaiters>,

    /// A queue of requests that have been received and are waiting to
    /// be responded to, along with the waker for the task that has
    /// taken the request receiver (if it exists)
    incoming_requests: Mutex<CommandQueue>,
}

/// A shared `Waker` that wakes all waiting streams on a `PeerInner` when channel data arrives.
/// Holds a `Weak` reference to avoid a reference cycle with `PeerInner::channel`.
struct ChannelWaker(Weak<PeerInner>);

impl Wake for ChannelWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(inner) = self.0.upgrade() {
            inner.wake_all();
        }
    }
}

impl Peer {
    /// Create a new peer object from a established L2CAP socket with the peer.
    pub fn new(channel: Channel) -> Self {
        Self { inner: PeerInner::new(channel) }
    }

    /// Returns a stream of incoming commands from a remote peer.
    /// Stream returns Command objects on success that can be used to send back responses.
    pub fn take_command_stream(&self) -> CommandStream {
        {
            let mut lock = self.inner.incoming_requests.lock();
            if let CommandListener::None = lock.listener {
                lock.listener = CommandListener::New;
            } else {
                panic!("Command stream has already been taken");
            }
        }

        CommandStream { inner: self.inner.clone(), terminated: false }
    }

    /// Send an outgoing command to the remote peer. Returns a CommandResponseStream to
    /// handle incoming response packets.
    pub fn send_command(&self, payload: &[u8]) -> Result<CommandResponseStream> {
        let id = self.inner.add_response_waiter()?;
        let avctp_header = Header::new(id, AV_REMOTE_PROFILE.clone(), MessageType::Command, false);
        if let Err(e) = self.inner.send_packet(&avctp_header, payload) {
            self.inner.remove_response_interest(avctp_header.label());
            return Err(e);
        }
        Ok(CommandResponseStream::new(avctp_header.label().clone(), self.inner.clone()))
    }
}

impl PeerInner {
    fn new(channel: Channel) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            channel: Mutex::new(channel),
            channel_closed: AtomicBool::new(false),
            channel_waker: Waker::from(Arc::new(ChannelWaker(weak.clone()))),
            response_waiters: Mutex::<ResponseWaiters>::default(),
            incoming_requests: Mutex::<CommandQueue>::default(),
        })
    }

    /// Add a response waiter, and return a id that can be used to send the
    /// transaction.  Responses then can be received using poll_recv_response
    fn add_response_waiter(&self) -> Result<TxLabel> {
        self.response_waiters.lock().try_add()
    }

    /// When a waiter isn't interested in the response anymore, we need to just
    /// throw it out.  This is called when the response future is dropped.
    fn remove_response_interest(&self, id: &TxLabel) {
        let _ = self.response_waiters.lock().remove(id);
    }

    /// Attempts to receive a new request by processing all packets on the socket.
    /// Resolves to an unprocessed request (header, body) if one was received.
    /// Resolves to an error if there was an error reading from the socket or if the peer
    /// disconnected.
    fn poll_recv_request(&self, cx: &mut Context<'_>) -> Poll<Result<Packet>> {
        // Register our waker before draining the channel so a concurrent channel wake cannot
        // miss this listener.
        {
            let mut lock = self.incoming_requests.lock();
            if let Some(request) = lock.queue.pop_front() {
                return Poll::Ready(Ok(request));
            }
            lock.listener = CommandListener::Some(cx.waker().clone());
        }

        let is_closed = self.recv_all()?;

        let mut lock = self.incoming_requests.lock();
        match lock.queue.pop_front() {
            Some(request) => Poll::Ready(Ok(request)),
            None if is_closed => Poll::Ready(Err(Error::PeerDisconnected)),
            None => Poll::Pending,
        }
    }

    /// Attempts to receive a response to a request by processing all packets on the socket.
    /// Resolves to the bytes in the response body if one was received.
    /// Resolves to an error if there was an error reading from the socket, if the peer
    /// disconnected, or if the |label| is not being waited on.
    fn poll_recv_response(&self, label: &TxLabel, cx: &mut Context<'_>) -> Poll<Result<Packet>> {
        // Register our waker before draining the channel so a concurrent channel wake cannot
        // miss this waiter.
        {
            let mut waiters = self.response_waiters.lock();
            // We expect() below because the label above came from an internally-created object,
            // so the waiters should always exist in the map.
            let waiter = waiters.get_mut(label).expect("Polled unregistered waiter");
            if waiter.has_response() {
                return Poll::Ready(Ok(waiter.pop_received()));
            }
            waiter.waker = Some(cx.waker().clone());
        }

        let is_closed = self.recv_all()?;

        let mut waiters = self.response_waiters.lock();
        let waiter = waiters.get_mut(label).expect("Polled unregistered waiter");
        if waiter.has_response() {
            Poll::Ready(Ok(waiter.pop_received()))
        } else if is_closed {
            Poll::Ready(Err(Error::PeerDisconnected))
        } else {
            Poll::Pending
        }
    }

    /// Poll for any packets on the socket
    /// Returns whether the channel was closed, or an Error::PeerRead or Error::PeerWrite
    /// if there was a problem communicating on the socket.
    fn recv_all(&self) -> Result<bool> {
        if self.channel_closed.load(Ordering::SeqCst) {
            return Ok(true);
        }
        let mut channel_cx = Context::from_waker(&self.channel_waker);
        loop {
            let mut buf = {
                let mut channel = self.channel.lock();
                match channel.poll_next_unpin(&mut channel_cx) {
                    Poll::Ready(Some(Ok(packet))) => packet,
                    Poll::Ready(Some(Err(zx::Status::PEER_CLOSED))) | Poll::Ready(None) => {
                        trace!("Peer closed");
                        self.channel_closed.store(true, Ordering::SeqCst);
                        // Release `channel` before waking other waiting streams so they observe
                        // EOF without holding locks across waker callbacks.
                        drop(channel);
                        self.wake_all();
                        return Ok(true);
                    }
                    Poll::Ready(Some(Err(e))) => return Err(Error::PeerRead(e)),
                    Poll::Pending => return Ok(false),
                }
            };

            trace!("received packet {:?}", buf);
            let packet_size = buf.len();
            // Detects General Reject condition and sends the response back.
            // On other headers with errors, sends BAD_HEADER to the peer
            // and attempts to continue.
            let avctp_header = match Header::decode(buf.as_slice()) {
                Err(_) => {
                    // Only possible error is OutOfRange
                    // Returned only when the packet is too small, can't make a meaningful reject.
                    info!("received unrejectable message");
                    continue;
                }
                Ok(x) => x,
            };

            // We only support AV remote targeted AVCTP messages on this socket.
            // Send a rejection AVCTP messages with invalid profile id bit set to true.
            if avctp_header.profile_id() != AV_REMOTE_PROFILE {
                info!("received packet not targeted at remote profile service class");
                let resp_avct = avctp_header.create_invalid_profile_id_response();
                self.send_packet(&resp_avct, &[])?;
                continue;
            }

            if packet_size == avctp_header.encoded_len() {
                // Only the avctp header was sent with no payload.
                info!("received incomplete packet");
                continue;
            }

            let body = buf.split_off(avctp_header.encoded_len());
            let packet = Packet { header: avctp_header, body };
            match packet.header().message_type() {
                MessageType::Command => self.handle_incoming_command(packet),
                MessageType::Response => self.handle_incoming_response(packet),
            }
        }
    }

    fn handle_incoming_command(&self, packet: Packet) {
        let waker = self.incoming_requests.lock().push(packet);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn handle_incoming_response(&self, packet: Packet) {
        let waker = {
            let mut waiters = self.response_waiters.lock();
            if let Some(waiter) = waiters.get_mut(packet.header().label()) {
                waiter.queue.push_back(packet);
                waiter.waker.take()
            } else {
                trace!("response for {:?} we did not send, dropping", packet.header().label());
                None
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Wakes all active response waiters and the command listener outside of any locks.
    fn wake_all(&self) {
        let mut wakers: Vec<Waker> = self.response_waiters.lock().wakers().collect();
        if let CommandListener::Some(ref waker) = self.incoming_requests.lock().listener {
            wakers.push(waker.clone());
        }
        for waker in wakers {
            waker.wake();
        }
    }

    pub fn send_packet(&self, resp_header: &Header, body: &[u8]) -> Result<()> {
        let mut rbuf = vec![0 as u8; resp_header.encoded_len()];
        resp_header.encode(&mut rbuf)?;
        if body.len() > 0 {
            rbuf.extend_from_slice(body);
        }
        let _ = self.channel.lock().write(rbuf.as_slice()).map_err(|x| Error::PeerWrite(x))?;
        Ok(())
    }
}

/// A stream of requests from the remote peer.
#[derive(Debug)]
pub struct CommandStream {
    inner: Arc<PeerInner>,
    terminated: bool,
}

impl Unpin for CommandStream {}

impl FusedStream for CommandStream {
    fn is_terminated(&self) -> bool {
        self.terminated
    }
}

impl Stream for CommandStream {
    type Item = Result<Command>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.terminated {
            return Poll::Ready(None);
        }

        match ready!(self.inner.poll_recv_request(cx)) {
            Ok(Packet { header, body, .. }) => Poll::Ready(Some(Ok(Command {
                peer: self.inner.clone(),
                avctp_header: header,
                body,
            }))),
            Err(e) if e == Error::PeerDisconnected => {
                self.terminated = true;
                Poll::Ready(None)
            }
            Err(e) => Poll::Ready(Some(Err(e))),
        }
    }
}

impl Drop for CommandStream {
    fn drop(&mut self) {
        self.inner.incoming_requests.lock().clear();
    }
}

pub struct Command {
    peer: Arc<PeerInner>,
    avctp_header: Header,
    body: Vec<u8>,
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Command")
            .field("avctp_header", &self.avctp_header)
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl Command {
    pub fn header(&self) -> &Header {
        &self.avctp_header
    }

    pub fn body(&self) -> &[u8] {
        &self.body[..]
    }

    pub fn send_response(&self, body: &[u8]) -> Result<()> {
        let response_header = self.avctp_header.create_response(PacketType::Single);
        self.peer.send_packet(&response_header, body)
    }
}

#[derive(Debug)]
pub struct Packet {
    header: Header,
    body: Vec<u8>,
}

impl Packet {
    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn body(&self) -> &[u8] {
        &self.body[..]
    }
}

#[derive(Debug, Default)]
struct CommandQueue {
    listener: CommandListener,
    queue: VecDeque<Packet>,
}

impl CommandQueue {
    /// Buffers an incoming command up to `TxLabel::NUM_LABELS` (the AVCTP maximum of 16
    /// outstanding transaction labels per channel; see AVCTP 1.4 Section 6.1.1 and AVRCP 1.6.2
    /// Section 5.5). Drops the newest incoming packet when full. Returns any registered waker to
    /// notify outside the lock.
    fn push(&mut self, packet: Packet) -> Option<Waker> {
        if self.queue.len() >= TxLabel::NUM_LABELS {
            trace!("incoming command queue full, dropping command");
            return None;
        }
        self.queue.push_back(packet);
        match &self.listener {
            CommandListener::Some(waker) => Some(waker.clone()),
            _ => None,
        }
    }

    fn clear(&mut self) {
        self.listener = CommandListener::None;
        self.queue.clear();
    }
}

#[derive(Debug)]
enum CommandListener {
    /// No one is listening.
    None,
    /// Someone wants to listen but hasn't polled.
    New,
    /// Someone is listening, and can be woken with the waker.
    Some(Waker),
}

impl Default for CommandListener {
    fn default() -> Self {
        CommandListener::None
    }
}

/// Tracks active outgoing AVCTP command response waiters indexed by their 4-bit `TxLabel`.
/// Labels are allocated round-robin via `next_label` to avoid immediately reusing recently freed
/// labels.
#[derive(Debug, Default)]
struct ResponseWaiters {
    slots: [Option<ResponseWaiter>; TxLabel::NUM_LABELS],
    next_label: usize,
}

impl ResponseWaiters {
    /// Allocates the next available transaction label round-robin to avoid
    /// immediately reusing a recently freed label.
    fn try_add(&mut self) -> Result<TxLabel> {
        for offset in 0..TxLabel::NUM_LABELS {
            let idx = (self.next_label + offset) % TxLabel::NUM_LABELS;
            if self.slots[idx].is_none() {
                self.slots[idx] = Some(ResponseWaiter::default());
                self.next_label = (idx + 1) % TxLabel::NUM_LABELS;
                return TxLabel::try_from(idx as u8);
            }
        }
        warn!("Transaction IDs are exhausted");
        Err(Error::OutOfTransactionLabels)
    }

    fn get_mut(&mut self, label: &TxLabel) -> Option<&mut ResponseWaiter> {
        self.slots[usize::from(label)].as_mut()
    }

    fn remove(&mut self, label: &TxLabel) -> Option<ResponseWaiter> {
        self.slots[usize::from(label)].take()
    }

    fn wakers(&self) -> impl Iterator<Item = Waker> + '_ {
        self.slots.iter().flatten().filter_map(|w| w.waker.clone())
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = &ResponseWaiter> {
        self.slots.iter().flatten()
    }
}

#[derive(Debug, Default)]
struct ResponseWaiter {
    waker: Option<Waker>,
    queue: VecDeque<Packet>,
}

impl ResponseWaiter {
    /// Check if a message has been received.
    fn has_response(&self) -> bool {
        !self.queue.is_empty()
    }

    fn pop_received(&mut self) -> Packet {
        if !self.has_response() {
            panic!("expected received buf");
        }
        self.queue.pop_front().expect("response listener packet queue is unexpectedly empty")
    }
}

/// A stream wrapper that polls for the responses to a command we sent.
/// Removes the associated response waiter when dropped or explicitly
/// completed.
#[derive(Debug)]
pub struct CommandResponseStream {
    id: Option<TxLabel>,
    inner: Arc<PeerInner>,
    done: bool,
}

impl CommandResponseStream {
    fn new(id: TxLabel, inner: Arc<PeerInner>) -> CommandResponseStream {
        CommandResponseStream { id: Some(id), inner, done: false }
    }

    pub fn complete(&mut self) {
        if let Some(id) = &self.id {
            self.inner.remove_response_interest(id);
            self.id = None;
            self.done = true;
        }
    }
}

impl Unpin for CommandResponseStream {}

impl FusedStream for CommandResponseStream {
    fn is_terminated(&self) -> bool {
        self.done == true
    }
}

impl Stream for CommandResponseStream {
    type Item = Result<Packet>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if this.is_terminated() {
            return Poll::Ready(None);
        }
        let Some(id) = &this.id else {
            this.done = true;
            return Poll::Ready(None);
        };

        match ready!(this.inner.poll_recv_response(id, cx)) {
            Ok(packet) => {
                trace!("received response packet {:?}", packet);
                if packet.header().is_invalid_profile_id() {
                    Poll::Ready(Some(Err(Error::InvalidProfileId)))
                } else {
                    Poll::Ready(Some(Ok(packet)))
                }
            }
            Err(e) if e == Error::PeerDisconnected => {
                this.done = true;
                Poll::Ready(None)
            }
            Err(e) => Poll::Ready(Some(Err(e))),
        }
    }
}

impl Drop for CommandResponseStream {
    fn drop(&mut self) {
        self.complete();
    }
}
