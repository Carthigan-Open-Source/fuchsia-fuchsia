# Flatland image import design

This document is the design contract for asynchronous, prioritized import of
Flatland client images across `//src/ui/scenic/lib/flatland/image_import/` and
the other Scenic files that cite this document (files outside Scenic, such as
product assembly's UI config schema, are kept in step via `LINT.ThenChange`).
Headers own method signatures; this file states the cross-object, cross-thread,
and cross-frame rules that no single header can express.

## Changing this code {#changing}

1. A change that contradicts a rule here amends the rule in the same CL, and
   the amended text names the fact that changed (a measurement, a bug, or an
   API change). The commit message says what the old rule was.
2. A change this document is silent about needs no amendment. If it adds a
   rule others must keep (a lock, a thread restriction, or a state), add the
   rule here.
3. Code cites this document by stable anchor (`DESIGN.md#states`). Removing or
   renaming an anchor means updating every citation in the same CL.

## Requirements {#requirements}

- Session threads handle `CreateImage()` and `CreateImage2()` without
  blocking: no Vulkan call and no display coordinator round trip runs on a
  session thread. Both calls stay one-way, and a client may present an image
  right after creating it.
- Pending imports run in priority order (`#priority`): images named by a
  present that no frame has used yet go first, then images that frames have
  used, and never-named images last, because a named-but-unused image is what
  the next frame or a waiting present needs soonest. This order is a starting
  point, not a measured optimum: it is one of the scheduling policies that a
  later requirement keeps configurable and measurable, and a better order
  backed by a trace replaces it (#changing).
- The main thread never waits for anything a client controls. A frame waits
  only for imports already under way (at most one GPU job per worker or
  display `ImportImage()` calls already made) and runs any other import it
  needs itself (executing GPU imports inline, or sending missing display
  `ImportImage()` calls and awaiting their replies).
- Scenic's main thread runs under a Zircon deadline scheduling profile, so
  every lock it may wait on (in the importer or a renderer) must be a
  `std::mutex` (not `std::call_once()`), so Zircon futex priority inheritance
  lends that deadline profile to the lock holder (`#lock-order`). The main
  thread does not perform condition-variable waits except on
  `display_import_done_` when the optional `display_reply_thread` is enabled
  (that thread carries its own deadline role). `#lock-order` lists all locks.
- A frame never shows a hole for an image that is still importing.
- Client-contract import errors close the session, while backend GPU import
  failures (`kGpuImportFailed`) and display import failures are non-fatal
  (`#readiness`).
- Image release is safe while either import is in flight.
- Aside from keeping `reply_loop` running until `StopOnMain()` returns
  (`#cleanup-on-main`) and keeping `sysmem_allocator` alive while an uncanceled
  `ImportBufferCollection()` promise awaits async sysmem `Sync()`
  ([fxb/583950650](https://fxbug.dev/583950650)), Scenic's shutdown order does
  not matter: `StopOnMain()` leaves nothing alive that needs the Vulkan device,
  and calls after it are safe.
- Trusted sessions may present before imports finish; untrusted sessions wait
  for both imports so they cannot add import work to the main thread's frame
  budget (`#readiness`).
- By default, display and GPU imports do not run concurrently, and the main
  thread runs a GPU import only for a frame that needs it or in its idle window
  (`#dispatcher`, `#trusted-on-main`).
- Scheduling policies are configurable and measurable without a code change
  (`#config`, `#metrics`).
- While no import is in flight or eligible, main-thread frames and vsyncs take
  none of the importer's mutexes (`#no-blocking-under-locks`).

## Every image is GPU-readable {#gpu-readable}

Scenic must be able to composite any client image on the GPU, because any
frame can fall back to GPU composition (`#frame`): too many layers, an image
the display cannot scan out, a layout the coordinator rejects, or a failed
display import. So `ImportBufferCollection()` binds the renderer's Vulkan
constraints to a plain duplicate of the client's token, and sysmem must
satisfy them or fail the collection. Display constraints are only a
preference: when direct-to-display is enabled, they go on a prunable branch of
a sysmem token group, so if they cannot be met together with Vulkan's, sysmem
prunes the display branch instead of failing the collection.

This one choice shapes the rest of the design:

- An allocated collection is either `kDisplayCapable` (the display branch was
  kept) or `kGpuOnly` (it was pruned). No collection is display-only.
- Every allocated image gets a GPU import (`gpu: kNotStarted -> kQueued`).
  Only images in `kDisplayCapable` collections also get a display import; in
  `kGpuOnly` collections, display becomes `kUnsupported`.
- A failed or unsupported display import is never fatal; it simply sends the
  frame down the GPU path.
- Client-contract import errors close the session, whereas runtime GPU import
  failures (e.g., weak sysmem VMOs dropped before deferred GPU import runs) are
  non-fatal and omit the layer on GPU fallback (`#readiness`).

## Ownership and objects {#ownership}

The `:image_import` target provides `ImportedImage`, `ImportedCollection`, and
the two client interfaces, so sessions, the compositor, and renderers depend on
them without pulling in Escher or the importer's implementation. `:impl`
provides `ImageImporterImpl`, which only `App` (and tests) name.
`:oplock_participant` (visible only to `image_import` and `renderer`) provides
`OplockParticipant`, a main-thread-only owner of a single sysmem
constraints-oplock revocation eventpair shared by `ImageImporterImpl` and
`VkRenderer`.

- **`ImportedImage`** (one per client image, shared): owned jointly by the
  importer's registry until main-thread cleanup, the session, every published
  `UberStruct` naming it, and any queued job or in-flight reply. Holders keep
  the pointer, so no per-frame or per-present path looks an image up by ID. It
  holds the session's reply dispatcher weakly, so unreleased images do not
  keep a destroyed session's dispatcher alive.
- **`UberStruct` ownership exception:** `UberStructLayer::ImageModeProperties`
  holds a `std::shared_ptr<ImportedImage>` as the single exception to
  `UberStruct`'s no-external-resources rule. The engine reads only atomics and
  once-written results through it, and the frame's `UberStruct` snapshot keeps
  the image alive, so resolved layers borrow raw `ImportedImage*` for the
  frame. When a resolved layer outlives its `UberStruct` snapshot (as in screen
  capture), its borrowed `ImportedImage*` pointer stays valid only until the
  caller yields the main loop, because image cleanup runs only in main-loop
  tasks. By contrast, after adding per-layer damage hints on
  `ResolvedLayer::ImageContent`, `hint_damage_rects` spans borrow directly from
  the live `UberStruct` arena (`UberStruct::resource_`) and have a stricter
  snapshot lifetime: they are invalidated immediately when the snapshot's
  `UberStruct` is dropped or replaced synchronously by
  `UberStructSystem::UpdateInstances()`, `ForceUpdateAllSessions()`, or
  `RemoveSession()`.
- **`ImportedCollection`** (one per client buffer collection, shared by the
  importer and each live image of it): the renderer's collection slot, the
  sysmem allocation result, and a count of live images.
- **Destructors own nothing.** Either type can drop its last reference on any
  thread; unsampled `GpuImage` slots may be destroyed off the main thread before
  `~ImportedImage()` runs, while sampled `GpuImage` slots and all other Vulkan
  and sysmem resources must be released on the main thread (`#cleanup-on-main`). So those
  resources are released before destruction, and the destructors `FX_CHECK` that
  they were. An image is cleaned up once released with no import in flight; a
  collection is torn down once the client has released it and no live image
  remains.
- **`ImageImporter`** (held by each session; thread-safe) and
  **`EngineImageImporter`** (held by `DisplayCompositor`; main thread only)
  split the importer by caller.
- **`ImageImporterImpl`** implements both interfaces and
  `allocation::BufferCollectionImporter` for client images. `App` owns it by
  concrete type for construction, registration, per-frame `OnCpuWorkDone()`,
  and shutdown, and hands it out elsewhere only through the interfaces.

## Renderer contract {#renderer-contract}

`flatland::Renderer` creates the opaque GPU slots that `ImportedCollection`
and `ImportedImage` hold:

- **`CreateGpuCollection()`** binds the sysmem token and sets Vulkan
  constraints. Currently main-thread only (matching `Allocator`), though nothing
  fundamental prevents moving collection creation/destruction off the main
  thread if registration becomes a bottleneck; doing so would also require
  synchronizing or moving `VkRenderer`'s main-thread-only `OplockParticipant`.
- **`CreateGpuImage()`** (any thread, so GPU imports can run on workers) must
  not touch single-threaded Escher state (`EscherWeakPtr`,
  `ResourceRecycler`); an implementation copies what it needs from Escher on the
  main thread at construction. It returns an image with memory already bound, so
  everything that can fail happens here.
- **Lazy texture wrap** (main thread only): the first `Render()` that samples
  a `kReady` image wraps it in an Escher texture. Wrapping cannot fail, so GPU
  `kReady` is terminal.
- **Slot destruction:** a sampled slot is destroyed only on the main thread, so
  Escher's recycler can defer destruction until command buffers using it retire.
  An unsampled slot may be destroyed on any thread, because no command buffer
  references it. Some drivers make `vkDestroyImage()` a synchronous GPU round
  trip (hundreds of microseconds), so unsampled slots are destroyed off the main
  thread when possible.

## States and threads {#states}

Each `ImportedImage` tracks independent display and GPU state machines plus
`released` and `allocated` bits:

```
display:  kNotStarted -> kQueued -> kImporting -> kReady | kFailed
          kNotStarted -> kUnsupported                     (GPU-only collection)
gpu:      kNotStarted -> kQueued -> kImporting -> kReady | kFailed
both:     kNotStarted -> kFailed                          (unknown/failed collection, bad vmo_index or size, or post-stop kStopped)
          any state but kImporting -> kReleased           (cleanup on main)
          kImporting -> kReady | kFailed -> kReleased     (released during in-flight import)
```

A state is terminal once it reaches `kReady`, `kFailed`, or `kUnsupported`;
after that, only main-thread cleanup changes it to `kReleased`. Each `kQueued`
side represents a pending import job waiting in the importer's display or GPU
queue (`#dispatcher`).

### Single atomic word {#one-word}

Both `ImportState`s and both bits (`released`, `allocated`) are packed into
one 32-bit atomic word, updated only by full-word compare-and-swap loops that
recompute the transition decision on every retry. No thread decides an action
from two separate atomic loads. A new state or bit must fit in the word; if it
cannot, redesign this rule rather than add a second atomic that decisions read
alongside it.

Results written once (the GPU slot or error, readiness latencies) are stored
before the release-ordered CAS that publishes the terminal state, and read
after an acquire load of the word. The frame stamp (`#priority`) is a separate
relaxed atomic: a stale stamp only reorders background queues and never
affects state.

### Winning CAS thread owns the side effect {#owner-acts}

Threads race lock-free on the atomic word (`#one-word`) rather than taking a
mutex to coordinate ownership. The thread whose compare-and-swap first makes a
condition true is the sole owner of its side effect; losing threads do nothing
and take no locks:

| Condition first made true by CAS | Side effect owned by the winning thread |
|---|---|
| Side enters `kImporting` | Execute that display or GPU import |
| Side becomes terminal, `allocated` becomes true, or cleanup transitions to `kReleased` | Resolve any `PendingEntry` waiters satisfied by the new word |
| GPU enters `kReady` or `kFailed` | If `kFailed` (other than post-stop `kStopped`, which fails silently so shutdown does not emit spurious session errors), post `on_failure_` to the image's reply dispatcher, even if `released`; otherwise drop it |
| `released` is true and neither side is `kImporting` | Run or post main-thread cleanup (never inline inside a frame) |

| Transition | Permitted thread |
|---|---|
| `kNotStarted -> kQueued`, `kUnsupported`, or `kFailed`; `allocated` bit set | Creating thread in `ImportImage()` or main thread in the allocation handler |
| `kQueued -> kImporting` (display) | Main thread |
| `kImporting -> kReady` or `kFailed` (display) | Coordinator reply loop thread (main thread, or dedicated display reply thread), or main thread synchronously if the coordinator channel is unavailable |
| `kQueued -> kImporting` (GPU) | GPU worker thread, or main thread |
| `kImporting -> kReady` or `kFailed` (GPU) | Thread that transitioned GPU to `kImporting` |
| `released` bit set | Any thread in `ReleaseImage()`, or during shutdown in post-stop `ImportImage()` / `CleanUp()` (`StopOnMain()`) |
| Any non-`kImporting` state `-> kReleased` | Main thread in cleanup or `StopOnMain()` |
| Frame stamp relaxed store | Session thread in `SignalWhenReady()` or main thread in `OnFrameCommitted()` |

Once a side reaches `kReady`, only main-thread cleanup (which never runs
inside a frame) can change it to `kReleased`. A main-thread frame reader that
observes a side's `kReady` may therefore read that side's payload for the
remainder of the frame without further synchronization (see header preconditions
on `ImportedImage` and `ImportedCollection`). For images a frame references, `released` also remains stable
throughout the frame: immediate releases run on the main thread (and cannot
interrupt an active frame), and all other client releases are fence-gated until
no frame references the image.

### Lock order and priority inheritance {#lock-order}

Because Scenic's main thread runs under a Zircon deadline scheduling profile,
every lock it may wait on is a `std::mutex` (`#requirements`) so futex priority
inheritance applies. Locks are acquired in this order, never in reverse:

1. `ImportedImage::gpu_run_mutex_` (per image): held across a whole GPU import
   job, so the main thread waiting for that image in
   `PrepareForGpuComposition()` lends its deadline to the thread running it.
2. `VkGpuCollection::properties_mutex` (per collection): never acquires
   importer locks.
3. `ImageImporterImpl::collections_mutex_`
4. `ImageImporterImpl::queue_mutex_`
5. `ImageImporterImpl::pending_signal_mutex_`
6. `ImageImporterImpl::MainDispatcherGate::mutex`: leaf lock guarding off-main
   `async::PostTask()` onto `main_dispatcher_` against main-loop teardown;
   always acquired alone and never nested with locks 1-5.

A thread holding `gpu_run_mutex_` releases it right after the terminal CAS,
before taking `queue_mutex_` or `pending_signal_mutex_`. The main thread waits
on a GPU import only through `gpu_run_mutex_`, so priority inheritance lends its
deadline to a worker that a frame catches mid-import. That helps only once a
frame is already waiting, so GPU workers also run under a bounded deadline role
of their own: background imports then make progress under fair-scheduled load,
finishing before frames need them and without starving presents that wait on
readiness events, while the cap keeps a burst of imports from starving the main
thread. The main thread waits on the optional display reply thread through
`display_import_done_`, which priority inheritance does not cross, so that
thread has a deadline role too. Both roles' budgets are placeholders until
traces of the threads' CPU time size them (`core.profiles`).

### Short, non-blocking critical sections {#no-blocking-under-locks}

Nothing under `collections_mutex_`, `queue_mutex_`, or `pending_signal_mutex_`
blocks on a FIDL round trip, Vulkan call, or kernel event. Two
condition-variable waits use these locks, and both release their lock while
waiting: GPU workers idling on `gpu_queue_nonempty_` (`queue_mutex_`), and the
main thread waiting for display replies on the reply thread
(`pending_signal_mutex_`).

Critical sections are bounded by the images of one present, one frame, or one
collection's waiting list. Queue operations scan linearly (`O(queued jobs)`),
which is cheap while queued imports stay small (if workloads ever accumulate
many live never-shown images alongside active import bursts, the queues would
need a different structure). Two exceptions walk every live image under
`collections_mutex_` alone: the lazy Inspect callback (runs on the main thread
only when Inspect is read, never on a frame or import path) and `StopOnMain()`,
which snapshots live objects after joining workers and tears them down after
releasing the lock.

The main thread checks lock-free atomic eligibility counts before taking
`queue_mutex_`, so steady-state frames take no importer mutex even when
never-shown images sit queued (only cleanup still takes `queue_mutex_` while
stale entries remain to prune). Per-frame Inspect counters and wait histograms
accumulate in memory and publish lazily, keeping steady-state frames free of
Inspect locks.

### Main-thread cleanup and teardown {#cleanup-on-main}

Vulkan and sysmem teardown for images and collections runs on the main thread,
and never inside a frame, so a frame's `kReady` images stay valid
(`#owner-acts`) and Escher's single-threaded state is touched only on the main
thread.

- **Sysmem participants:** a collection registers zero-constraint sysmem
  participants to learn when allocation finishes. Each releases its channel as
  soon as allocation completes (or at teardown), so closing it never makes
  sysmem fail the client's collection.
- **Image cleanup:** the importer's registry keeps every image alive until the
  main thread has cleaned it up, so the last reference never drops before
  cleanup (`#ownership`). Cleanup runs inline when the release happens on the
  main thread with no import in flight; otherwise the releasing thread, worker,
  or reply handler posts it to `main_dispatcher_`, even when the main thread is
  pumping the reply loop inside a frame.
- **`StopOnMain()`:** requires the reply loop to still be running, because it
  waits for in-flight display imports. It stops new work, joins workers,
  drains display replies, resets `ImageImporterImpl`'s `OplockParticipant`
  (revokes opted-in oplocks), and cleans up every image and collection, leaving
  nothing that needs the Vulkan device or calls back into the importer.
- **Off-main-thread GPU image destruction:** cleanup hands unsampled GPU slots
  (`#renderer-contract`) to the GPU workers, which destroy them only when no
  GPU import is eligible, so reaping never delays an import that could start
  (though one that becomes eligible mid-destroy waits for it). With no
  workers, or once `StopOnMain()` has begun, the main thread destroys them
  inline. Collection teardown does not wait for reaping: Vulkan images and
  memory may outlive the buffer collection they came from, as sampled slots
  already do through Escher's recycler.

### Trusted sessions on the main thread {#trusted-on-main}

- **Main-thread binding requirement:** Trusted sessions run on the main thread,
  and binding a trusted session elsewhere is fatal (`Flatland::Bind()`). This
  requirement exists specifically for `ReleaseImageImmediately2()` (the sole
  immediate-release API after the classic Flatland1 equivalent was removed):
  because that trusted call is not fence-gated, an already-published
  `UberStruct` may still name an image it releases, and keeping trusted
  sessions on the main thread guarantees no immediate release can set `released`
  while `RenderFrame()` is executing. Running trusted sessions on the main
  thread is also why it runs GPU jobs only for frames that need them, or one at
  a time in its idle window when there are no workers: an inline GPU job would
  delay incoming `schedule_asap` presents.
- **If `ReleaseImageImmediately2()` is removed:** Removing it makes every
  release fence-gated, so the frame's released-layer drop can become an
  `FX_CHECK`, the trusted-session main-thread check and the code comments that
  depend on it can go, and the Composer HAL's session can move to its own
  thread. `released` stays, for release during an in-flight import.

## Frame protocol {#frame}

Because trusted (`kOptimistic`) sessions can present before imports finish
(`#readiness`) and a frame never shows a hole for an importing image
(`#requirements`), the main thread must be able to synchronously finish every
import the current frame needs (either display imports for a direct-to-display
frame, or GPU imports on fallback). Because the two paths need different
imports, `DisplayCompositor` collaborates with `CoordinatorProxy` first (layer
capacity, collection capability, and imageless layout validation) to decide
which path the frame will take, and only then blocks to finish that path's
imports (sending and awaiting display imports, or waiting on `gpu_run_mutex_`
and running unclaimed GPU jobs inline).

`DisplayCompositor` runs only on the main thread, without locks. Its
decisions, in order:

- **Drop released layers once, at the start.** At the start of `RenderFrame()`
  (and when preparing layers for screen capture), the compositor drops every
  layer whose image is `released()`, before choosing a composition path. One
  read suffices because trusted sessions run on the main thread
  (`#trusted-on-main`), every other release is fence-gated, and nothing inside
  `RenderFrame()` runs main-loop tasks (it pumps the reply loop instead, and
  reply-triggered cleanup is posted to the main thread).
- **Deduplicate once.** `RenderFrame()` deduplicates images across the
  remaining layers once. The importer's frame methods require unique images,
  so a shared image is checked, waited on, and counted once per frame.
- **Try direct to display, cheapest checks first:**
  1. Skip it when configuration forces GPU composition.
  2. Check hardware layer capacity before touching coordinator draft state or
     waiting on imports.
  3. Check display import states (`CheckDisplayStates()`) without sending
     imports. Fall back if any image is GPU-only or failed, or if its
     collection is not yet known to be display-capable, so every collection's
     tiling is known in the next step.
  4. Validate the layout without images
     (`CoordinatorProxy::ValidateDraftLayout()`, usually from cache:
     `src/ui/scenic/lib/display/coordinator_proxy/DESIGN.md#cache`) before
     waiting on any display import, so a rejected layout costs no import wait.
  5. Send missing display imports and wait, with no deadline, until every
     image's display import finishes (a display import does not depend on the
     client). On failure, discard the validated layout and fall back to GPU;
     on success, bind images and commit.
- **GPU fallback.** The main thread waits for a GPU import only through its
  `gpu_run_mutex_` (`#lock-order`) and runs unclaimed jobs itself. The renderer
  omits and counts layers whose GPU import failed, and never samples a released
  image, even one still GPU `kReady`.
- **Report every frame and config latch.** `DisplayCompositor` calls
  `BeginFrame()` at the start of each frame to reset per-frame wait
  accumulators, and reports every committed frame's outcome and images to
  `OnFrameCommitted()`, which drives priority and prediction. `App` calls
  `OnCpuWorkDone()` after every rendered or skipped frame to clear deferral on
  skips and schedule eligible background imports. Every config latch is
  forwarded to `OnDisplayConfigLatched()`, even a repeated stamp, so
  undisplayed-frame deferrals and frame-blocked counters end. VSync ticks are
  not forwarded; since the switch to split `OnVsync2` / `OnConfigLatched`
  events, a steady scene delivers no events to the importer, so a lazily armed
  one-shot timer is the sole idle detector (`idle_after` after the last
  committed frame).

## Priority {#priority}

Each image carries a frame stamp: zero until a present names it, then the
frame that present targets (flagged as named by a present), then the last
frame that used it while an import is unfinished. Jobs fall into three
classes, highest priority first:

1. **Named by an unapplied or current present.** A `kWaitForImports` image
   keeps both its jobs here until both finish. A `kOptimistic` image keeps
   only the job of the predicted next-frame kind here, and only until its
   target frame passes.
   - **Optimistic first, without aging:** within the class, `kOptimistic` jobs
     (newest frame first) strictly outrank `kWaitForImports` jobs (oldest
     first), so untrusted background presents never add latency to Composer
     HAL frames. The cost: a sustained trusted stream delays untrusted
     presents, which wait for their imports.
   - **Passive expiry:** an optimistic layer culled by clipping or occlusion
     never appears in a frame report, so nothing clears its flag. Comparing
     its target frame at pop time drops it to class 2 once that frame passes,
     with no per-frame work.
2. **Used by a frame, or optimistic and expired or not predicted.**
   Current-frame (and next-frame non-predicted optimistic) images first, then
   off-screen images in `off_screen_order`, then `kOptimistic` before
   `kWaitForImports`.
3. **Never named.** `kOptimistic` before `kWaitForImports`. Whether these run
   in the background at all is `never_shown_imports`.

Ties break by creation order.

## Readiness policy and failure {#readiness}

- **`kWaitForImports` (untrusted sessions):** a present waits until both
  imports are terminal, so an untrusted client cannot push its imports onto the
  main thread during frames.
- **`kOptimistic` (trusted sessions):** a present waits only until the image's
  collection has allocated (or its GPU import has failed), so no frame meets
  an unallocated collection, while frames finish any remaining import on
  demand.
- **Failure:** terminal failures (`kFailed`, `kReleased`) satisfy the wait
  like success, so a failed import never stalls a session's `FenceQueue`.
  Client-contract errors close the session (`#requirements`), and an untrusted
  present that reaches one closes the session itself without waiting for the
  posted `on_failure`, so presents queued behind it never publish.
  `kGpuImportFailed` is non-fatal for both trusted and untrusted sessions
  (clients using weak sysmem tokens may drop strong VMOs after `present_fence`
  before deferred GPU import runs;
  [fxb/590424391](https://fxbug.dev/590424391)): the session and image remain
  alive for direct-to-display scanout, and if GPU composition needs the layer,
  the renderer omits it and reports it to `OmittedLayerTracker` (which surfaces
  `UNHEALTHY` in `HealthInspector` over its recent-frame window). A failed
  display import is also non-fatal: the image is composited on the GPU instead.

## Dispatcher and configuration {#dispatcher}

- **Reply loop:** `CoordinatorProxy` calls are made on the main thread, but its
  FIDL client is bound to `reply_loop`. The owner's `reply_loop` outlives the
  proxy's FIDL client, because the client's teardown and any canceled reply run
  on it, and keeps running through all frame methods and `StopOnMain()`
  (`#cleanup-on-main`). The main thread can then wait for display replies inside
  a frame without running unrelated main-loop tasks, which is why
  reply-triggered cleanup is posted to the main thread. Replies run either on
  the main thread (pumping `reply_loop` whenever the coordinator channel is
  readable) or, with `display_reply_thread`, on a dedicated thread that notifies
  the main thread when an import completes. The thread costs a deadline role but
  removes the delay of replies waiting for the main thread (`#metrics`).
- **Interleaving (`import_kinds`):** by default display and GPU jobs do not
  run concurrently, to avoid CPU over-subscription. The main thread compares
  each queue's best eligible job by priority class (breaking ties in favor of
  the predicted next-frame kind) and switches kinds only once no job of the
  active kind is in flight. Prediction uses the last frame's outcome plus a
  one-shot hint set once a present naming a GPU-only image finishes waiting for
  its imports (a still-waiting present does not set it, so a fence-blocked
  present cannot demote another session's display imports or lose its hint
  early). A higher- or tied-class display job holds off GPU workers even while
  deferred below, so a multi-millisecond GPU job cannot delay that display
  import once deferral ends; lower-priority display jobs do not block GPU work.
- **Pacing the main thread's idle window:** idle-window display `ImportImage()`
  calls are capped (`display_import_cap`) and deferred after each frame until
  that frame is displayed (next bullet). While a wakeup is scheduled, the main
  thread starts an idle-window job only if its predicted duration (a median of
  recent samples, seeded pessimistically until samples arrive) fits before the
  wakeup with margin, and retries a job it deferred once that wakeup passes. The
  dispatcher runs only as its own posted main-loop task, never inside a frame or
  another component's callback: the frame scheduler's wakeup is accurate only
  between tasks, and presents that arrived meanwhile must run first so they can
  move the wakeup earlier. For the same reason, with no GPU workers the main
  thread runs at most one GPU job per task.
- **Deferring display calls until the frame is displayed:** the display
  coordinator serves every client, vsync, and render fence on one dispatcher
  and calls the engine's `ImportImage()` synchronously, so each display
  `ImportImage()` call stalls the whole coordinator while the engine imports
  (about 1 ms in traces). After each committed frame, the main thread therefore
  defers idle-window `ImportImage()` calls until `OnDisplayConfigLatched()`
  reports that frame's config stamp as displayed. Before then, an import can
  delay a GPU-composited frame's `SubmitConfig()`, which waits for the render
  fence, or the config latch in which Scenic signals clients' release fences.
  The deferral
  also ends at the frame's target presentation time plus one vsync interval, so
  a dark display cannot defer calls forever, and at once when a frame is
  skipped. A frame's own `ImportImage()` calls are never deferred: it waits for
  their replies before committing.

### Configuration fields and policy string {#config}

Each knob controls a tradeoff that depends on the product's hardware and
workload. The `image_import_policy` keys, values, and defaults are documented
with the structured config in `src/ui/scenic/bin/meta/config.shard.cml`; every
other copy of the grammar is tied to it by a `LINT.IfChange` block, so adding or
changing a key updates all of them. A new knob adds a row here saying what it
trades.

| `Config` field | Structured config source | Trades |
|---|---|---|
| `enable_direct_to_display` | `display_composition` | Display scanout of client images vs. always compositing on the GPU, with no display imports |
| `worker_pool_size` | `image_import_workers` | GPU import throughput vs. threads competing for CPU (`0` runs GPU imports in main's idle window) |
| `import_kinds` | `image_import_policy` | CPU contention vs. import latency |
| `off_screen_order` | `image_import_policy` | Which off-screen images are ready first if shown again |
| `never_shown_imports` | `image_import_policy` | Background CPU vs. latency when a never-presented image is first shown |
| `idle_after` | `image_import_policy` | How soon after the last frame `when_idle` work may start |
| `display_import_cap` | `image_import_policy` | Idle-window display import throughput vs. coordinator work in flight when a frame starts |
| `display_reply_thread` | `image_import_policy` | Reply-handling delay on main vs. an extra deadline thread |

The policy string is parsed once at startup and any malformed string is fatal.
Product assembly exposes typed optional fields and formats whichever are set
into the `image_import_policy` string, so invalid product configurations fail at
schema deserialization instead of Scenic's boot. Scenic's parser tests
(`kPolicyTestCases` in `tests/image_importer_impl_unittest.cc`) and assembly's
formatter tests (`ui.rs`) use the same policy strings, kept in sync with
`LINT.IfChange`; a new policy key or value adds cases to both.

## Tracing and Inspect {#metrics}

- Inspect shows, without a trace, whether import is healthy and how the
  policies perform: the resolved config, live counts (images, bytes, queued
  and in-flight jobs), failure and wasted-import counts, prediction accuracy,
  and histograms of time frames spent blocked on imports. These are what
  policy defaults are tuned against (`#config`).
- Traces show each image's life and every frame-path wait: one flow per image
  from `ImportImage()` through readiness and first use to cleanup (ending with
  a summary of its cost and use), and a slice for every wait in a frame
  method.
- Every Vulkan and FIDL call on the import, wrap, and release paths has its
  own `TRACE_DURATION`, so per-driver costs can be read directly from traces.
- A counter that marks a per-frame cost (`ImageImporter::FrameBlockedUs`) is
  zeroed at the next config latch, so each nonzero sample marks only the frame
  it delayed.
- New functionality that adds a frame-path wait or scheduling decision adds a
  trace signal; a new queue or resource lifetime adds an Inspect count; a new
  policy knob adds a metric that shows whether its setting helps.
