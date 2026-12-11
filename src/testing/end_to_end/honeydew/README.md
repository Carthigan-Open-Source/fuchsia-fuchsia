# Honeydew

[TOC]

Honeydew is a test framework agnostic device controller written in Python that
provides Host-(Fuchsia)Target interaction.

Supported host operating systems:
* Linux

Assumptions:
* This tool was built to be run locally. Remote workflows (i.e. where the Target
  and Host are not colocated) are supported via remoting tools such as Cadmium
  (see [Running tests over Cadmium](../README.md#running-tests-over-cadmium)) or
  SSH tunnel tools (`fssh tunnel` / `funnel`).
    * When using SSH tunnel tools (`fssh tunnel` / `funnel`), only one device is
      supported over the SSH tunnel, and rebooting the device during a test may
      require re-running the tunnel command manually to re-establish the
      appropriate port forwards.
    * When using Cadmium, multiple targets and device reboots are handled
      automatically over the bridged USB-VSOCK and TCP ADB transports (FFX,
      Fuchsia Controller, and ADB over TCP are supported; Fastboot and Serial
      transports are not yet supported over Cadmium).

## Contributing

One of Honeydew's primary goals is to make it easy for anyone working on
host target interactions to contribute.

Honeydew is meant to be the one stop solution for any Host-(Fuchsia)Target
interactions. We can only make this possible when more people contribute to
Honeydew and add more and more interactions that others can also benefit.

### Getting started

* Use a Linux machine for Honeydew development and testing
* Follow [instructions on how to submit contributions to the Fuchsia project](https://fuchsia.dev/fuchsia-src/development/source_code/contribute_changes)
  for the Gerrit developer work flow

### Creating affordances, transports, and auxiliary devices

Please refer to the
[Contributing guide](markdowns/contributing.md) for instructions on creating or
updating affordances, transports, and auxiliary devices in Honeydew.
