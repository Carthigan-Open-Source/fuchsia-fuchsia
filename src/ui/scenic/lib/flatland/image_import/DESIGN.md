# Flatland image import design

This document is the design contract for asynchronous, prioritized import of
Flatland client images across `//src/ui/scenic/lib/flatland/image_import/` and
the renderer, session, and compositor hooks that cite it. Headers own method
signatures; this file states the cross-object, cross-thread, and cross-frame
rules that no single header can express.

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
- Pending imports run in priority order: images named by a present that no frame
  has used yet go first, then images that frames have used, and never-named
  images last, because a named-but-unused image is what the next frame or a
  waiting present needs soonest. This order is a starting point, not a measured
  optimum: it is one of the scheduling policies that a later requirement keeps
  configurable and measurable, and a better order backed by a trace replaces it
  (#changing).
- The main thread never waits for anything a client controls. A frame waits
  only for imports already under way (at most one GPU job per worker or
  display imports already in flight) and runs any other import it needs itself.
- Every lock main may wait on, in the importer or a renderer, is a `std::mutex`,
  not `std::call_once()` or a condition-variable wait, so main lends its
  deadline to the holder through futex priority inheritance. Current cases: the
  per-image GPU job lock (a frame waiting on a worker's in-flight job) and the
  renderer's per-collection Vulkan properties cache (a worker and main racing on
  a collection's first two images).
- A frame never shows a hole for an image that is still importing.
- A failed GPU import closes the session for both Flatland1 and Flatland2. A
  failed display import is not a client error: the image is composited on the
  GPU instead.
- `ReleaseImage()`, `ReleaseImage2()`, `ReleaseImageImmediately()`, and
  `ReleaseImageImmediately2()` are safe while either import is in flight.
- Scenic's shutdown order does not matter to the importer: `StopOnMain()`
  leaves nothing alive that needs the Vulkan device, and any call arriving
  after it is safe.
- Trusted sessions may present before their images finish importing; untrusted
  sessions wait for both imports, because with `kOptimistic` a frame can reach
  images whose imports have not finished, and must then send and wait for their
  display imports or run their GPU imports inline on main; only trusted sessions
  may add that work to main's frame budget.
- Importing does not add to system-wide CPU over-subscription: by default
  display and GPU imports do not run concurrently, and main runs a GPU import
  only for a frame that needs it or in its idle window.
- Scheduling policies are configurable, and the metrics needed to tune their
  defaults from real workloads exist without a code change.

## Every image is GPU-readable {#gpu-readable}

Scenic must be able to composite any client image on the GPU, because any
frame can fall back to GPU composition: too many layers, an image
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
- A failed GPU import is a client error, but a failed or unsupported display
  import only sends the frame down the GPU path (`#requirements`).

## Ownership and objects {#ownership}

The `:image_import` target provides `ImportedImage`, `ImportedCollection`, and
the two client interfaces, so sessions, the compositor, and renderers depend on
them without pulling in Escher or the importer's implementation. `:impl`
provides `ImageImporterImpl`, which only `App` (and tests) name.

- **`ImportedImage`** (one per client image, shared): owned jointly by the
  session, every published `UberStruct` naming it, and any queued job.
  Holders keep the pointer, so no per-frame or per-present path looks an
  image up by ID. It holds the session's reply dispatcher weakly, so
  unreleased images do not keep a destroyed session's dispatcher alive.
- **`ImportedCollection`** (one per client buffer collection, shared by the
  importer and each live image of it): the renderer's collection slot, the
  sysmem allocation result, and a count of live images.
- **Destructors own nothing.** Either type can drop its last reference on any
  thread; unsampled `GpuImage` slots may be destroyed off main before
  `~ImportedImage()` runs, while sampled `GpuImage` slots and all other Vulkan
  and sysmem resources must be released on main (`#owner-acts`). So those
  resources are released before destruction, and the destructors `FX_CHECK` that
  they were. An image is cleaned up once released with no import in flight; a
  collection is torn down once the client has released it and no live image
  remains.
- **`ImageImporter`** (held by each session; thread-safe) and
  **`EngineImageImporter`** (held by `DisplayCompositor`; main thread only)
  split the importer by caller.

## Renderer contract {#renderer-contract}

`flatland::Renderer` creates the opaque GPU slots that `ImportedCollection`
and `ImportedImage` hold:

- **`CreateGpuCollection()`** (main thread only) binds the sysmem token and
  sets Vulkan constraints. The slot is destroyed on main.
- **`CreateGpuImage()`** (any thread, so GPU imports can run on workers) must
  not touch single-threaded Escher state (`EscherWeakPtr`,
  `ResourceRecycler`); an implementation copies what it needs from Escher on
  main at construction. It checks the image against the collection's buffer
  size and returns an image with memory already bound, so everything that can
  fail happens here.
- **Lazy texture wrap** (main thread only): the first `Render()` that samples
  a `kReady` image wraps it in an Escher texture. Wrapping cannot fail, so GPU
  `kReady` is terminal.
- **Slot destruction:** a sampled slot is destroyed only on main, so Escher's
  recycler can defer destruction until command buffers using it retire. An
  unsampled slot may be destroyed on any thread, because no command buffer
  references it. Some drivers make `vkDestroyImage()` a synchronous GPU round
  trip (hundreds of microseconds), so unsampled slots are destroyed off main
  when possible.

## States and threads {#states}

Each `ImportedImage` tracks independent display and GPU state machines plus
`released` and `allocated` bits:

```
display:  kNotStarted -> kQueued -> kImporting -> kReady | kFailed
          kNotStarted -> kUnsupported                     (GPU-only collection)
gpu:      kNotStarted -> kQueued -> kImporting -> kReady | kFailed
both:     kNotStarted -> kFailed                          (collection failed, bad vmo_index or size)
          any state but kImporting -> kReleased           (cleanup on main)
          kImporting -> kReady | kFailed -> kReleased     (released during in-flight import)
```

A state is terminal once it reaches `kReady`, `kFailed`, or `kUnsupported`;
after that, only main-thread cleanup changes it to `kReleased`.

### Single atomic word {#one-word}

Both `ImportState`s and both bits (`released`, `allocated`) are packed into
one 32-bit atomic word, updated only by full-word compare-and-swap loops that
recompute the transition decision on every retry. No thread decides an action
from two separate atomic loads. A new state or bit must fit in the word; if it
cannot, redesign this rule rather than add a second atomic that decisions read
alongside it.

Results written once (the GPU slot or error) are stored
before the release-ordered CAS that publishes the terminal state, and read
after an acquire load of the word. The frame stamp is a separate
relaxed atomic: a stale stamp only reorders background queues and never
affects state. The state word and the frame stamp share their own cache line:
they are the only fields written from several threads, and presents, frames, and
the job picker read them together, so one line transfer serves both. Keeping
them apart from the cold fields and main's per-frame counters means writes to
the atomics do not evict what main reads every frame.

### Swapping thread acts {#owner-acts}

The thread whose compare-and-swap first makes a condition true owns the
resulting side effect:

| Condition first made true by CAS | Action owned by the swapping thread |
|---|---|
| Side enters `kImporting` | Execute that display or GPU import |
| Side becomes terminal, or `allocated` becomes true | Resolve any `PendingEntry` waiters satisfied by the new word |
| GPU enters `kReady` or `kFailed` | If `kFailed`, post `on_failure_` to the image's reply dispatcher, even if `released`; otherwise drop it |
| `released` is true and neither side is `kImporting` | Run or post main-thread cleanup (never inline inside a frame) |

| Transition | Permitted thread |
|---|---|
| `kNotStarted -> kQueued`, `kUnsupported`, or `kFailed`; `allocated` bit set | Creating thread in `ImportImage()` or main in the allocation handler |
| `kQueued -> kImporting` (display) | Main thread |
| `kImporting -> kReady` or `kFailed` (display) | Coordinator reply loop thread (main, or dedicated display reply thread) |
| `kQueued -> kImporting` (GPU) | GPU worker thread, or main thread |
| `kImporting -> kReady` or `kFailed` (GPU) | Thread that transitioned GPU to `kImporting` |
| `released` bit set | Any thread in `ReleaseImage()` |
| Any non-`kImporting` state `-> kReleased` | Main thread in cleanup or `StopOnMain()` |
| Frame stamp relaxed store | Session thread in `SignalWhenReady()` or main thread in `OnFrameCommitted()` |

Once a side reaches `kReady`, only main-thread cleanup (which never runs
inside a frame) can change it to `kReleased`. A main-thread frame reader that
observes `kReady` may therefore read `tiling_type()` or `gpu_image()` for the
remainder of the frame without further synchronization. For images a frame
references, `released` also remains stable throughout the frame: immediate
releases run on the main thread (and cannot interrupt an active frame), and all
other client releases are fence-gated until no frame references the image.

## Not yet in the tree {#pending}

This section lists parts not yet implemented in the tree; it is deleted by the
CL that lands the last of them. The following parts land in subsequent CLs under
[fxb/580156981](https://fxbug.dev/580156981):

- `:impl` (`ImageImporterImpl`): lock order,
  asynchronous collection registration, coordinator reply loop handling,
  three-class priority queues, `RunDispatcher()`, configuration policy
  parsing, `StopOnMain()`, and importer-level Inspect/trace telemetry.
- Session, engine, and app cutover: `Flatland` session wiring (`kOptimistic`
  on main for trusted sessions, `kWaitForImports` for untrusted), the 5-step
  `DisplayCompositor::RenderFrame()` protocol, structured config routing, and
  removal of `DisplayCompositor::lock_` and legacy client-image maps.
