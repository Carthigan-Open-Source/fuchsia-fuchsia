// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Top-level HCI storage, runner loop, and client handles.
//!
//! [`HciResources`] owns the shared channels for one controller session and splits into an
//! [`HciRunner`] that drives [`HciTx`] and [`HciRx`] alongside an [`HciHandle`] bundling
//! [`CommandClient`] and [`EventClient`].

use core::convert::Infallible;

use sapphire_async::broadcast::{BroadcastCfg, Interest};
use sapphire_async::rpc::{CallError, RpcCfg, RpcChannel, Server};

use crate::command::{
    CommandChannel, CommandChannelClient, CommandChannelRpc, CommandError, OutgoingCommandPacket,
};
use crate::events::{EventRouter, EventSubscriber, PublishedEventPacket};
use crate::transport::{HciRx, HciTx, IncomingHciPacket, TransportError};

/// Selects the transport, synchronization types, and channel configuration of the HCI layer.
///
/// Packet buffers carried by the HCI layer use [`sapphire_buffer::Buffer`] and
/// [`sapphire_buffer::BufferMut`], which are `!Send` and `!Sync` for single-threaded execution.
pub trait HciCfg<'buf> {
    /// Configuration of the broadcast channel that fans events out to subscribers.
    type EventBroadcastCfg: BroadcastCfg;
    /// Transport half that sends packets to the controller.
    type HciTx: HciTx + Clone;
    /// Transport half that receives packets from the controller.
    type HciRx: HciRx<'buf>;
    /// Configuration of the channel that carries command requests to the [`HciRunner`].
    type CommandRpcCfg: RpcCfg;
}

/// An event received by the HCI layer.
pub type HciEvent<'buf> = PublishedEventPacket<'buf>;

/// A subscriber to the events of the HCI layer with configuration `Cfg`.
pub type HciSubscriber<'r, 'buf, Cfg> =
    EventSubscriber<'r, 'buf, <Cfg as HciCfg<'buf>>::EventBroadcastCfg>;

pub(crate) type HciEventRouter<'buf, Cfg> =
    EventRouter<'buf, <Cfg as HciCfg<'buf>>::EventBroadcastCfg>;

pub(crate) type CommandRpcChannel<'buf, Cfg> =
    RpcChannel<CommandChannelRpc<'buf, Cfg>, <Cfg as HciCfg<'buf>>::CommandRpcCfg>;

/// Fatal errors that end [`HciRunner::run`]. The controller should be reset.
#[derive(Debug, thiserror::Error)]
pub enum HciError {
    /// Reading from or writing to the transport failed.
    #[error("transport error: {0}")]
    Transport(#[from] TransportError),
    /// A Command_Complete or Command_Status event did not answer the in-flight command.
    #[error("command response does not match the in-flight command")]
    UnexpectedCommandResponse,
    /// A Command_Complete or Command_Status event is too short to hold its fixed fields.
    #[error("malformed command response")]
    MalformedCommandResponse,
    /// The controller sent an event whose length doesn't match its header.
    #[error("controller sent a malformed event")]
    ControllerError,
}

/// Storage for the HCI layer of a single controller, holding the event router and command channel.
///
/// [`HciResources::split`] divides it into an [`HciRunner`], which drives the controller, and an
/// [`HciHandle`], which holds the clients that send commands and subscribe to events.
pub struct HciResources<'buf, Cfg: HciCfg<'buf>> {
    router: HciEventRouter<'buf, Cfg>,
    commands: CommandRpcChannel<'buf, Cfg>,
}

impl<'buf, Cfg: HciCfg<'buf>> HciResources<'buf, Cfg> {
    /// Creates resources with no event subscribers and no queued commands.
    ///
    /// See the [crate-level documentation](crate) for a complete example.
    pub fn new() -> Self
    where
        HciEventRouter<'buf, Cfg>: Default,
        CommandRpcChannel<'buf, Cfg>: Default,
    {
        Self { router: Default::default(), commands: Default::default() }
    }

