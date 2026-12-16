<!--
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-->

# RBE Profiles

This directory contains RBE (Remote Build Execution) profile
configuration files in JSON format. Developers can list and
select these profiles via the `fx rbe profile` CLI subcommand.

## JSON Schema

Each profile JSON file supports the following fields:

- `rbe_service` (string, optional, defaults to
  `"grpcs://remotebuildexecution.googleapis.com:443"`): The gRPC endpoint URI
  for the RBE service, using `grpcs://host[:port]` (TLS, default port `443`) or
  `grpc://host[:port]` (plaintext without TLS, default port `80`, e.g.,
  `"grpc://localhost:50051"`). Configures remote execution (and, unless
  `cas_service` is also set, remote action/CAS cache) endpoints across Bazel
  and reclient (`reproxy` / `remotetool`).
- `cas_service` (string, optional, defaults to `null` / `rbe_service`):
  Optional separate gRPC endpoint URI for CAS/ActionCache in split Execution
  vs. CAS deployments. Must use the same scheme (`grpcs://` or `grpc://`) as
  `rbe_service`. Propagated to `reproxy` (`RBE_cas_service`), `remotetool`
  (`--cas_service`), and Bazel (`--remote_cache`).
- `tls_ca_cert` (string, optional, defaults to `null`): Path to a PEM-encoded
  TLS root CA certificate bundle for verifying self-signed or private-CA
  `grpcs://` RBE endpoints. Supports absolute paths, `~` home expansion, and
  paths relative to the Fuchsia checkout root. Propagated to `reproxy`
  (`RBE_tls_ca_cert`), `remotetool` (`--tls_ca_cert`), and Bazel
  (`--tls_certificate`). Cannot be combined with plaintext `grpc://` endpoints.
  *(Note: Bazel's `--tls_certificate` replaces rather than appends to the
  default JVM/system trust store for all gRPC connections in the invocation, so
  builds that also enable ResultStore/BES must either include the BES root CAs
  in this PEM bundle or disable ResultStore).*
- `tls_server_name` (string, optional, defaults to `null`): Optional TLS SNI /
  server certificate hostname override for `grpcs://` endpoints (useful when
  connecting via IP address, port-forward, or proxy where the certificate SAN
  differs from the dialed hostname). Propagated to `reproxy`
  (`RBE_tls_server_name`), `remotetool` (`--tls_server_name`), and
  `fx rbe diagnose`. Cannot be combined with plaintext `grpc://` endpoints.
  *(Note: Bazel does not support overriding the TLS server name independently
  of the endpoint hostname, so certificates used with Bazel must match the
  hostname in `rbe_service` / `cas_service`).*
- `compression_threshold` (integer, optional, defaults to `null`): Optional
  Bytestream compression threshold in bytes for reclient
  (`RBE_compression_threshold`). Use a negative value such as `-1` to disable
  compression for backends that do not support Zstd Bytestream compression.
  When omitted (`null`), reclient defers to `build/rbe/fuchsia-reproxy.cfg`
  (or `build/rbe/reproxy-no-compress.cfg`).
- `rbe_instance` (string, required): The target RBE instance name. When
  `auth_type` is `"google"`, this must use the GCP resource format
  `projects/<project-id>/instances/<instance-name>`. Non-Google RBE services
  (such as `"auth_type": "none"`) may use any REAPI v2 instance name (including
  `""` or `"default"`).
- `remote_exec_root` (string, required): The absolute root path (or fixed-depth
  single-segment glob pattern) of the execution workspace on remote workers
  (typically `"/b/f/w"`). Single-segment wildcards such as `"/tmp/buildbox-*"`
  or `"/*/*/*"` as well as `"/"` are supported for RBE backends with dynamic or
  container-root sandboxes; recursive `"**"` wildcards and `".."` segments are
  not allowed.
- `container_image` (string, required): The fully-qualified Docker container image
  URI for the baseline remote execution environment (e.g., `docker://gcr.io/...`).
  Individual actions can override this per-action (in GN/Ninja via
  `--platform=container-image=<uri>` and in Bazel via
  `exec_properties = {"container-image": "<uri>"}`).
  *(Note: If multiple named container environments are required in the future,
  an optional `container_images` dictionary can map environment names to URIs).*
- `os_family` (string, required): The operating system family
  of the remote workers (e.g., `"Linux"`).
- `worker_pools` (object, required): A mapping of abstract worker pool names
  (e.g., `"default"`, `"large"`) to concrete remote execution platform
  property strings formatted as `"key=value"` (e.g., `"Pool=default"`,
  `"Pool=large_worker"`). These platform properties are forwarded to
  reclient/rewrapper as `--platform=key=value` and parsed by Bazel into
  `exec_properties = {"key": "value"}`. Both the property key (e.g., `"Pool"`)
  and property value are derived directly from this string.
- `auth_type` (string, optional, defaults to `"google"`): The authentication
  provider to use for this service: `"google"` (Google Cloud credentials) or
  `"none"` (unauthenticated).
