<!--
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-->

# ResultStore Profiles

This directory contains ResultStore/BES (Build Event Service) profile
configuration files in JSON format. Developers can list and select
these profiles via the `fx resultstore profile` CLI subcommand.

## JSON Schema

Each profile JSON file supports the following fields:

- `rs_service` (string, optional, defaults to
  `"grpcs://resultstore.googleapis.com:443"`): The gRPC endpoint URI for
  `rsproxy` ResultStore uploads, using `grpcs://host[:port]` (TLS, default port
  `443`) or `grpc://host[:port]` (plaintext, default port `80`).
- `cas_service` (string, optional, defaults to
  `"grpcs://remotebuildexecution.googleapis.com:443"`): The gRPC endpoint URI
  for `rsproxy` CAS blob uploads. Must use the same scheme (`grpcs://` or
  `grpc://`) as `rs_service`.
- `bes_backend` (string, optional, defaults to
  `"grpcs://buildeventservice.googleapis.com:443"`): The gRPC endpoint URI for
  Bazel's `--bes_backend` Build Event Service streaming.
- `rs_tls_server_name` (string, optional, defaults to `null`): Optional TLS SNI
  hostname override for `rs_service` in `rsproxy` (`--rs_tls_server_name`).
  Cannot be combined with plaintext `grpc://`.
- `cas_tls_server_name` (string, optional, defaults to `null`): Optional TLS
  SNI hostname override for `cas_service` in `rsproxy`
  (`--cas_tls_server_name`). Cannot be combined with plaintext `grpc://`.
- `tls_ca_cert` (string, optional, defaults to `null`): Path to a PEM-encoded
  TLS root CA certificate bundle for verifying self-signed or private-CA
  `grpcs://` ResultStore/BES endpoints. Supports absolute paths, `~` home
  expansion, and paths relative to the Fuchsia checkout root. Propagated to
  `rsproxy` (`RS_tls_ca_cert`), `besproxy` (`--tls_ca_cert`), and Bazel
  (`--tls_certificate`). Cannot be combined with plaintext `grpc://` endpoints.
  *(Note: Bazel's `--tls_certificate` is a single global flag that replaces the
  default JVM/system trust store for all gRPC connections in the invocation; if
  combining with RBE, include all needed root CAs in one PEM bundle, since
  setting different paths on both profiles lets the last `--config` win).*
- `google_auth_scopes` (string, optional, defaults to
  `"https://www.googleapis.com/auth/cloud-platform"`): OAuth scope(s) emitted
  via Bazel's `--google_auth_scopes` when `auth_type` is `"google"`. Omitted
  when `auth_type` is not `"google"`.
- `rs_instance` (string, required): The target ResultStore instance URI
  (e.g., `projects/<project-id>/instances/<instance-name>`).
- `cas_instance` (string, required): The target CAS (Content Addressable
  Storage) instance URI. Typically configured to match the companion
  RBE profile's instance name.
- `results_url` (string, required): The base web URL used to view build
  results on Sponge/ResultStore (e.g., `http://go/fxbtx`). May be `""` for
  local/headless BES servers without a web UI.
- `auth_type` (string, optional, defaults to `"google"`): The authentication
  provider to use for this service: `"google"` (Google Cloud credentials) or
  `"none"` (unauthenticated).
