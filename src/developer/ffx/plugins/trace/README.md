# ffx trace

`ffx trace` records traces on a target. See
[Record traces](/docs/development/tools/ffx/workflows/record-traces.md).

# ffx trace dump

`ffx trace dump` inspects a trace file on the host, without a target. It has four
subcommands: `data`, `check`, `category-stats` and `fidl`. The code is in
[src/dump.rs](src/dump.rs) and [src/dump/](src/dump/).

`check` reads raw, zstd- or gzip-compressed traces, or stdin. `data`, `category-stats` and
`fidl` read only a raw .fxt file.

With `ffx --machine json`, each subcommand writes JSON instead of text: `data` writes one
`{"offset": ..., "record": ...}` object per line, `category-stats` and `fidl` write an
object with their results (`categories` or `messages`) and any parse `warnings`, and
`check` writes its report. `record` is the record's Rust `Debug` text, for
people to read; it isn't a stable format. With `--machine json-pretty`, the `data`
objects aren't separated by newlines. `--machine raw` writes the normal text output.
Parse warnings go to stderr. Errors, including the first invalid record with
`data --strict`, are reported by `ffx` and exit with a nonzero status.

## Locating invalid records

```
# e.g. to locate invalid records in a trace
ffx trace dump data trace.fxt --strict
...
...
0x0d9ffb40: Event(EventRecord { provider: Some(Provider { id: 61, name: "starnix_kernel.cm" }), timestamp: 935523250156, process: ProcessKoid(46458), thread: ThreadKoid(46460), category: "kmem_stats_a", name: "starnix:pager", args: [Arg { name: "name", value: String("write") }], payload: DurationEnd })
Failed to read trace: invalid record at offset <offset>: couldn't parse string as utf-8
```

The last record printed is the one before the corrupted record, and the error gives the
corrupted record's offset.

## Checking a trace for lost data
`ffx trace dump check` walks the raw FXT records and reports data that was lost, including losses
that trace_processor drops without recording: provider buffer-full events, malformed or
dropped Perfetto blobs, a corrupt or cut-off joined Perfetto stream, record size errors and
large records that trace_processor misreads.

```
ffx [--machine json] trace dump check [--expect-providers a,b] <trace.fxt | -- ->
```

- The trace may be raw, zstd- or gzip-compressed. A path whose suffix (as in Python's
  `pathlib`, so not a file named just `.gz`) is `.zst` or `.gz` is always decoded as such;
  other paths and `-` (stdin) are sniffed by their magic bytes. A zstd stream may start with
  a skippable frame. Put `-` after `--` (`ffx trace dump check -- -`), since a bare `-`
  reads as an option.
- `--expect-providers` lists provider names that must appear in the trace. Write it as
  `--expect-providers a,b` (not `--expect-providers=a,b`) and give it only once; either
  mistake is a usage error.
- The exit status is 0 for CLEAN and 1 for TRUNCATED or UNUSABLE (also when the trace can't
  be read). Usage errors also exit with 1, as for other `ffx` commands.

```
$ ffx trace dump check empty_activity_trace.fxt
### FXT Check: TRUNCATED

- File: `empty_activity_trace.fxt` (109546048 bytes, 2147374 records)
- last Perfetto packet cut off (9045 bytes missing)

| perfetto status | blobs | malformed | payload bytes | packets |
| --- | --- | --- | --- | --- |
| TRAILING | 4027 | 0 | 15666680 | 380 |

| provider | id | records | bytes | buffer full events |
| --- | --- | --- | --- | --- |
| ktrace_provider | 52 | 1416280 | 69023840 | 0 |
| starnix_kernel.cm | 60 | 498627 | 33060888 | 0 |
...

| detail | value |
| --- | --- |
| parsed bytes | 109546048 |
...
| perfetto trailing missing bytes | 9045 |
```

`ffx --machine json` prints the same report for tools (pretty-printed here with
`json-pretty`):

```
$ ffx --machine json-pretty trace dump check calendar_cold.traced_trace.fxt.zst
{
  "path": "calendar_cold.traced_trace.fxt.zst",
  "schema_version": 1,
  "verdict": "CLEAN",
  "reasons": [],
  "file_bytes": 341552800,
  "parsed_bytes": 341552800,
  "records": 5985003,
  ...
  "providers": [
    {
      "provider_id": 36,
      "name": "ktrace_provider",
      "records": 4047715,
      "bytes": 197298736,
      "buffer_full_events": 0
    },
    ...
  ],
  "perfetto": {
    "blobs": 48843,
    ...
    "packets": 33050,
    ...
    "status": "OK"
  }
}
```

Checker behavior:

- stops at the first record whose size is zero or runs past the end of the trace (including
  1 to 7 trailing bytes), since nothing reliable is left to skip by;
- still counts a provider info record whose name overruns it, and stops at its offset;
- joins Perfetto blobs that come before any provider section;
- after a corrupt Perfetto frame, resyncs at the next blob that starts a packet, only to count
  further damage, so a cut-off last packet can be reported along with corruption;
- rejects gzip headers with reserved flag bits, bad header CRCs (FHCRC), or file names/comments
  longer than 65535 bytes as UNUSABLE.

## Inspecting trace size

```
$ ffx trace dump category-stats trace.fxt
+-------------------+------------+---------+
| Category          | Size       | Count   |
+-------------------+------------+---------+
| kernel:vm         | 127451 KiB | 1812649 |
+-------------------+------------+---------+
| kernel_sched      | 49889 KiB  | 1069634 |
+-------------------+------------+---------+
| kernel:contention | 33571 KiB  | 715898  |
+-------------------+------------+---------+
| kernel:power      | 28322 KiB  | 517899  |
+-------------------+------------+---------+
| gfx               | 7009 KiB   | 241187  |
+-------------------+------------+---------+
| magma             | 2089 KiB   | 74046   |
+-------------------+------------+---------+
| input             | 948 KiB    | 38862   |
+-------------------+------------+---------+
| kernel:meta       | 188 KiB    | 3441    |
+-------------------+------------+---------+
| memory:kernel     | 49 KiB     | 307     |
+-------------------+------------+---------+
| system_metrics    | 14 KiB     | 420     |
+-------------------+------------+---------+
```
