// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::reply::Reply;
use futures::task::{Context, Poll};
use futures::{AsyncRead, AsyncWrite};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

#[derive(Debug)]
pub struct TestTransport {
    replies: VecDeque<Reply>,
}

impl AsyncRead for TestTransport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Some(r) = self.replies.pop_front() {
            let reply = Vec::<u8>::from(r);
            buf[..reply.len()].copy_from_slice(&reply);
            Poll::Ready(Ok(reply.len()))
        } else {
            Poll::Ready(Ok(0))
        }
    }
}

impl AsyncWrite for TestTransport {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        unimplemented!();
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        unimplemented!();
    }
}

impl TestTransport {
    pub fn new() -> Self {
        TestTransport { replies: VecDeque::new() }
    }

    pub fn push(&mut self, reply: Reply) {
        self.replies.push_back(reply);
    }
}

impl Extend<Reply> for TestTransport {
    fn extend<T: IntoIterator<Item = Reply>>(&mut self, iter: T) {
        self.replies.extend(iter)
    }
}

/// Test transport that optionally delays its first reply, yields scripted replies in order,
/// and then returns `Poll::Pending` indefinitely to simulate a stalled peer.
#[derive(Debug)]
pub struct ScriptedPendingTransport {
    first_reply_delay: Option<Duration>,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    replies: VecDeque<Reply>,
}

impl ScriptedPendingTransport {
    pub fn new(
        first_reply_delay: Option<Duration>,
        replies: impl IntoIterator<Item = Reply>,
    ) -> Self {
        Self { first_reply_delay, sleep: None, replies: replies.into_iter().collect() }
    }
}

impl AsyncRead for ScriptedPendingTransport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Some(delay) = self.first_reply_delay {
            let sleep = self.sleep.get_or_insert_with(|| Box::pin(tokio::time::sleep(delay)));
            match sleep.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(()) => {
                    self.first_reply_delay = None;
                    self.sleep = None;
                }
            }
        }
        if let Some(reply) = self.replies.pop_front() {
            let bytes = Vec::<u8>::from(reply);
            buf[..bytes.len()].copy_from_slice(&bytes);
            Poll::Ready(Ok(bytes.len()))
        } else {
            Poll::Pending
        }
    }
}

impl AsyncWrite for ScriptedPendingTransport {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
