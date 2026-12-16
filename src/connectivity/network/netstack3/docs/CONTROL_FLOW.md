# Control Flow

This document describes how control flow works in the netstack.

Control flow in Netstack3 is event-driven. Bindings runs an asynchronous,
multi-threaded executor (`fuchsia_async::SendExecutor`) hosting various async
workers and tasks, each responsible for observing an external event source and
driving Core in response. Core itself is purely synchronous (containing no
`async` functions or futures): each call into `CoreApi` runs to completion as
ordinary Rust function calls before returning control to the calling Bindings
task.

There are three types of events in the system:
- Incoming packets from the network
- Incoming requests from local application clients (open new connection, read on
  an existing connection, etc)
- Timers firing (a timer fire event may include associated data, the type of the
  timer (e.g. "TCP ACK timeout"), etc)

The netstack may emit four types of events:
- Outgoing packets to the network
- Responses to requests from local application clients (return newly-created
  connection, return data for a read request on an existing connection, etc)
- State-delta events via `EventContext::on_event` (e.g., for FIDL watchers)
- Scheduling, rescheduling, or canceling timers

Once an event has been fully processed, the code responsible for its processing
returns, and the worker goes back to blocking for a future event.

Consider the following example of an event being handled:
1. The netstack receives an Ethernet frame from the Ethernet driver. This causes
   the Ethernet worker loop to become unblocked.
2. The Ethernet worker executes the function responsible for processing incoming
   Ethernet frames.
3. This function parses the frame, and discovers that it contains an IPv4
   packet. It passes control to the function responsible for processing incoming
   IPv4 packets.
4. This function parses the packet, and discovers that it contains a TCP
   segment. It passes control to the function responsible for processing
   incoming TCP segments.
5. This function parses the segment, and discovers that it is a SYN from a
   remote host attempting to initiate a new TCP connection. It finds the
   appropriate local TCP listener, and creates a new TCP connection object to
   track the new connection. It emits the following events:
   - It sends a SYN/ACK segment back to the sender of the SYN segment.
   - It installs a timer which will fire if the remote side doesn't respond with
     an ACK within a certain period of time.
6. This function is done, so it returns. None of the parent functions (the one
   for processing incoming IPv4 packets or the one for processing incoming
   Ethernet frames) have any more work to do, so they return as well.
7. The Ethernet worker returns to its steady state of waiting for further events to
   process.

## Concurrency and State Sharing

Netstack3 executes across multiple threads on `fuchsia_async::SendExecutor`.
Bindings workers hold clones of `Ctx`, which wraps shared `Arc` references to
`BindingsCtx` and Core's `StackState<BindingsCtx>`.

Rather than guarding the entire stack with a single global lock, `StackState`
and reference-counted Core resources (`PrimaryRc`, `StrongRc`, `WeakRc` in
`netstack3_base::sync`) protect state with fine-grained `Mutex` and `RwLock`
primitives. To prevent deadlocks across concurrent workers, Core statically
tracks and enforces a global lock acquisition ordering at compile time using the
`lock_order` crate (`core/src/lock_ordering.rs`).
