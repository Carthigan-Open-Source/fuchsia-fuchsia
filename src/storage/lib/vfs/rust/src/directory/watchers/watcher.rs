// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A task that is run to process communication with an individual watcher.

use crate::directory::entry_container::DirectoryWatcher;
use crate::directory::watchers::event_producers::EventProducer;
use crate::execution_scope::ExecutionScope;

use flex_fuchsia_io as fio;
use futures::channel::mpsc::{self, UnboundedSender};
use futures::{FutureExt, select};
use static_assertions::const_assert_eq;

enum WatcherCommand {
    Send(Vec<u8>),
    Close,
}

const_assert_eq!(std::mem::size_of::<WatcherCommand>(), std::mem::size_of::<Vec<u8>>());

#[derive(Clone)]
pub struct Controller {
    mask: fio::WatchMask,
    messages: UnboundedSender<WatcherCommand>,
}

impl Controller {
    /// `done` is not guaranteed to be called if the task failed to start.  It should only happen
    /// in case the return value is an `Err`.  Unfortunately, there is no way to return the `done`
    /// object itself, as the [`futures::Spawn::spawn_obj`] does not return the ownership in case
    /// of a failure.
    pub(crate) fn new(
        scope: ExecutionScope,
        mask: fio::WatchMask,
        watcher: DirectoryWatcher,
        done: impl FnOnce() + Send + 'static,
    ) -> Controller {
        use futures::StreamExt as _;

        let (sender, mut receiver) = mpsc::unbounded::<WatcherCommand>();
        let done = CallOnDrop(Some(done));
        let task = async move {
            #[cfg(not(feature = "fdomain"))]
            let mut recv_msg = std::pin::pin!(
                fuchsia_async::OnSignals::new(
                    watcher.channel(),
                    fidl::Signals::CHANNEL_READABLE | fidl::Signals::CHANNEL_PEER_CLOSED,
                )
                .fuse()
            );
            #[cfg(feature = "fdomain")]
            let mut recv_msg = watcher.channel().recv_msg().fuse();
            loop {
                select! {
                    command = receiver.next() => match command {
                        Some(WatcherCommand::Send(message)) => {
                            #[cfg(not(feature = "fdomain"))]
                            let result = watcher.channel().write(&*message, &mut []);
                            #[cfg(feature = "fdomain")]
                            let result = watcher.channel().write(&*message, std::vec::Vec::new());
                            if result.is_err() {
                                break;
                            }
                        },
                        Some(WatcherCommand::Close) | None => break,
                    },
                    _ = recv_msg => {
                        // We do not expect any messages to be received over the watcher connection.
                        // Should we receive a message we will close the connection to indicate an
                        // error.  If any error occurs, we also close the connection.  And if the
                        // connection is closed, we just stop the command processing as well.
                        break;
                    },
                }
            }
            // The purpose of this line is to reference `done` within the async closure so the async
            // closure will take ownership of it. Doing `let done = done;` causes `done` to take up
            // twice the space in the generated Future.
            std::mem::drop(done);
        };

        scope.spawn(task);
        Controller { mask, messages: sender }
    }

    /// Sends a buffer to the connected watcher.  `mask` specifies the type of the event the buffer
    /// is for.  If the watcher mask does not include the event specified by the `mask` then the
    /// buffer is not sent and `buffer` is not even invoked.
    pub(crate) fn send_buffer(&self, mask: fio::WatchMask, buffer: impl FnOnce() -> Vec<u8>) {
        if !self.mask.intersects(mask) {
            return;
        }

        if self.messages.unbounded_send(WatcherCommand::Send(buffer())).is_ok() {
            return;
        }

        // An error to send indicates the execution task has been disconnected.  Controller should
        // always be removed from the watchers list before it is destroyed.  So this is some
        // logical bug.
        debug_assert!(false, "Watcher controller failed to send a command to the watcher.");
    }

    /// Uses a `producer` to generate one or more buffers and send them all to the connected
    /// watcher.  `producer.mask()` is used to determine the type of the event - in case the
    /// watcher mask does not specify that it needs to receive this event, then the producer is not
    /// used and `false` is returned.  If the watcher has disconnected (which can happen when a
    /// cloned `Controller` sends events asynchronously, e.g. while enumerating existing entries),
    /// sending stops immediately and `false` is returned.  Otherwise, `true` is returned (even if
    /// the producer did not generate a single buffer).
    pub fn send_event(&self, producer: &mut dyn EventProducer) -> bool {
        if !self.mask.intersects(producer.mask()) {
            return false;
        }

        while producer.prepare_for_next_buffer() {
            let buffer = producer.buffer();
            if self.messages.unbounded_send(WatcherCommand::Send(buffer)).is_err() {
                return false;
            }
        }

        true
    }

    /// Closes the watcher connection and unregisters it from the directory.
    ///
    /// `fuchsia.io/DirectoryWatcher` uses a raw packed byte stream rather than standard FIDL
    /// messages, so errors cannot be reported with a FIDL epitaph; closing the channel
    /// (`PEER_CLOSED`) is how errors are signaled to the client.
    pub fn close(&self) {
        let _ = self.messages.unbounded_send(WatcherCommand::Close);
    }
}

/// Calls the function when this object is dropped.
struct CallOnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for CallOnDrop<F> {
    fn drop(&mut self) {
        self.0.take().unwrap()();
    }
}