    /// Returns the runner that drives the controller and the handle holding its clients.
    ///
    /// See the [crate-level documentation](crate) for a complete example.
    pub fn split(&mut self) -> (HciRunner<'_, 'buf, Cfg>, HciHandle<'_, 'buf, Cfg>) {
        let (client, server) = self.commands.split();
        let runner = HciRunner { router: &self.router, server };
        let handle = HciHandle {
            commands: CommandClient { commands: CommandChannelClient::new(client) },
            events: EventClient { router: &self.router },
        };
        (runner, handle)
    }
}

/// Drives the controller by sending the commands of every [`CommandClient`] and broadcasting the
/// events the controller sends back.
pub struct HciRunner<'r, 'buf, Cfg: HciCfg<'buf>> {
    router: &'r HciEventRouter<'buf, Cfg>,
    server: Server<&'r CommandRpcChannel<'buf, Cfg>>,
}

impl<'r, 'buf, Cfg: HciCfg<'buf>> HciRunner<'r, 'buf, Cfg> {
    /// Drives the controller until a fatal error, serving command requests by writing them to `tx`
    /// and reading packets from `rx` while broadcasting every event.
    ///
    /// The controller must be freshly reset and ready to accept one command.
    ///
    /// # Errors
    ///
    /// Returns an [`HciError`] when the controller's state can no longer be trusted. Reset the
    /// controller before driving it with a new HCI layer.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future ends it like an error, failing the in-flight command with
    /// [`CallError::ServerCancel`]. Because a packet may be partially written, reset the
    /// controller before using it again.
    pub async fn run(self, tx: Cfg::HciTx, rx: Cfg::HciRx) -> Result<Infallible, HciError> {
        let mut commands = CommandChannel::new(tx, self.router);
        futures::try_join!(commands.run(&self.server), Self::receive_packets(self.router, rx),)
            .map(|((), never)| never)
    }

    /// Receives packets from `rx` and routes every event through `router`.
    async fn receive_packets(
        router: &HciEventRouter<'buf, Cfg>,
        mut rx: Cfg::HciRx,
    ) -> Result<Infallible, HciError> {
        loop {
            match rx.next_packet().await? {
                IncomingHciPacket::Event(buf) => {
                    router.route_event(buf).await?;
                }
                IncomingHciPacket::Acl(_)
                | IncomingHciPacket::Sco(_)
                | IncomingHciPacket::Iso(_) => {
                    // TODO(https://fxbug.dev/535983448): Dispatch data packets.
                }
            }
        }
    }
}

/// The clients of the HCI layer. Clone a client to share it.
pub struct HciHandle<'r, 'buf, Cfg: HciCfg<'buf>> {
    /// Sends commands to the controller.
    pub commands: CommandClient<'r, 'buf, Cfg>,
    /// Subscribes to the controller's events.
    pub events: EventClient<'r, 'buf, Cfg>,
    // TODO(https://fxbug.dev/535983448): Add a client for each data channel.
}

/// Sends commands to the controller.
pub struct CommandClient<'r, 'buf, Cfg: HciCfg<'buf>> {
    commands: CommandChannelClient<'buf, &'r CommandRpcChannel<'buf, Cfg>, Cfg>,
}

impl<'r, 'buf, Cfg: HciCfg<'buf>> CommandClient<'r, 'buf, Cfg> {
    /// Sends a command that the controller answers with Command_Complete, and returns that event.
    ///
    /// The status in the event's return parameters is not checked. A command sent before
    /// [`HciRunner::run`] starts waits for it.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::ServerCancel`] if [`HciRunner::run`] ended while the command was
    /// being served, and [`CallError::Closed`] if the [`HciRunner`] was dropped or `run` ended
    /// before serving it. Otherwise returns the [`CommandError`] if the command failed.
    pub async fn send_command(
        &self,
        command: OutgoingCommandPacket<'buf>,
    ) -> Result<Result<HciEvent<'buf>, CommandError>, CallError> {
        self.commands.send_command(command).await
    }

    /// Sends a command that the controller answers with Command_Status, and returns once the
    /// controller has accepted it.
    ///
    /// A command sent before [`HciRunner::run`] starts waits for it.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::ServerCancel`] if [`HciRunner::run`] ended while the command was
    /// being served, and [`CallError::Closed`] if the [`HciRunner`] was dropped or `run` ended
    /// before serving it. Otherwise returns the [`CommandError`] if the command failed.
    pub async fn start_command(
        &self,
        command: OutgoingCommandPacket<'buf>,
    ) -> Result<Result<(), CommandError>, CallError> {
        self.commands.start_command(command).await
    }
}

