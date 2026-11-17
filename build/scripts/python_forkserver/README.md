# Python forkserver

A per-build server that starts the Python interpreter and imports common modules
once, then runs each Python build action in a `fork()`ed copy of itself. Each
action still gets its own process; it just skips interpreter startup and
the imports the server already did.

Design doc: [go/fuchsia-python-forkserver](http://go/fuchsia-python-forkserver).

* `client.py`: the launcher. `python3 -S client.py SCRIPT ARGS` runs `SCRIPT` on
  the server when one is advertised, or execs `python3 -S SCRIPT ARGS`
  otherwise.
* `setting.py`: reads the `//.fx/config/python_forkserver` opt-in.

Linux only.

## What runs where

The client is a messenger: it sends `SCRIPT`, its arguments, the environment,
working directory, umask, and stdio to the server, and nothing about its own
interpreter. Served scripts run with the server's interpreter and startup flags
(`-S -W error::SyntaxWarning` in the build), and `PYTHON*` startup variables
such as `PYTHONSAFEPATH` are read once, when the server starts. `SIGINT`,
`SIGTERM`, and `SIGHUP` sent to the client reach the worker's process group,
and the client exits with the worker's status (or dies from the same signal).

So in GN, only put `client.py` in `python_exe_src -S` commands, right after
the interpreter flags. A served script gets the server's flags, including
`-W error::SyntaxWarning`, even if its command line only has `-S`.

When `FX_PYTHON_FORKSERVER_SOCKET` is unset or empty, the client warns once per
directory (it creates `.python_forkserver_slow_path` there) and execs `SCRIPT`
with the command line's own interpreter and flags.

Everything else fails the action, with a message saying what to do (usually,
how to turn the forkserver off):

* the server isn't running, closes the connection, or doesn't answer within
  2 s, or
* the client's stdin, stdout, or stderr is closed.

## Protocol

One request per connection on an abstract `AF_UNIX` stream socket. The
constants and `Request`, the request encoding, live in `client.py`, which
`server.py` imports.

Server-to-client messages are 5 bytes: a tag byte and an i32le value.

1. Server to client: `R` (value 0) once the connection is accepted from a
   client running as the same user. The client only sends its stdio fds after
   this, so a hung server's queue of unaccepted connections never holds pipe
   write ends open.
2. Client to server: a u32le length, then NUL-separated fields: the magic
   string, cwd, umask, argc, `argv[0..argc)`, and `KEY=VALUE` environment
   entries. File descriptors 0, 1, and 2 ride along as `SCM_RIGHTS` on the
   first `sendmsg()`. The server closes the connection on a malformed request.
3. Server to client:
   * `P`: the worker's pid, which is also its process group.
   * `S`: the worker's wait status.

## Testing

The tests run during the build, the same way CQ runs them:

```sh
fx build //build/scripts/python_forkserver:tests
```

To iterate on one test file without a build, run it the way the build does:
with `python3 -S`, `PYTHONPATH` set to the checkout root, and no `PATH`.

```sh
cd build/scripts/python_forkserver
env -i HOME="$HOME" PYTHONPATH="$PWD/../../.." \
  ../../../prebuilt/third_party/python3/linux-x64/bin/python3 -S client_test.py
```

Build actions may have no `PATH` and may set `PYTHONPYCACHEPREFIX`, so tests
start helper processes with `sys.executable` rather than host tools like
`sleep`, and don't assume where bytecode caches go.

## Debugging

* To compare against a plain run, unset `FX_PYTHON_FORKSERVER_SOCKET` and rerun
  the same command.
