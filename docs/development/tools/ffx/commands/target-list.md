# Target List

`ffx target list` lists the visible targets.  Four kinds of targets are listed:

* targets that implement `mDNS`
* targets that are visible on `USB`
* `user`-mode emulator targets
* manual targets, added via `ffx target add`

## Discovery

`ffx target list` performs _local_ discovery: it does its own `mDNS`, `USB`,
emulator, and manual target discovery. It actively broadcasts `mDNS` requests,
and scans `USB` devices. Because targets don't always respond to `mDNS` requests
immediately, `ffx target list` waits for a period (by default, 2000
milliseconds, configurable via `discovery.timeout`), in order to give time for
targets to respond.

## Target Information

The output of `ffx target list` includes information about each discovered
target, including:

* Name
* Serial number
* Type (e.g. `core.x64`)
* State (`Product` or `Fastboot`)
* Addresses (a list of IP addresses)
* Remote control status (whether the Remote Control Service is available)

Depending on the information available, any of these may be listed as "unknown".

### Target Probing and State Information

`ffx target list` must actively probe each discovered target to determine its
state and remote control status. Depending on various factors, this probe may
take multiple seconds, but see below for controlling this behavior.

## Options

### Nodename

If a nodename is provided, the information given will be restricted to that
device. Note that a full `mDNS` query and `USB` scan is performed to find the
named device, but see below for controlling this behavior.

### Discovery Options

The following options control discovery and probing:

* `--no-mdns`: do not do an `mDNS` broadcast
* `--no-usb`: do not do a `USB` scan
* `--no-probe`: do not make a connection to targets to probe for their type,
  state, and remote control status

### Filter Options

The output can be restricted by address type:

* `--no-ipv4`: do not return `IPv4` addresses
* `--no-ipv6`: do not return `IPv6` addresses

### Format Options

`ffx target list` can provide the information in a variety of formats. By
default it produces a formatted table. However, the format can be controlled
with the following options:

* `--format simple|s`: tabular format
* `--format tabular|table|tab|t`: tabular format
* `--format addresses|addrs|addr|a`: addresses only
* `--format name-only|n`: names only
* `--format json|JSON|j`: `JSON` format