// Implemented manually because deriving would require `Cfg` to implement `Clone`.
impl<'r, 'buf, Cfg: HciCfg<'buf>> Clone for CommandClient<'r, 'buf, Cfg> {
    fn clone(&self) -> Self {
        Self { commands: self.commands.clone() }
    }
}

/// Subscribes to the controller's events.
pub struct EventClient<'r, 'buf, Cfg: HciCfg<'buf>> {
    router: &'r HciEventRouter<'buf, Cfg>,
}

impl<'r, 'buf, Cfg: HciCfg<'buf>> EventClient<'r, 'buf, Cfg> {
    /// Subscribes to the events accepted by `filter`.
    ///
    /// A subscriber must keep reading its events because once the event channel is full, reading
    /// from the transport pauses until space becomes available.
    ///
    /// Returns `None` if the router has no room for another subscriber.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_async::broadcast::Interest;
    /// use sapphire_emboss::hci_common::EventCode;
    /// use sapphire_hci::hci::HciResources;
    /// # use sapphire_async::broadcast::BroadcastCfg;
    /// # use sapphire_async::rpc::RpcCfg;
    /// # use sapphire_collections::storage::ArrayStorage;
    /// # use sapphire_hci::hci::HciCfg;
    /// # use sapphire_hci::transport::{HciRx, HciTx, IncomingHciPacket, TransportError};
    /// # use sapphire_sync::mutex::raw::SingleThreadMutex;
    /// # struct BcCfg;
    /// # impl BroadcastCfg for BcCfg {
    /// #     type Buffer = ArrayStorage<2>;
    /// #     type SubscriptionStore = ArrayStorage<1>;
    /// #     type Mtx = SingleThreadMutex;
    /// # }
    /// # struct CmdRpcCfg;
    /// # impl RpcCfg for CmdRpcCfg {
    /// #     type Mtx = SingleThreadMutex;
    /// #     type Chan = ArrayStorage<2>;
    /// # }
    /// # #[derive(Clone)]
    /// # struct DummyTx;
    /// # impl HciTx for DummyTx {
    /// #     async fn send_packet(&mut self, _: impl AsRef<[u8]>) -> Result<(), TransportError> {
    /// #         Ok(())
    /// #     }
    /// # }
    /// # struct DummyRx;
    /// # impl<'buf> HciRx<'buf> for DummyRx {
    /// #     async fn next_packet(&mut self) -> Result<IncomingHciPacket<'buf>, TransportError> {
    /// #         core::future::pending().await
    /// #     }
    /// # }
    /// # struct Cfg;
    /// # impl<'buf> HciCfg<'buf> for Cfg {
    /// #     type EventBroadcastCfg = BcCfg;
    /// #     type HciTx = DummyTx;
    /// #     type HciRx = DummyRx;
    /// #     type CommandRpcCfg = CmdRpcCfg;
    /// # }
    ///
    /// # fn main() { assert!(example().is_some()); }
    /// # fn example() -> Option<()> {
    ///
    /// let mut resources = HciResources::<Cfg>::new();
    /// let (_runner, handle) = resources.split();
    ///
    /// let _sub = handle.events.subscribe(|evt| match evt.header().event_code().try_read() {
    ///     Ok(EventCode::HARDWARE_ERROR) => Interest::Interested,
    ///     _ => Interest::Uninterested,
    /// })?;
    /// assert!(handle.events.subscribe(|_| Interest::Interested).is_none());
    /// # Some(())
    /// # }
    /// ```
    pub fn subscribe(
        &self,
        filter: fn(&HciEvent<'buf>) -> Interest,
    ) -> Option<HciSubscriber<'r, 'buf, Cfg>> {
        self.router.subscribe(filter)
    }
}

