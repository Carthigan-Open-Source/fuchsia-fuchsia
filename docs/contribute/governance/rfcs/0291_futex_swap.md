<!-- Generated with `fx rfc` -->
<!-- mdformat off(templates not supported) -->
{% set rfcid = "RFC-0291" %}
{% include "docs/contribute/governance/rfcs/_common/_rfc_header.md" %}
# {{ rfc.name }}: {{ rfc.title }}
{# Fuchsia RFCs use templates to display various fields from _rfcs.yaml. View the #}
{# fully rendered RFCs at https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs #}
<!-- SET the `rfcid` VAR ABOVE. DO NOT EDIT ANYTHING ELSE ABOVE THIS LINE. -->

<!-- mdformat on -->

<!-- This should begin with an H2 element (for example, ## Summary).-->

## Problem Statement

On Fuchsia, interprocess calls (IPC) are necessary to complete work which
crosses thread and process boundaries.  Synchronous calls may carry the
caller's priority with the request, but no other computational resources are
shared.  This results in small computational workload costs being far less than
the overhead: system call context switches, cross-CPU wakeup delays, timeslice
forfeiture, and resulting cache misses.  Analysis of traces showed that in a
single Starnix Binder call, the server often runs for less time than two
cross-CPU wakeups.

In synchronous Binder IPC, a client thread wakes a server thread and
immediately blocks waiting for the reply, and the server may do the same in
reverse when it replies. Android's `BINDER_WRITE_READ` ioctl does both halves
in one call: it sends a transaction or reply (`BC_TRANSACTION` or `BC_REPLY`)
and then waits for the next command.  Starnix implements Binder using futexes.
Other futex-based code has the same wake-then-wait shape, such as a userspace
RPC queue that posts a request and waits for the answer, or a green-thread
runtime that wakes a peer worker then parks the current thread.

Today, Starnix issues a futex wake and then a separate futex wait, which
highlights the overhead costs above:

1. **Two system calls and two scheduler trips per direction.** The wake puts
   the server on a run queue, and the wait then blocks the client, with
   nothing that links the two.
2. **Cross-CPU wakeups.** The woken thread often starts on another CPU, which
   costs an inter-processor interrupt, and waking the client again when the
   reply comes back costs another. These wakeups make single-hop Binder calls
   slower than on Linux.
3. **Lost timeslice and CPU.** While deadline inheritance already transfers
   deadline capacity, fair-to-fair futex priority inheritance passes the
   client's weight to the server without transferring the rest of its
   timeslice or its CPU. Even under deadline inheritance, a separate wake
   places the server independently rather than handing off the caller's CPU in
   one step.

## Summary

This RFC proposes `zx_futex_swap`, a futex system call that wakes one thread
and waits on another futex as a synchronous single step, with the same core
semantics as the `FUTEX_SWAP` operation proposed for Linux
([LKML](https://lkml.org/lkml/2020/7/22/1202),
[LWN](https://lwn.net/Articles/824409/)). Additionally, it proposes scheduler
support to enable synchronous callers to lend some combination of their CPU,
remaining fair activation, and priority to the server and to receive any
remaining lent fair activation on reply.  This enables Starnix's Binder
implementation to directly address each of the indicated areas of overhead, as
well as other synchronous mechanisms in the future.

## Stakeholders

This proposal affects several areas of the project, which is reflected in the
reviewers and consultations:

* Zircon: the kernel must support execution lending and the new futex call
  safely and sustainably.
* Starnix: the main user, which validates the design against `/dev/binder`.
* Security: futex handoffs between threads of different processes interact
  with process isolation and scheduling fairness.

_Facilitator:_

* hjfreyer@

_Reviewers:_

* eieio@
* mvanotti@

_Consulted:_

* maniscalco@
* asnaider@
* mcgrathr@
* jamesr@
* travisg@
* csuter@
* lindkvist@
* ianloic@
* abarth@

_Socialization:_

This design began as a standalone IPC prototype (`zx_tether`) and then an
explicit `zx_thread_loan` system call, which were used to evaluate direct
handoffs across Zircon, Starnix, and other subsystems. Review with subsystem
owners showed that the handoff belongs inside Zircon's existing
synchronization primitives, on one shared scheduler mechanism. This RFC
proposes the futex part of that work and the scheduler support it needs, so
that the core changes and Binder can be validated.

## Requirements

Zircon must:

* Hand off an uncontended fair futex call, or a reply that waits for the next
  request, without kernel heap allocation or run-queue insertion, and return
  any loaned fair activation on a reply that does not block.
* Never depend on an allocation that can fail to wake, time out, cancel, or
  clean up a thread, so that it keeps working under memory pressure.
* Keep the serving thread at the caller's priority (or the aggregate of
  incoming priorities) while the caller waits, including across nested calls
  and when the serving thread blocks on a downstream futex or lock.
* Maximize reuse of existing scheduler properties (CPU selection, capacity-fit
  checks, migration cost calculation, etc.).
* Keep existing futex operations unchanged, and make the new call atomic with
  respect to them and the proposed Linux variant of futex swap.

Starnix must be able to:

* Speed up synchronous `/dev/binder` transactions without changing the Binder
  protocol or `libbinder`.

## Design

### Overview

In this RFC, the *caller* is a thread that blocks waiting for an answer, and
the *server* is the thread that produces it, such as a Binder thread. Three
scheduling terms apply throughout:

* ***Synchronous-wake placement***: wakeup CPU selection that accounts for the
  blocking caller vacating its CPU, without bypassing run queues or lending an
  activation (always active on blocking `zx_futex_swap` fair swaps and deadline
  calls).
* ***Direct handoff*** (direct on-CPU association): switching the current CPU
  straight from the blocking caller thread to the woken fair server without
  run-queue insertion or wakeup scans when affinity, capacity-fit/non-demotion,
  and local-competition guards pass.
* ***Fair activation loan*** (lending, loan return, and revocation): on a
  direct call handoff to `new_futex_owner`, the *lender* lends the remainder of
  its current **fair activation** (remaining timeslice and virtual-time window)
  to the *borrower*; the unspent remainder is settled and **returned** on a
  blocking reply handoff or non-blocking owner wake, and **revoked** on any
  non-owner wake, cancellation, or discipline transition away from fair.
  Together, direct handoff and fair activation lending and return are
  ***execution lending***.

While the server works, the caller only waits, so the server can use three of
the caller's resources:

1. **Priority:** the caller's scheduling profile (fair weight or deadline
   parameters), plus any priority the caller itself inherited.
2. **Timeslice:** the rest of the caller's current fair activation.
3. **CPU:** the core the caller was running on, with its warm caches.

Zircon futexes can already pass a caller's priority to a server: a waiter can
name the futex's owner, and the owner inherits the waiter's priority through
Zircon's priority-inheriting wait queues. This proposal adds *execution
lending* between fair threads: when a fair thread performs a synchronous
handoff (`zx_futex_swap`) and wakes a fair target, the caller cannot make
forward progress until that peer completes the work. Whenever the target fits
and is permitted to run on the caller's CPU under its hard and soft CPU
affinity, without capacity demotion when its demand does not fit or is unknown,
the scheduler performs a direct handoff on the current CPU and lends the
caller's remaining fair activation:

* If the server answers and waits for its next request in a `zx_futex_swap`
  call, and the caller fits and can run on the server's current CPU (without
  capacity demotion when its demand does not fit or is unknown), the scheduler
  switches the current CPU and returns any loaned fair activation directly back
  to the caller.
* If the server answers with `zx_futex_wake` and keeps running, wait-queue
  ownership clears, any loaned fair activation is settled and returned under
  the scheduler's design requirements, and the woken caller is placed by the
  scheduler's configured wakeup CPU selection (running ahead of an unboosted
  replier when placed on the same CPU and eligible).
* When a direct handoff is not taken on a blocking call (for example, no waiter
  was sleeping yet, either thread has an effective deadline profile, or the
  placement checks declined), wait-queue ownership still records the directed
  call relationship and grants `new_futex_owner` priority inheritance as in
  `zx_futex_wait`, while any woken waiter is placed through synchronous-wake
  placement (or standard EDF wakeup placement for a reply or unmatched swap
  involving a deadline thread).

The design has these properties:

* **No new thread states or objects.** The caller blocks on its futex in the
  ordinary blocked state, and the server runs normally. There is no separate
  loan kernel object and no loan-blocked thread state.
* **Revocable at once.** A timeout, kill, suspend, or any wake other than the
  server's revokes the caller's inherited priority and invalidates any
  outstanding loan immediately, even if the server is spinning in user mode.
* **Nested calls.** A server that makes its own `zx_futex_swap` call to
  another server passes the loan on, and each reply unwinds one level.
* **Strict CPU affinity and fit.** Execution lending never overrides hard or
  soft CPU affinity or capacity-fit checks. When the target thread cannot run
  or fit on the current CPU, wakeup CPU selection places it elsewhere (see
  *Scheduler design requirements*).

### `zx_futex_swap`

```c
#include <zircon/syscalls-next.h>

zx_status_t zx_futex_swap(
    const zx_futex_t* wake_ptr,
    const zx_futex_t* wait_ptr,
    zx_futex_t current_value,
    zx_handle_t new_futex_owner,
    zx_instant_mono_t deadline);
```

Introduced in the `@next` vDSO ABI, its core semantics follow the `FUTEX_SWAP`
futex operation proposed for Linux: in one call, it wakes one waiter on
`wake_ptr` and waits on `wait_ptr` if `wait_ptr` still holds `current_value`,
taking an absolute `deadline` as other Zircon waits do. Beyond atomic
wake-and-wait, `zx_futex_swap` carries two explicit ownership declarations
(independent of whether a direct CPU switch occurs):

* **Call:** a swap that blocks with a valid `new_futex_owner` is a directed wait
  on that thread (`new_futex_owner`, as in `zx_futex_wait`): the caller declares
  that it cannot make forward progress until the owner wakes it and that the
  owner's execution until then is on its behalf.
* **Reply:** a swap by the owner of `wake_ptr` releases a waiter that was
  blocked on the caller and then waits on `wait_ptr`.

The kernel may use these directed relationships not only for CPU placement and
direct handoff, but also for scheduling accounting (inheritance settlement and
demand attribution). Naming a valid `new_futex_owner` in either
`zx_futex_swap` or `zx_futex_wait` declares the same directed wait on that
owner, with the same meaning for placement and accounting. Callers that do not
intend a directed wait on a specific owner must pass `ZX_HANDLE_INVALID` to
either call.

`zx_futex_swap` is atomic with respect to all other futex operations in the
same futex context. Starnix keeps one shared futex context for the futex words
in its shared memory, so these futexes work across the Linux processes in a
container.

#### Semantics

`zx_futex_swap` validates the alignment and distinctness of `wake_ptr` and
`wait_ptr` (comparing untagged addresses, as in `zx_futex_wait`), readability of
`*wait_ptr`, and (after verifying `*wait_ptr == current_value`, preserving
`zx_futex_wait`'s `ZX_POL_BAD_HANDLE` ordering) `new_futex_owner` before waking
any waiter on `wake_ptr`, so an invalid initial call never wakes `wake_ptr`
before failing. Atomically with respect to other operations on either futex,
`zx_futex_swap`:

1. **Wakes** at most one waiter `W`, the earliest-finish-time head waiter on
   `wake_ptr`, and clears the owner of `wake_ptr`, exactly as `zx_futex_wake`
   does. If no thread is waiting, the futex word itself already carries the
   notification, and the call continues to the wait. Finding no waiter is not
   an error.
2. **Waits** if `*wait_ptr == current_value`: the caller blocks on `wait_ptr`
   until `deadline`, and `new_futex_owner` (unless it is `ZX_HANDLE_INVALID`)
   becomes the owner of `wait_ptr` under the same rules as `zx_futex_wait`, so
   the owner inherits the caller's priority. Argument, pointer-fault, and
   initial handle errors return before anything is woken. Once validation
   succeeds and `wake_ptr` is processed, the call returns without blocking if
   `*wait_ptr != current_value` (`ZX_ERR_BAD_STATE`), `deadline` has already
   expired (`ZX_ERR_TIMED_OUT`), or a thread suspend or kill is already pending.
   Execution lending and synchronous-wake placement apply **only when the
   calling thread actually blocks (deschedules)** on `wait_ptr`; whenever the
   caller does not block, `W` (if any) is woken via normal wakeup placement and
   no lending occurs.
3. **Lends execution** when the caller blocks on `wait_ptr` and both the
   calling thread and woken waiter `W` satisfy *Scheduler design requirements*:
   * **Reply:** if `W` was woken from a futex (`wake_ptr`) owned by the calling
     thread, the scheduler associates `W` directly on the current CPU and
     returns any active loan (transferring nothing when there is no matching
     loan).
   * **Call:** otherwise, if `W` was woken and that head waiter is
     `new_futex_owner` (so on a futex with multiple waiters, lending occurs
     only when the earliest-finish-time waiter is `new_futex_owner`), the
     scheduler associates `W` directly on the current CPU and lends the
     caller's remaining fair activation.
   * **Fallback:** otherwise (including when `wake_ptr` had no waiter, `W` was
     not `new_futex_owner`, either thread has an effective deadline profile, or
     the direct handoff was declined), on a blocking call wait-queue ownership
     on `wait_ptr` still records the directed call relationship to
     `new_futex_owner` and grants priority inheritance for the duration of the
     wait regardless of whether a direct handoff is taken, while lending a fair
     activation is conditional on taking a direct fair handoff. When both
     threads are fair, any woken `W` is placed via synchronous-wake placement,
     which accounts for the caller leaving this CPU and lets wakeup CPU
     selection decide where `W` runs. When either thread has an effective
     deadline profile, a call (`W` is `new_futex_owner`) also wakes `W` via
     synchronous-wake placement, as `zx_channel_call` does, while a reply or
     unmatched swap uses standard EDF wakeup placement.

**Interrupted waits and suspend.** Because `wake_ptr` has no value check,
re-issuing `zx_futex_swap` on `ZX_ERR_INTERNAL_INTR_RETRY` after thread
suspension would wake `wake_ptr` a second time. Instead, the vDSO issues a
non-retrying `zx_futex_swap_noretry` system call for the initial wake-and-wait.
`zx_futex_swap_noretry` returns `ZX_ERR_INTERNAL_INTR_RETRY` **only after** the
wake on `wake_ptr` has been committed (including when a suspend signal was
already pending before blocking). When `zx_futex_swap_noretry` returns
`ZX_ERR_INTERNAL_INTR_RETRY`, the vDSO resumes the wait by calling
`zx_futex_wait(wait_ptr, current_value, new_futex_owner, deadline)`, which
re-evaluates `*wait_ptr` and `new_futex_owner` under `zx_futex_wait`'s normal
rules without waking `wake_ptr` a second time (so if `*wait_ptr` changed,
`new_futex_owner` was closed, or `new_futex_owner` became a waiter on `wait_ptr`
during the suspension, the resumed `zx_futex_wait` returns `ZX_ERR_BAD_STATE`,
`ZX_ERR_BAD_HANDLE` / `ZX_POL_BAD_HANDLE`, or `ZX_ERR_INVALID_ARGS` after the
initial wake). Removing a blocked caller from `wait_ptr` on suspend revokes
wait-queue priority inheritance and invalidates any outstanding loan, as on a
timeout; if `*wait_ptr` still holds `current_value` and `new_futex_owner`
remains valid when the thread resumes, `zx_futex_wait` re-establishes ownership
on `new_futex_owner`. Interaction with job-level suspension (fxr/1939812) will
be resolved alongside that RFC.

Once the caller blocks on `wait_ptr`, wait-queue ownership and the scheduler's
design requirements govern the rest of the call:

* **The server replies and blocks** (`zx_futex_swap` by `wait_ptr`'s owner,
  waking the caller): if the placement checks pass on the server's current CPU,
  the CPU switches directly back to the caller, returning any active loan.
  Otherwise, any loaned fair activation is still returned on wake and the
  caller is placed via synchronous-wake placement (or standard EDF wakeup
  placement when either thread has a deadline profile; see *Semantics*).
* **The server replies and keeps running** (`zx_futex_wake`,
  `zx_futex_wake_single_owner`, or a `zx_futex_requeue` wake): `wait_ptr`
  ownership clears, any loaned fair activation is settled and returned under
  the scheduler's design requirements, and the woken caller is placed by the
  scheduler's configured wakeup CPU selection (running ahead of an unboosted
  replier when placed on the same CPU and eligible).
* **The server blocks without replying** (for example, in `zx_nanosleep`): the
  server blocks normally while keeping priority inheritance from its waiting
  callers.
* **Something else wakes the caller** (a timeout, kill, suspend, or third
  thread): removing the caller from `wait_ptr`'s wait queue revokes its
  priority-inheritance contribution immediately and invalidates any outstanding
  loan under the scheduler's revocation rules.

#### Errors

* `ZX_ERR_INVALID_ARGS`: `wake_ptr` or `wait_ptr` is invalid or unaligned,
  `wake_ptr == wait_ptr` (after stripping address tags), or `new_futex_owner`
  is the calling thread, is already a waiter on `wait_ptr`, has not been
  started yet, or does not share a futex context with the calling thread (the
  `new_futex_owner` conditions apply when `*wait_ptr == current_value`).
  Returned before waking `wake_ptr` on the initial `zx_futex_swap_noretry`
  validation (or after the initial wake if `new_futex_owner` became a waiter on
  `wait_ptr` during thread suspension before the vDSO's resumed
  `zx_futex_wait`).
* `ZX_ERR_BAD_HANDLE` / `ZX_ERR_WRONG_TYPE`: `new_futex_owner` is not a valid
  handle or is not a `ZX_OBJ_TYPE_THREAD` handle (enforced after checking
  `*wait_ptr == current_value`, matching `zx_futex_wait`, including
  `ZX_POL_BAD_HANDLE` policy enforcement). Returned before waking `wake_ptr` on
  the initial `zx_futex_swap_noretry` validation (or after the initial wake if
  `new_futex_owner` was closed or replaced during thread suspension before the
  vDSO's resumed `zx_futex_wait`).
* `ZX_ERR_NOT_FOUND`: `wait_ptr` is not mapped. Returned before waking
  `wake_ptr` on the initial `zx_futex_swap_noretry` validation (or after the
  initial wake if `wait_ptr` was unmapped during thread suspension before the
  vDSO's resumed `zx_futex_wait`).
* `ZX_ERR_ACCESS_DENIED`: `wait_ptr` is mapped without read permission.
  Returned before waking `wake_ptr` on the initial `zx_futex_swap_noretry`
  validation (or after the initial wake if read permission on `wait_ptr` was
  removed during thread suspension before the vDSO's resumed `zx_futex_wait`).
* `ZX_ERR_BAD_STATE`: `*wait_ptr != current_value` on the initial check or on a
  resumed `zx_futex_wait` after thread suspension; the wake on `wake_ptr` was
  still performed once.
* `ZX_ERR_TIMED_OUT`: `deadline` expired before or while the caller was
  blocked; the wake on `wake_ptr` was still performed.

#### Calls and replies

Each thread has a futex word that says whether it has work, such as each
Starnix Binder thread's per-thread futex word:

* **Call:** after queuing a request for the server and updating the server's
  futex word, the client calls:

  ```c
  zx_futex_swap(&server->word, &client->word, expected_client_val,
                server_thread_handle, deadline);
  ```

  The server inherits the client's priority, and when the server is waiting on
  `server->word` and eligible under *Scheduler design requirements*, the
  client's CPU and remaining fair activation switch directly to the server. If
  the server is not waiting yet, `server->word` already records the work and
  `server_thread_handle` receives priority inheritance as the owner of
  `client->word`.

* **Reply and wait:** a server that is ready for its next request updates the
  client's futex word and calls:

  ```c
  zx_futex_swap(&client->word, &server->word, expected_server_val,
                ZX_HANDLE_INVALID, deadline);
  ```

  When the server owned `client->word` and both threads are eligible under
  *Scheduler design requirements*, the CPU and any loaned fair activation
  switch straight back to the client.

* **Reply and keep working:** a server with more work wakes the client with
  `zx_futex_wake(&client->word, 1)`. Ownership of `client->word` clears, any
  loaned fair activation is settled and returned under the scheduler's design
  requirements, and the woken client is placed by the scheduler's configured
  wakeup CPU selection (running ahead of an unboosted server when placed on the
  same CPU and eligible).
* **Notifications and interrupts** keep using `zx_futex_wake`.

Passing a valid `new_futex_owner` to `zx_futex_wait` declares the same directed
wait and propagates priority through priority inheritance only. `zx_futex_swap`
adds direct CPU handoff and fair activation lending to priority inheritance.

### Priority inheritance

The server must run at no less than the combined priority of itself and every
caller waiting on it, and that priority must follow it when it blocks on a
downstream futex or lock. Zircon's existing priority-inheritance wait queues
already provide both:

* **Ownership:** a `zx_futex_swap` caller blocks on `wait_ptr` with
  `new_futex_owner` as the owner, exactly as `zx_futex_wait` does.
* **Additive inheritance, runtime, and demand accounting:** the server inherits
  the caller's scheduling pressure and eligibility (combining fair weights under
  fair inheritance, while respecting `ZX_PROFILE_INFO_FLAG_NO_INHERIT` as
  `zx_futex_wait` does; deadline profiles always inherit). The server's own
  base profile is never changed. Over a call, the caller is neither charged for
  CPU time it did not cause nor credited for CPU time the server consumed on
  its behalf; how both runtime and demand are attributed between caller and
  server (for `ZX_INFO_TASK_RUNTIME`, fair activation settlement, and demand
  estimation and capacity-fit checks, including treating a synchronous call
  chain as a combined activity) follows scheduler policy.
* **Transitive propagation:** more callers, or downstream blocks on futexes or
  kernel mutexes, carry the combined priority down the chain. Deadline profiles
  interact through wait-queue priority and deadline inheritance (joining
  capacity on block and settling consumption on split), synchronous-wake
  placement for a call involving a deadline thread, and standard EDF wakeup
  placement for replies and unmatched swaps involving one, while execution
  lending and fair synchronous-wake handoffs apply between fair threads.
* **Constant-time revocation:** if the caller's deadline expires, or it is
  killed, suspended, or kicked out of restricted mode while blocked, removing
  it from the queue subtracts exactly its contribution from the server and the
  rest of the chain in constant time.

### Scheduler design requirements

While `zx_futex_swap`'s system call contract, memory ordering, and wait-queue
priority inheritance are normative, internal scheduler mechanisms evolve
alongside Zircon's fair and firm scheduling disciplines. Any scheduler
implementation of execution lending must uphold five normative requirements:

1. **Work and bandwidth conservation:** Execution lending lends only
   already-granted fair activation and never mints CPU bandwidth or resets
   periods to amplify CPU share. Over any window, a lending caller/server pair
   receives no more CPU time than the caller and server would receive as
   independent threads with their base weights, plus at most one fair timeslice
   of transient phase shift. If a server exhausts any loaned activation while
   still serving a call, subsequent execution is scheduled normally under the
   server's effective profile (its base weight plus inherited caller weight).
2. **Discipline boundaries and revocation isolation:** Deadline threads interact
   strictly through wait-queue priority inheritance and EDF scheduling; fair
   lending never grants deadline capacity or bypasses an eligible local
   deadline thread. If a thread's effective discipline transitions away from
   fair, or if a blocked caller is removed from `wait_ptr` by a non-owner event
   (timeout, suspend, kill, or third-party wake), priority inheritance is
   revoked immediately and any outstanding loan is invalidated so a caller
   cannot repeatedly harvest another thread's or process's fair activation
   across non-owner wakes.
3. **Topology, affinity, capacity fit, and local competition:** Direct on-CPU
   association is taken only when the woken fair target is permitted on the
   current CPU under its effective hard and soft CPU affinity, satisfies the
   scheduler's capacity-fit and non-demotion policy for the handoff (avoiding
   silent big-to-little demotion when demand does not fit or is unknown), and
   does not preempt or bypass higher-priority local work (eligible deadline
   threads, eligible fair threads with an earlier virtual finish time than the
   active handoff, or pending migration or idle-power work). When a blocking
   fair swap declines direct association, the woken thread is placed with
   synchronous-wake placement (accounting for the blocking caller leaving the
   CPU), and wakeup CPU selection decides where it runs. Non-blocking owner
   wakes use the scheduler's configured wakeup CPU selection (running an
   eligible caller ahead of an unboosted replier when placed on the same CPU).
4. **Bounded `O(1)` non-participating overhead:** Threads and synchronization
   primitives that do not participate in execution lending incur only `O(1)`
   per-operation checks on block, unblock, and reschedule paths, with no kernel
   heap allocation and no global locks. With lending disabled by the kernel
   boot option, the named non-swap synchronization microbenchmarks (*Non-swap
   path overhead*) show no statistically significant regression.
5. **Observability:** Scheduler tracing (`ktrace`) and kernel counters record
   blocking swaps (caller, woken peer, named owner, call/reply/neither
   classification, and direct-switch versus fallback outcome and reason) and
   loan returns (including owner versus non-owner wakeups) so handoff behavior
   and heterogeneous decline gates can be inspected in traces.

The scheduler support is not specific to futexes. Any kernel wait that holds a
woken thread locked at the moment the caller blocks can use it (see *Future
work*).

#### Non-normative prototype overview

*This subsection is **non-normative**.* Exact `Scheduler` data structures,
lock boundaries, pre-filters, and trace or counter schemas are
internal implementation details to be settled in code review and may change
without an RFC as the scheduler evolves.

The initial implementation satisfies the five requirements above by pairing
blocking swap-and-block thread association with `zx_koid_t`-tagged fair
activation lending across single-hop and nested (`C -> S1 -> S2`) fair calls,
scaling transferred slices from effective and runnable weights on reschedule.
Matching loans return either via direct association on a blocking reply swap or
on non-blocking owner wakes under Zircon's configured wakeup CPU selection
(using an interim slice-preserving yield bounded per reply by the returning
caller's remaining activation window when an eligible caller lands on a
still-running replier's CPU), while unreturned loans are reset and invalidated
on non-owner wakes, cancellations, or discipline transitions away from fair.
Per-swap `"sched_swap"` and `"sched_loan_return"` `ktrace` records and
`scheduler.swap.*` kernel counters record classification, direct-handoff versus
decline outcomes, and loan returns.

### Races and cycles

* **Wake versus wait:** `zx_futex_swap` checks `*wait_ptr == current_value`
  atomically with respect to other operations on either futex, so a
  notification that changes `*wait_ptr` first makes the call return
  `ZX_ERR_BAD_STATE` instead of blocking. No sticky wake flag or retry logic is
  needed.
* **Server not waiting yet:** if a server has announced it is idle on its
  futex word (`wake_ptr`) but has not blocked yet, `zx_futex_swap` finds no
  waiter on `wake_ptr` and blocks on `wait_ptr` with `new_futex_owner` as its
  futex owner (matching `zx_futex_wait`). Priority inheritance immediately
  boosts `new_futex_owner`, and the server sees its futex word change and
  serves the call.
* **Cycles:** `zx_futex_swap` makes the same checks as `zx_futex_wait`:
  `wake_ptr == wait_ptr`, `new_futex_owner` equal to the caller, or a
  `new_futex_owner` that already waits on `wait_ptr`, returns
  `ZX_ERR_INVALID_ARGS`, and wait-queue cycle detection prevents ownership
  cycles. Execution lending adds no separate graph edges, so no separate
  lending cycle can form.

### Starnix Binder

Each Starnix Binder thread waits for commands on its own futex word, and
Starnix's interruptible event wait helper wraps `zx_futex_swap`:

1. An idle Binder thread (a *looper*) waits on its futex word.
2. A client that sends a synchronous `BC_TRANSACTION` in a `BINDER_WRITE_READ`
   ioctl that also reads, with nothing already queued ahead of
   `BR_TRANSACTION_COMPLETE` and a waiting pool thread available, selects the
   most recently idle pool thread (LIFO, as used across Starnix Binder
   wakeups), defers queueing and waking to that ioctl's blocking read wait, and
   calls `zx_futex_swap` with the looper as `new_futex_owner`. The looper
   inherits the client's priority and, when eligible under *Scheduler design
   requirements*, runs directly on the client's CPU and remaining fair
   activation; otherwise synchronous-wake placement (including when either
   thread has a deadline profile, as for `zx_channel_call`) wakes the looper.
   Transactions that find all pool threads busy (assigning ownership later via
   `zx_futex_requeue`), run in a write-only ioctl, or have commands such as
   reference-count updates already queued ahead of `BR_TRANSACTION_COMPLETE`
   wake the target immediately with `zx_futex_wake` and wait with
   `zx_futex_wait`. Starnix stages `zx_futex_swap` only for normal-priority
   (`SCHED_NORMAL`) two-way calls sent to processes observed to use
   `TF_DEFER_COMPLETE` that carry no `IBinder` object or handle references,
   scatter-gather buffers, or file-descriptor arrays (plain `BINDER_TYPE_FD`
   transfers do not adjust Binder reference counts and remain eligible); other
   transactions (including real-time `SCHED_FIFO`/`SCHED_RR` callers) take the
   same immediate path.
3. When a looper sends `BC_REPLY` with `TF_DEFER_COMPLETE`
   (https://fxrev.dev/1867946) in a `BINDER_WRITE_READ` ioctl that also waits
   for the next command with an empty command queue, Starnix defers
   `BR_TRANSACTION_COMPLETE` and calls `zx_futex_swap` (with no
   `new_futex_owner`) to wake the client and block for the looper's next
   command in one step, switching straight back to the client with any loaned
   fair activation. When `TF_DEFER_COMPLETE` is not set (such as `libhwbinder`
   or write-only replies), `BC_REPLY` writes `BR_TRANSACTION_COMPLETE` into the
   looper's read buffer immediately and wakes the client with `zx_futex_wake`:
   ownership of the client's futex clears, any loaned fair activation is
   settled and returned under the scheduler's design requirements, and the
   woken client is placed by the scheduler's configured wakeup CPU selection
   (running ahead of an unboosted looper when placed on the same CPU and
   eligible).
4. If the target looper has announced that it is idle but has not blocked
   yet, `zx_futex_swap` finds no waiter and blocks with the looper as
   `new_futex_owner`, giving it priority inheritance just as `zx_futex_wait`
   does (see *Races and cycles*).
5. Asynchronous notifications and Linux signals keep using `zx_futex_wake`,
   and the value check in `zx_futex_swap` resolves races between them and
   waiting for work.

### Other futex users

Any futex code that wakes one thread without transferring lock ownership on
`wake_ptr` and then waits on another futex can use `zx_futex_swap`, which saves
a system call and lets the woken thread run on the caller's CPU and fair
activation when eligible. Because `wake_ptr` wakes its earliest-finish-time
head waiter and forward lending applies only when that waiter is also
`new_futex_owner` (falling back to synchronous-wake placement otherwise),
multi-worker RPC queues that want execution lending should give each worker
thread its own futex word rather than sharing one multi-waiter futex across
workers. Unlocking an owned futex mutex while waiting on a condition variable
structurally acts as a reply releasing a waiter that was blocked on the caller,
returning no loaned activation when no loan was active, whereas cooperative
green-thread, condition-variable, or event-loop handoffs without futex
ownership (`new_futex_owner == ZX_HANDLE_INVALID` and the caller does not own
`wake_ptr`) perform an atomic wake-and-wait without execution lending; a
separate system call can be added later if a concrete non-lending variant is
needed (locks that must assign `wake_ptr` ownership to the woken waiter
continue to use `zx_futex_wake_single_owner`). Converting such code is not part
of this proposal.

## Implementation

`zx_futex_swap` will be introduced in the `@next` vDSO ABI
(`<zircon/syscalls-next.h>`), and execution lending is gated by a temporary
kernel boot option, which controls scheduler execution lending generally (not
only for futexes) and defaults to `false` (under which `zx_futex_swap` performs
the atomic wake and priority-inheriting wait with lending disabled) to support
A/B benchmarking, bisection, and independent rollback during rollout.
Implementation is staged as follows:

* Add `zx_futex_swap` at `@next` (with vDSO
  `zx_futex_swap_noretry` suspend-restart handling via `zx_futex_wait`),
  combining an atomic single-waiter wake and priority-inheriting wait, along
  with its public headers and Rust bindings.
* Update Starnix's interruptible event helper to support `zx_futex_swap` and
  use it for eligible synchronous Binder calls (including plain
  `BINDER_TYPE_FD` transfers) and `TF_DEFER_COMPLETE` replies, while keeping
  `zx_futex_wake` on two-ioctl `BC_REPLY`, `IBinder`-object or scatter-gather /
  file-descriptor-array transactions, and non-blocking paths.
* Add scheduler execution lending complete with unit and integration tests
* Enable execution lending with its boot argument.

The kernel futex and scheduler changes can land and be tested without Starnix,
and Starnix Binder uses them for synchronous calls. However, Starnix changes can
be landed on top of the `zx_futex_swap`-only change as well.

### Rollout and ongoing monitoring

Execution lending starts behind a temporary kernel boot option defaulting to
`false` as `zx_futex_swap` lands in `@next` and is adopted in Starnix; flipping
the default to `true` is tracked in https://fxbug.dev/588512507 and decided by
the relevant owners in code review as the implementation lands, with the boot
option retained during rollout for independent rollback.

During rollout and after enabling execution lending, we will monitor:

* **Stability and synchronization correctness:** `@next` and Starnix adoption
  for crashes, lock or wait-queue invariant violations, or priority-inheritance
  regressions.
* **Non-swap and IPC benchmarks:** existing Zircon non-swap synchronization
  microbenchmarks (*Non-swap path overhead*), futex round-trip microbenchmarks,
  and Starnix Binder and system `perfcompare` suites on `x86-64` and `arm64`,
  evaluating any isolated microbenchmark trade-offs alongside broader IPC and
  system-level results.
* **Scheduler telemetry and tail/energy behavior:** `"sched_swap"` and
  `"sched_loan_return"` trace records, `scheduler.swap.*` handoff and decline
  counters, contended Starnix Binder tail-latency (`p99`) distributions,
  per-CPU residency, and on-device energy on heterogeneous `arm64` hardware.

## Performance

Compared with `zx_futex_wake` followed by `zx_futex_wait`, `zx_futex_swap`
separates two sources of improvement:

* **Atomic wake-and-wait and synchronous-wake placement (`Lending off`).** One
  system call performs both the wake and the value-checked priority-inheriting
  wait, and *synchronous-wake placement* accounts for the blocking caller
  vacating its CPU to reduce cross-CPU wakeups.
* **Execution lending (`Lending on`).** Eligible fair calls and replies add
  *direct handoff* on the current CPU along with *fair activation lending* and
  *loan return*.

We measured the design with paired release `perfcompare` runs under Zircon's
default wakeup placement policy, comparing execution lending disabled (`false`)
and enabled (`true`) on `core.x64-vg`, `terminal.x64`, and `terminal.vim3`
against `main` `49ca5aac2031` (https://fxrev.dev/1993201/3 off,
https://fxrev.dev/1987316/3 on) and on heterogeneous `arm64` big.LITTLE
(https://fxrev.dev/1993201/4 off against `e7f16d9240a8`,
https://fxrev.dev/1987316/4 on against `a0640bbe2223`):

| Builder / target | Scope | Lending off (`false`) | Lending on (`true`) | Summary |
| :--- | :--- | :--- | :--- | :--- |
| `core.x64-vg-release-performance-perfcompare` (`x86-64`) | 80 Binder / Starnix tests | [8664595256428118705](https://ci.chromium.org/b/8664595256428118705) | [8664595250981402577](https://ci.chromium.org/b/8664595250981402577) | `16` improved, `0` regressed (off); `17` improved, `1` max-tail spike (on) |
| `terminal.x64-release-perfcompare` (`x86-64`) | 5,206 microbenchmark / system metrics | [8664595256365272001](https://ci.chromium.org/b/8664595256365272001) | [8664595250991914177](https://ci.chromium.org/b/8664595250991914177) | `0` lending regressions |
| `terminal.vim3-release-perfcompare` (`arm64`) | 5,203 microbenchmark / system metrics | [8664595256012609249](https://ci.chromium.org/b/8664595256012609249) | [8664595250539349633](https://ci.chromium.org/b/8664595250539349633) | `0` lending regressions |
| Heterogeneous `arm64` big.LITTLE | Full-system E2E suites | [8664511136650913489](https://ci.chromium.org/b/8664511136650913489) | [8664533947455199009](https://ci.chromium.org/b/8664533947455199009) | `2,662` `no_sig_diff`, `1` improved, `0` runtime regressions (off); `2,666` `no_sig_diff`, `0` runtime regressions (on) |

While further changes may follow code review of the prototype, these runs
validate the expected non-swap, futex round-trip, and Binder performance
characteristics on `x86-64` and `arm64`; ongoing monitoring of contended
Starnix `p99` latency, per-CPU residency, `scheduler.swap.*` counters, and
heterogeneous `arm64` energy after enabling is outlined in *Rollout and ongoing
monitoring*.

### Non-swap path overhead

On `x86-64` (`terminal.x64`, 5,206 metrics), all named non-swap benchmarks
(`Syscall/Null`, `ContextSwitch`, `SchedYield`, `FutexWakeOne`,
`RoundTrip_Futex_*`, `RoundTrip_ChannelCall_*`, and `RoundTrip_ChannelPort_*`)
show no statistically significant regression with lending disabled
(`RoundTrip_ChannelCall_MultiProcess` improves `-3.0%` and
`RoundTrip_Port_SingleProcess` `-4.2%`), and unowned
`RoundTrip_FutexSwap_SingleProcess` (`SyncFallback`, which takes the
synchronous-wake path without fair activation lending) is neutral
(`3,840 -> 3,837 ns`, `-0.1%`). On `arm64` (`terminal.vim3`, 5,203 metrics),
`Syscall/Null`, `SchedYield`, `FutexWakeOne`, and
`RoundTrip_Futex_SingleProcess` are `no_sig_diff` and
`ContextSwitch/1000.execute` improves (`-2.4%`), while both lending-off and
lending-on runs show an identical binary/layout shift that also moves
zero-syscall loops (`ExampleNoOpLoop` and `NoOpLoop/100`, `+3.1%`) alongside
`RoundTrip_ChannelPort_SingleProcess_SameCpu` (`+7.8%` off / `+8.6%` on) and
`RoundTrip_ChannelCall_SingleProcess` (`+5.4%` off / `no_sig_diff` on), with
zero lending-induced regressions between off and on.

### Three-way futex round trip

`zx_futex_swap` with lending off and on (`mean +/- 95% CI` where shown, from
`terminal.x64` and `terminal.vim3`):

| Target | Benchmark | Lending off (`false`) | Lending on (`true`) | Lending delta (vs `wake+wait`) |
| :--- | :--- | :--- | :--- | :--- |
| `x86-64` (`terminal.x64`) | `RoundTrip_FutexSwapOwner_SingleProcess` | `4,114 +/- 15 ns` | `3,516 +/- 64 ns` | `-14.5%` (`-25.8%` vs `4,736 ns` `RoundTrip_Futex_SingleProcess_SameCpu`) |
| `x86-64` (`terminal.x64`) | `RoundTrip_FutexSwapOwner_SingleProcess_SameCpu` | `4,304 ns` | `3,708 ns` | `-13.8%` |
| `x86-64` (`terminal.x64`) | `RoundTrip_FutexSwapChainOwner_SingleProcess` (3-hop) | `8,228 ns` | `7,061 ns` | `-14.2%` |
| `x86-64` (`terminal.x64`) | `RoundTrip_FutexSwap_SingleProcess` (`SyncFallback`, unowned) | `3,840 ns` | `3,837 ns` | `-0.1%` (neutral) |
| `arm64` (`terminal.vim3`) | `RoundTrip_FutexSwapOwner_SingleProcess` | `5,597 +/- 102 ns` | `4,713 +/- 53 ns` | `-15.8%` (`-28.6%` vs `6,600 ns` `RoundTrip_Futex_SingleProcess_SameCpu`) |
| `arm64` (`terminal.vim3`) | `RoundTrip_FutexSwapOwner_SingleProcess_SameCpu` | `5,575 ns` | `4,725 ns` | `-15.2%` |
| `arm64` (`terminal.vim3`) | `RoundTrip_FutexSwapChainOwner_SingleProcess` (3-hop) | `11,310 ns` | `9,557 ns` | `-15.5%` |

### Starnix Binder and system workloads

Starnix Binder results on `core.x64-vg` (`x86-64`), showing `main` -> patched
`mean +/- 95% CI` with `zx_futex_swap` on eligible synchronous
`BC_TRANSACTION` calls and `TF_DEFER_COMPLETE` (https://fxrev.dev/1867946)
replies, and `zx_futex_wake` on non-deferred replies:

| Workload on `core.x64-vg` (`x86-64`) | Lending off (`false`) | Lending on (`true`) |
| :--- | :--- | :--- |
| `SendVecBinder/4` | `24,552 -> 18,563 +/- 1,022 ns` (`-24.4%`) | `24,212 -> 17,655 +/- 267 ns` (`-27.1%`, `4x` tighter variance; `15/15` sizes improve) |
| `SendVecBinder/4096` | `27,009 -> 20,173 +/- 1,071 ns` (`-25.3%`) | `26,779 -> 19,322 +/- 425 ns` (`-27.8%`) |
| `binder.latency / NormalSchedulerAvg` | `0.0318 -> 0.0286 ms` (`no_sig_diff`) | `0.0320 -> 0.0270 ms` (`-15.6%`, `improved`) |
| `binder.latency / NormalSchedulerMin` | `0.0284 -> 0.0260 ms` (`improved`) | `0.0280 -> 0.0250 +/- 0 ms` (`-10.7%`, `improved`) |
| `binder.latency / FifoScheduler*` | `no_sig_diff` (`0` regressions) | `no_sig_diff` (`0` regressions) |

The single `core.x64-vg` row flagged `regressed` with lending on is
`binder.latency / NormalSchedulerMax`, a single-sample maximum reflecting an
`~11-15 us` tail spike present in both the off and on runs, while
`NormalSchedulerAvg` (`-15.6%`) and `NormalSchedulerMin` (`-10.7%`) both
improve significantly.

On a heterogeneous `arm64` big.LITTLE device across the full-system end-to-end
suites, lending off (`2,676` metrics) shows `2,662` `no_sig_diff`, `1`
statistically significant improvement (`-4.6%` on warm-launch `p95` render CPU,
`0.1736 -> 0.1656 ms`), and `0` runtime workload regressions (aside from one
`+20.6%` memory-profiler tool elapsed-time metric), and lending on (`2,674`
metrics) shows `2,666` `no_sig_diff` and `0` runtime regressions. Trace
inspection (`"sched_swap"` / `scheduler.swap.*`) explains why the full-system
suites remain neutral despite `-27%` Binder microbenchmark gains: critical-path
UI and compositor threads run under Zircon deadline profiles (declined as
`not_fair` by the initial fair-only guard, `~60%` of declines), while strict
capacity-fit/affinity guards and non-swap Binder or Zircon IPC paths account
for the rest (fair-to-fair swaps succeed `~76%` of the time with `99.6%` loan
return). The static `+168 KiB` `eng`
ZBI delta in `fuchsia.bootfs.memory` (`Groups/zircon`, identical with lending
off and on, with `+0 B` across all other `bootfs` groups) comes from the `eng`
build: of the `+180 KiB` loadable delta, `85.6%` (`+158 KiB`) is `eng`-only
in-kernel unit tests (`+97.6 KiB` `UNITTEST` code) and `lk_debug_level=2`
checks and test `.rodata`, while a production `user` release `arm64` kernel
grows by `+23.2 KiB` `.text` and `+26.0 KiB` total loadable (`+28 KiB`
page-aligned ZBI).

## Ergonomics

* **Ordinary futex waits:** callers and servers block in ordinary futex waits
  instead of managing a separate handoff state machine in user space.
* **No wake/wait race:** `zx_futex_swap` wakes one futex and waits on another,
  with a value check, in one system call, using ordinary futex semantics.
* **Unmodified `zx_futex_wake` replies and handle-free returns:** a server that
  keeps working can reply with an ordinary `zx_futex_wake` without a handle to
  the caller and still return any loaned fair activation, while a server that
  replies and waits in `zx_futex_swap` switches straight back to the caller
  using futex wait-queue ownership rather than a caller thread handle.
* **Familiar semantics:** `zx_futex_swap` follows the `FUTEX_SWAP` operation
  proposed for Linux, so code written for that wake-then-wait pattern maps
  directly onto it.

## Backwards Compatibility

All changes are backwards compatible:

* Existing futex operations keep their semantics. Execution lending occurs
  only in `zx_futex_swap`, and it changes only where and on whose fair
  activation the woken thread runs, not which thread is woken.
* `zx_futex_swap` is a new system call introduced in the `@next` vDSO ABI
  (`<zircon/syscalls-next.h>`).
  Distinct swap behaviors, if needed in the future, can be introduced as
  separate system calls rather than through an options bitmask.
* A thread blocked in `zx_futex_swap` reports `ZX_THREAD_STATE_BLOCKED_FUTEX`
  in `ZX_INFO_THREAD`, as in `zx_futex_wait`, and taking part in execution
  lending never changes that state.
* Both forward lending and return placement enforce the woken thread's full
  effective affinity (both hard and soft affinity) and capacity-fit rules,
  never running a thread outside its hard or soft affinity. Work stealing is
  unchanged, and threads that never take part in a swap see no semantic change.

## Security Considerations

* **Futex isolation:** `zx_futex_swap` works only within the caller's futex
  context and checks `new_futex_owner` with the same handle and thread state
  rules as `zx_futex_wait`. A forward handoff lends execution only when the
  head waiter woken from `wake_ptr` in the same futex context is
  `new_futex_owner` (named by a valid thread handle), a blocking return
  switches only when the caller was `wake_ptr`'s futex owner, and a
  non-blocking loan return returns loaned activation only when the waking
  thread holds an active, unrevoked loan from that caller.
* **Always revocable:** the caller and the server keep their own kernel
  stacks, so a timeout, suspend, or `ZX_TASK_KILL` unblocks the caller and
  revokes its inherited priority in constant time, even if an untrusted server
  spins forever in user mode.
* **No new CPU time:** execution lending applies only between fair threads,
  lends only existing fair activation within the one-slice bound without
  minting CPU time, invalidates unreturned loans on non-owner wakes so
  cross-process callers cannot harvest a server's activation across repeated
  cancellations or timeouts, and never grants deadline capacity or bypasses an
  eligible local deadline thread.
* **Affinity:** execution lending enforces the target thread's full effective
  affinity (both hard and soft affinity), never running a thread outside its
  hard affinity, soft affinity, or cpuset.

## Privacy Considerations

This proposal does not collect, store, or transmit any user data and has no
privacy impact.

## Testing

* **Formal verification:** TLA+ models and Verus proofs check the
  `zx_futex_swap` and execution lending state machine (including forward
  lending within effective affinity and capacity fit, direct returns on
  blocking swaps, owner-verified loan returns on non-blocking wakes, mid-loan
  discipline transitions, and synchronous-wake fallbacks), priority
  conservation in priority-inheriting wait queues, cycle rejection, and
  revocation.
* **Kernel unit and integration tests:** Coverage of existing futex cases,
  `zx_futex_swap` validation order, error paths, normal wakeup placement (no
  execution lending or synchronous-wake handoff) when `zx_futex_swap` does not
  block due to an expired deadline or pending suspend, and suspend-restart
  behavior (confirming `ZX_ERR_INTERNAL_INTR_RETRY` resumes as `zx_futex_wait`
  without waking `wake_ptr` twice, including when `new_futex_owner` is closed
  during thread suspension before the resumed `zx_futex_wait`), alongside
  scheduler unit and fairness tests for fair activation lending and return,
  multi-thread CPU-share fairness (confirming a lending caller/server pair
  competing against CPU-bound fair threads on one CPU stays within the
  independent base-weight plus one-slice bound), mid-loan profile and
  discipline changes, capacity-fit and non-demotion guards, and
  return-eligibility invariants.
* **Starnix:** Synchronization and Binder unit tests cover synchronous calls
  and replies and fallback paths for handles, busy pools, and queued commands.
* **Benchmarks:** Three-way futex microbenchmarks (`wake` + `wait`,
  boot-option no-lending swap, and `zx_futex_swap`), plain non-swap syscall,
  futex, channel, and yield microbenchmarks, Starnix Binder latency and
  throughput suites, and full-system boot and application-launch suites measure
  the gains and check that plain paths do not regress under load. On systems
  with asymmetric CPU capacities, comparative runs inspect scheduler traces, the
  handoff and decline counters, and per-CPU residency across low-concurrency
  and saturated workloads.

## Documentation

Documentation will be added in two areas:

* A syscall reference page for `zx_futex_swap`, and an update to the futex
  kernel-object documentation on ownership and execution lending.
* Kernel concept documentation covering execution lending and its scheduler
  design requirements.

## Drawbacks, Alternatives, and Unknowns

`zx_futex_swap` adds one new system call (and its `zx_futex_swap_noretry` vDSO
entry point) to the Zircon `@next` ABI and adds kernel text in the futex,
wait-queue, and scheduler subsystems. On a production `user` release `arm64`
kernel, this adds `+23.2 KiB` `.text`, `+381 B` `.rodata`, `+26.0 KiB` total
loadable (`+28 KiB` page-aligned ZBI), and `+0 B` in the vDSO (`libzircon.so`
fits within existing page padding, or grows by up to a page if padding is
exceeded on another architecture). On the `eng` release `perfcompare` kernel,
`fuchsia.bootfs.memory` (`Groups/zircon`) grows by `+168 KiB` (identical with
lending off and on, with `+0 B` across all other `bootfs` groups) and the `eng`
ELF loadable image grows by `+180 KiB`, of which `85.6%` (`+158 KiB`) is
`eng`-only in-kernel unit tests (`+97.6 KiB` `UNITTEST` code) and
`lk_debug_level=2` checks and test `.rodata`.  Execution lending adds `O(1)`
handoff, loan-return, and pre-selected successor checks on the block, unblock,
and reschedule paths. Building it on Zircon's existing priority-inheriting wait
queues, synchronous-wake placement, and ordinary futex waits bounds that
complexity.

One trade-off and a follow-up area remain:

* **Soft-affinity cpusets and capacity bounds.** When the caller and server lie
  in disjoint soft-affinity cpusets on a heterogeneous system, when the
  server's measured demand does not fit the caller's core, or when the target's
  demand does not fit or is unknown and running on the current CPU would demote
  it from a higher-capacity last CPU, execution lending declines the direct
  handoff so each thread stays within its cpuset and capacity bounds, falling
  back to priority inheritance and synchronous-wake placement.
* **Non-swap Starnix Binder call paths.** Synchronous Binder transactions that
  arrive while commands such as reference-count updates are already queued
  ahead of `BR_TRANSACTION_COMPLETE` on the client thread currently take the
  immediate `zx_futex_wake` + `zx_futex_wait` path rather than staging a
  `zx_futex_swap` on the read wait. Delivering queued reference-count commands
  alongside `BR_TRANSACTION_COMPLETE` in the same read so those calls can also
  use `zx_futex_swap` is a Starnix-internal follow-up that needs no kernel ABI
  change.

Alternatives evaluated during prototyping:

* **A dedicated `zx_thread_loan` system call with a separate loan-blocked
  thread state:** server threads waited in a dedicated state, backed by
  per-thread and per-pool loan queues, and callers targeted them by handle. It
  remains the performance reference for this design. We chose `zx_futex_swap`
  and one shared scheduler mechanism instead, because:
  1. the `*wait_ptr == current_value` check in `zx_futex_swap` resolves the
     wake-versus-wait race atomically with respect to operations on either
     futex, without a sticky per-thread wake bit or userspace retries;
  2. Starnix already blocks threads in futex waits with priority-inheritance
     owners; and
  3. blocking in ordinary futex waits reuses the existing futex wakeup and
     interrupt paths instead of a parallel loan state machine.

  Unlike this design, `zx_thread_loan` checked only hard affinity before
  running a server on the caller's CPU, and its placement also compared core
  speeds to move servers and callers between CPUs.

* **Separate wait-and-switch and wake-and-switch system calls:** the caller
  waits on its futex and switches to the server, and the server wakes the
  caller's futex and switches back to the caller, which it names by thread
  handle. Both designs switch the CPU directly on a call. They differ in four
  ways:
  1. **One system call instead of two.** `zx_futex_swap` serves both
     directions with one set of semantics: a call is a swap that names the
     server as owner, and a reply that waits is a swap from the server.
  2. **Futex wait-queue ownership instead of a reply handle.** Here the forward
     call sets `new_futex_owner` on `wait_ptr`, so a `zx_futex_swap`
     reply by that owner identifies a returning caller from wait-queue
     ownership without a thread handle on the reply (which costs a handle table
     lookup per reply) or extra per-thread links.
  3. **Timeslice.** The alternative switches on reply by yielding, which gives
     up the rest of the replying thread's timeslice. Here the remaining fair
     activation moves with each eligible direct switch and returns on wake.
  4. **Race resolution.** `zx_futex_swap` ties the wake to an address: the
     caller blocks only if `*wait_ptr == current_value`, so a reply that
     arrives first shows up as a changed futex word. The alternative uses a
     per-thread flag not tied to an address, so a wake meant for one futex can
     end the thread's next wait on an unrelated futex.

  Because futex wait queues already track ownership and per-thread scheduler
  state already tracks effective affinity, demand, and last-CPU capacity,
  `zx_futex_swap` replies need neither a thread handle nor separate
  per-CPU loan slots, and other priority-inheriting waits can share the
  same handoff mechanism later.

* **A standalone thread-switch system call:** user space names the callee by
  handle and the kernel switches to it, as in fiber runtimes. We kept the
  handoff on futexes because:
  1. The caller still has to block until the reply, atomically with the switch
     and with a check that the reply has not already arrived. Without an
     address and value to check, an early reply is lost or needs a sticky
     per-thread flag. When user space knows the callee, it passes it as
     `new_futex_owner`, so `zx_futex_swap` acts as a switch with that check
     built in.
  2. Starnix is the Binder driver, so when a looper is waiting, or on a nested
     call or reply, it targets that thread's futex, and `zx_futex_swap` runs it
     in place just as a direct switch would. When every looper in the pool is
     busy, Binder leaves the call on the process queue for whichever looper
     frees up first, rather than committing to one busy looper and leaving the
     caller stuck behind that looper's work. That looper becomes the owner via
     `zx_futex_requeue` when it claims the call, inheriting the caller's
     priority until it replies.
  3. Priority and deadline inheritance, cycle checks, and cleanup on timeout
     or kill already exist in Zircon's priority-inheriting wait queues. A
     separate switch needs its own copy of each, as the `zx_thread_loan`
     prototype did.
  4. Replies do not need to name the caller.
  5. Knowing the callee does not mean the callee is ready. A Binder looper
     marks itself idle in Starnix and drops Starnix's locks before it
     blocks in the kernel. Under load, a caller on another CPU can pick
     the looper in that window, while it is still running on its own CPU.
     A direct switch then has nothing to switch to, so the caller must
     spin, leave a sticky per-thread flag for the looper's next wait, or
     fall back to a separate wake and lose execution lending. With
     `zx_futex_swap`, the caller changes the looper's futex word first.
     If the looper is blocked, the swap wakes it and, when allowed, runs
     it on the caller's CPU. If not, the looper sees the new work or the
     changed word before it sleeps, and the swap still blocks the caller
     with the looper as `new_futex_owner`, so the looper inherits the
     caller's priority. Either way the call is one system call with no
     retry.

  The trade-off is that a direct thread switch can run a callee that is
  runnable on a run queue but not yet waiting. Here that call falls back to
  priority inheritance and synchronous-wake placement.

  The other benefit of a dedicated thread-switch call is that it can be heavily
  optimized to minimize the switching time between threads. In initial testing,
  it could be optimized more aggressively, but it still increases the cost of
  handling the more common cases (such as blocking or taking a lock).

* **A dedicated `zx_tether` kernel object:** a standalone IPC object got
  almost all of its benefit from execution lending and priority inheritance.
  Building execution lending into Zircon's existing synchronization primitives
  avoids a parallel IPC object and the negotiation of extra handles.
* **Lending kernel stacks:** the `zx_tether` prototype also let a waiting
  thread give up its kernel stack. Keeping each thread's own kernel stack
  avoids sharing stacks between threads, unwinding stacks at system call
  exit, and page allocations that can fail on timeout or kill.
* **Other ways to handle Binder replies that do not block:** without
  `TF_DEFER_COMPLETE` (such as `libhwbinder` or replies with extra commands
  queued), a Binder reply does not block in `BC_REPLY`, because user space
  receives `BR_TRANSACTION_COMPLETE` and frees the buffer before the looper's
  next `BINDER_WRITE_READ`. Simply holding back `BR_TRANSACTION_COMPLETE` until
  the next command without user-space opt-in leaves an idle looper counted as
  an executing thread in `libbinder`'s pool accounting, which after a burst
  makes every idle looper look busy and triggers false starvation reports and
  watchdog kills; with `TF_DEFER_COMPLETE` (https://fxrev.dev/1867946),
  `libbinder` opts in explicitly, frees the request buffer before `BC_REPLY`,
  and accounts for the deferred completion, so Starnix can reply and wait in
  one `zx_futex_swap`.

  For the remaining two-ioctl reply paths, we also tried tracking separate
  lender/borrower links under a global lock (which serialized handoffs across
  CPUs), skipping forward lending whenever another CPU was idle (which paid
  cross-CPU wakeups and cold-cache migrations on lightly loaded machines),
  deferring the client's wake until the server's next wait (which created
  priority inversions or held the caller across user-space cleanup), and
  carrying loan state across queued waits with forced same-CPU loan returns
  (which hid the two-ioctl cost in 1-client microbenchmarks but tied the
  scheduler to queued-wait paths and added wakeup delay on multi-core app
  launches). Leaving two-ioctl `BC_REPLY` as an immediate `zx_futex_wake` with
  normal loan-return placement avoids all four problems.

### Future work

The scheduler support in this proposal is not specific to futexes, and other
kernel waits that know which thread will answer can use it later: a
`zx_channel_call` client could lend execution to the server thread that
receives its request and get its CPU back with the reply (paired with a fused
`zx_channel_wait` server call), a thread that queues a port packet and then
blocks could lend execution to the port's next waiting thread, and a thread
that faults on a user-paged VMO could lend its CPU and fair activation (with
priority inheritance) to the pager thread that handles the fault. These
extensions should be built upon the scheduler work in this proposal and not
require extensive scheduling changes.  Instead, that work can be entirely
focused on the adoption and evaluation specific to its domain rather than
investing in further system-wide scheduling enhancements.

**Faster handoffs within this design.** On a same-CPU lending round trip, most
of the kernel work beyond system call entry and exit lies in futex and
wait-queue bookkeeping, generic reschedule accounting, and the context switch
rather than the system call boundary itself. Without changing the model, two
internal optimizations could reduce that per-hop cost further:

* A reschedule fast path for a known successor that skips run-queue
  evaluation and work stealing, charges only runtime, and keeps the armed
  preemption timer while the lent activation continues.
* Skipping the priority-inheritance recomputation when an ownership edge does
  not change between hops.

Reaching the minimal IPC cost of microkernels such as L4 and seL4 would take a
dedicated IPC fast path with constant-time scheduling-context donation, as in
seL4's mixed-criticality scheduling. This proposal does not pursue that,
because Zircon keeps transitive priority inheritance, fair and deadline
bandwidth accounting, energy accounting, and tracing on every switch.

**Opportunistic register payloads.** When a handoff switches the CPU directly
to the woken thread, a few words of payload, such as a small inline message or
a compact RPC header, could move from the caller's registers to the callee's
instead of through a user-memory buffer and copy. Whenever the handoff is
declined, queues, or crosses CPUs, the kernel would fall back to the normal
memory or channel copy, so the payload stays an optimization without new
semantics. This could apply to `zx_futex_swap` and to `zx_channel_call` and
`zx_channel_wait`, and needs its own proposal and measurements.  Lending aside,
this approach may be used anywhere a kernel to user copy could be replaced by
the vDSO unpacking small payloads placed in the `iframe`, such as the
`zx_port_wait` packet.

## Prior Art and References

* Linux `FUTEX_SWAP` and User-Managed Concurrency Groups (UMCG) proposals
  (Oskolkov, [LKML 2020](https://lkml.org/lkml/2020/7/22/1202),
  [LWN 2020](https://lwn.net/Articles/824409/) /
  [LWN 2021](https://lwn.net/Articles/879398/)): `FUTEX_SWAP` proposed
  fusing a single-waiter futex wakeup and futex wait into an atomic syscall
  with a direct same-CPU context switch, and the patch series describes the
  wait, resume, and swap operations that it builds on. `zx_futex_swap` keeps
  this atomic wake-and-wait structure and its semantics, and adds Zircon's
  futex priority inheritance (`new_futex_owner`), lending of the caller's CPU
  and fair activation within the server's effective affinity and capacity fit,
  and return of loaned fair activations on owner replies.
* Mach `thread_switch` (Black et al., 1990) and Mach 3.0 migrating threads
  (Ford & Lepreau, [USENIX 1994][usenix-1994]): Mach introduced `thread_switch`
  to hand a processor and remaining time quantum directly to a target thread.
  `zx_futex_swap` adapts this concept to Zircon's priority-inheritance model and
  futexes while keeping 1-to-1 kernel stacks intact.
* L4 `L4_ThreadSwitch` and seL4 `ReplyRecv` / `ReplyWait` synchronous IPC
  (Liedtke, [SOSP 1993](https://dl.acm.org/doi/10.1145/168619.168633); Lyons
  et al., EuroSys 2018): L4 combined endpoint-mediated synchronous IPC with a
  fused server `ReplyWait` syscall and direct `L4_ThreadSwitch`, mirrored here
  by the call and reply-and-wait forms of `zx_futex_swap`.
* Sun Spring doors and Composite OS (Hamilton & Kougiouris, 1993; Parmer &
  West, 2008; Gadepalli et al., OSDI 2020): Explored synchronous cross-process
  doors, thread migration across component boundaries, and temporal
  capabilities for delegating execution time across domains.
* Linux `/dev/binder`: Android's Binder driver combines synchronous wakeups,
  most-recently-idle thread selection, and per-transaction priority propagation
  to accelerate inter-process RPCs.
* Linux priority-inheritance futexes (`FUTEX_LOCK_PI`): Linux propagates
  transitive priority inheritance across lock ownership chains, the analogue of
  Zircon's priority-inheriting wait queues.

[usenix-1994]: https://www.usenix.org/legacy/publications/library/proceedings/sf94/full_papers/ford.a