// Implemented manually because deriving would require `Cfg` to implement `Clone` and `Copy`.
impl<'r, 'buf, Cfg: HciCfg<'buf>> Clone for EventClient<'r, 'buf, Cfg> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'r, 'buf, Cfg: HciCfg<'buf>> Copy for EventClient<'r, 'buf, Cfg> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use sapphire_async::executor::BoundedExecutor;
    use sapphire_async::testing::TestExecutor;
    use sapphire_emboss::hci_common::EventCode;

    /// A controller, a command pool, and an HCI layer split into its runner and clients.
    struct Fixture<'r, 'buf> {
        controller: &'buf MockController,
        pool: &'buf CommandPool,
        runner: HciRunner<'r, 'buf, TestHciCfg>,
        commands: CommandClient<'r, 'buf, TestHciCfg>,
        events: EventClient<'r, 'buf, TestHciCfg>,
    }

    /// Runs `test` with a fresh [`Fixture`].
    fn with_hci(test: impl FnOnce(Fixture<'_, '_>)) {
        let controller = MockController::new();
        let pool = CommandPool::new(2).unwrap();
        let mut resources = HciResources::<TestHciCfg>::new();
        let (runner, HciHandle { commands, events }) = resources.split();
        test(Fixture { controller: &controller, pool: &pool, runner, commands, events });
    }

    #[test]
    fn commands_fail_once_the_runner_is_dropped() {
        with_hci(|Fixture { pool, runner, commands, .. }| {
            BoundedExecutor::new(TestExecutor::new(), |s| {
                let mut queued =
                    s.spawn(commands.send_command(make_command(pool, RESET_OPCODE, &[])));
                s.run_until_stalled();
                assert!(!queued.is_finished());

                drop(runner);
                s.run_until_stalled();
                assert!(matches!(queued.get(), Some(Err(CallError::Closed))));

                let mut late =
                    s.spawn(commands.send_command(make_command(pool, RESET_OPCODE, &[])));
                s.run_until_stalled();
                assert!(matches!(late.get(), Some(Err(CallError::Closed))));
            });
        });
    }

    #[test]
    fn run_publishes_events() {
        with_hci(|Fixture { controller, runner, events, .. }| {
            let (tx, rx) = controller.transport();
            let mut subscriber = events.subscribe(every_event).unwrap();

            controller.push_event(EventCode::HARDWARE_ERROR, &[1]);
            controller.push_command_complete(1, NO_OP_OPCODE, &[]);

            BoundedExecutor::new(TestExecutor::new(), |s| {
                let run = s.spawn(runner.run(tx, rx));
                s.run_until_stalled();

                let event = next_event(&mut subscriber);
                assert_eq!(event_code(&event), EventCode::HARDWARE_ERROR);
                let event = next_event(&mut subscriber);
                assert_eq!(event_code(&event), EventCode::COMMAND_COMPLETE);
                assert!(!run.is_finished());
            });
        });
    }

    #[test]
    fn run_fails_on_malformed_event() {
        with_hci(|Fixture { controller, runner, .. }| {
            let (tx, rx) = controller.transport();

            controller.push_truncated_event(EventCode::HARDWARE_ERROR, 5, &[1]);

            BoundedExecutor::new(TestExecutor::new(), |s| {
                let mut run = s.spawn(runner.run(tx, rx));
                s.run_until_stalled();

                assert!(matches!(run.get(), Some(Err(HciError::ControllerError))));
            });
        });
    }

    #[test]
    fn slow_subscriber_delays_reading_packets_until_space_is_freed() {
        with_hci(|Fixture { controller, runner, events, .. }| {
            let (tx, rx) = controller.transport();
            let mut reader = events.subscribe(every_event).unwrap();
            let mut slow = events.subscribe(every_event).unwrap();

            BoundedExecutor::new(TestExecutor::new(), |s| {
                let run = s.spawn(runner.run(tx, rx));
                for i in 0..EVENT_QUEUE_DEPTH {
                    let payload = [u8::try_from(i).unwrap()];
                    controller.push_event(EventCode::HARDWARE_ERROR, &payload);
                    s.run_until_stalled();
                    assert_eq!(
                        event_bytes(next_event(&mut reader)),
                        &make_event_packet(EventCode::HARDWARE_ERROR, &payload)[..]
                    );
                }

                // `HciRunner` reads the next event from the transport and blocks in `route_event`
                // on the full queue, so the second event stays in the transport until `slow` reads.
                controller.push_event(EventCode::HARDWARE_ERROR, &[0xFE]);
                controller.push_event(EventCode::HARDWARE_ERROR, &[0xFF]);
                s.run_until_stalled();
                assert_eq!(
                    controller.pending_event_count(),
                    1,
                    "HciRunner pauses transport reads while the event channel is full"
                );
                assert!(!run.is_finished());

                assert_eq!(
                    event_bytes(next_event(&mut slow)),
                    &make_event_packet(EventCode::HARDWARE_ERROR, &[0])[..]
                );
                s.run_until_stalled();
                assert_eq!(
                    event_bytes(next_event(&mut reader)),
                    &make_event_packet(EventCode::HARDWARE_ERROR, &[0xFE])[..]
                );
                assert_eq!(controller.pending_event_count(), 0);
                assert!(!run.is_finished());
            });
        });
    }

    #[test]
    fn run_keeps_publishing_events_after_command_clients_drop() {
        with_hci(|Fixture { controller, runner, commands, events, .. }| {
            let (tx, rx) = controller.transport();
            let mut subscriber = events.subscribe(every_event).unwrap();

            BoundedExecutor::new(TestExecutor::new(), |s| {
                let run = s.spawn(runner.run(tx, rx));
                s.run_until_stalled();

                drop(commands);
                s.run_until_stalled();
                assert!(!run.is_finished());

                controller.push_event(EventCode::HARDWARE_ERROR, &[1]);
                s.run_until_stalled();
                let event = next_event(&mut subscriber);
                assert_eq!(event_code(&event), EventCode::HARDWARE_ERROR);
                assert!(!run.is_finished());
            });
        });
    }

    #[test]
    fn run_fails_on_event_shorter_than_header() {
        for short_packet in [&[][..], &[u8::from(EventCode::HARDWARE_ERROR)][..]] {
            with_hci(|Fixture { controller, runner, .. }| {
                let (tx, rx) = controller.transport();
                controller.push_raw_event(short_packet);

                BoundedExecutor::new(TestExecutor::new(), |s| {
                    let mut run = s.spawn(runner.run(tx, rx));
                    s.run_until_stalled();
                    assert!(matches!(run.get(), Some(Err(HciError::ControllerError))));
                });
            });
        }
    }

    #[test]
    fn run_fails_on_event_with_trailing_bytes() {
        with_hci(|Fixture { controller, runner, .. }| {
            let (tx, rx) = controller.transport();
            controller.push_raw_event(&[u8::from(EventCode::HARDWARE_ERROR), 1, 0x01, 0x02]);

            BoundedExecutor::new(TestExecutor::new(), |s| {
                let mut run = s.spawn(runner.run(tx, rx));
                s.run_until_stalled();
                assert!(matches!(run.get(), Some(Err(HciError::ControllerError))));
            });
        });
    }

    #[test]
    fn run_ignores_unknown_event_codes_and_continues() {
        with_hci(|Fixture { controller, runner, events, .. }| {
            let (tx, rx) = controller.transport();
            let mut hw_errors = events
                .subscribe(|evt| match evt.header().event_code().try_read() {
                    Ok(EventCode::HARDWARE_ERROR) => Interest::Interested,
                    _ => Interest::Uninterested,
                })
                .unwrap();

            // Send a reserved 0xFE event and an unassigned 0xAB event, followed by a known event.
            controller.push_raw_event(&[0xFE, 2, 0x10, 0x20]);
            controller.push_raw_event(&[0xAB, 0]);
            controller.push_event(EventCode::HARDWARE_ERROR, &[0x07]);

            BoundedExecutor::new(TestExecutor::new(), |s| {
                let run = s.spawn(runner.run(tx, rx));
                s.run_until_stalled();

                let event = next_event(&mut hw_errors);
                assert_eq!(event_code(&event), EventCode::HARDWARE_ERROR);
                assert!(!run.is_finished());
            });
        });
    }
}
