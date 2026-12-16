# Driver Manifest Language (DML) reference

This document provides a comprehensive reference for the **Driver Manifest Language (DML)** in
Fuchsia's [Driver Framework v2 (DFv2)][dfv2].

---

## 1. Overview

In Driver Framework v2 (DFv2), drivers are components executed by the driver runner.
Historically, authoring a DFv2 driver required maintaining multiple disconnected configuration files:

* A **Component Manifest (`.cml`)**: Declaring capabilities, used services, runner configuration, and binary locations.
* A **Bind Rules File (`.bind`)**: Declaring driver matching rules, hardware identifiers, and composite parent specifications.
* **Board Configurations (`.fidl`)**: Board drivers required board topology manifests, capability route mappings, and static metadata payloads.
* **Metadata Deserialization Boilerplate**: Manual deserialization of structured FIDL dictionaries or raw metadata bytes.

Maintaining these files separately introduced duplication: service names, parent node names, and
hardware protocol requirements were repeated across both `.cml` and `.bind` files, creating a risk
of drift and configuration bugs.

**DML (Driver Manifest Language)** solves this by providing a single, unified declarative JSON5 manifest
(`.dml`). The DML compiler (`dmlc`) processes `.dml` files and automatically produces:

1. **Component Manifests (`.cml`)**: Cleaned and validated component manifests ready for compilation with `cmc`.
2. **Bind Rules (`.bind`)**: Bind program source code compiled with `bindc` into driver bytecode (`.bindbc`).
3. **FIDL Board Configurations**: Board topology binaries (`BoardConfig`) for platform bus drivers.
4. **C++ and Rust Metadata Parsers**: Type-safe parser libraries automatically generated from declarative `driver_config` and service constraint schemas.

The official schema for DML manifests is checked in at
[`//src/devices/tools/dmlc/dml.schema.json`](https://cs.opensource.google/fuchsia/fuchsia/+/main:src/devices/tools/dmlc/dml.schema.json).

---

## 2. Driver manifest vs board manifest

DML supports two categories of manifests:

| Feature | Driver Manifest (`compile-driver`) | Board Manifest (`compile-board`) |
| :--- | :--- | :--- |
| **Target** | Standalone or composite leaf/intermediate device drivers | System board drivers (e.g. Vim3, QEMU, Astro) |
| **Outputs** | `.cml`, `.bind`, optional C++/Rust metadata parsers | `.cml`, `.bind`, `.fidl` board configuration |
| **Top-Level Sections** | `name`, `include_inspect`, `constants`, `program`, `use`, `capabilities`, `expose`, `include` | `name`, `constants`, `program`, `children`, `offer`, `metadata_mappings`, `iommus`, `use`, `include` |
| **Binding Style** | Non-composite (`program.bind`) or composite (`use[].bind`) | Platform bus device binding (`program.bind`) |
| **Hardware Nodes** | Consumes parent nodes | Declares child nodes and capability routes (`offer`) |

---

## 3. Syntax reference

### 3.1 Top-level properties

```json5
{
  // Name of the driver or board component (required).
  name: "sample_driver",

  // Optional composite name override. Defaults to 'name' with '-' replaced by '_'.
  composite_name: "custom_composite_name",

  // Shards and manifests to include.
  include: [
    "//sdk/lib/driver/compat/compat.shard.cml",
    "subsystem.shard.dml"
  ],

  // Driver manifest only: include 'inspect/client.shard.cml' in the generated
  // CML (default: true). 'syslog/client.shard.cml' is always included.
  include_inspect: true,

  // Optional named compile-time constants (flat or nested namespaces).
  constants: { ... },

  // Execution parameters and standalone bind rules.
  program: { ... },

  // Capabilities consumed, and parent node definitions for composite drivers.
  use: [ ... ],

  // Capabilities provided by this driver, including metadata schemas.
  capabilities: [ ... ],

  // Capabilities exposed to the framework or parent component.
  expose: [ ... ],

  // Board manifest only: child device node definitions.
  children: [ ... ],

  // Board manifest only: capability offers and constraint routing.
  offer: [ ... ],

  // Board manifest only: rules for aggregating metadata across children.
  metadata_mappings: [ ... ]
}
```

---

### 3.2 The program section

The `program` section defines driver execution parameters and bind rules for standalone (non-composite) drivers.

| Property | Type | Description |
| :--- | :--- | :--- |
| `runner` | string | Component runner name. Defaults to `"driver"`. |
| `binary` | string | Path to driver shared library (e.g. `"driver/sample.so"`). Defaults to `"driver/<name>.so"`. |
| `compat` | string | Path to DFv1 compatibility driver shared library (e.g. `"driver/sample_compat.so"`). Automatically includes `//sdk/lib/driver/compat/compat.shard.cml` in the generated CML unless already listed in `include`. |
| `colocate` | string or boolean | Whether to colocate the driver in its parent driver host (`"true"` or `true`). |
| `default_dispatcher_opts` | array of string | Options for the driver's default dispatcher (e.g. `["allow_sync_calls"]`). |
| `bind` | object | Structured bind block for standalone drivers (see [Hardware bus blocks](#4-hardware-bus-blocks)). Note: string bind paths are not allowed in DML. |
| `driver_name` | string | Driver name override (primarily used in board manifests). |

Note: Unlike raw `.cml` manifests, `program.devfs_class_names` is rejected directly in `.dml`; legacy drivers must declare `capabilities[].devfs_class` instead (see [Devfs class capabilities](#devfs-class-capabilities)).

#### Example: Standalone driver program block

```json5
include: [ "driver/dml/usb.constants.dml" ],
program: {
  binary: "driver/usb_mass_storage.so",
  colocate: "true",
  default_dispatcher_opts: [ "allow_sync_calls" ],
  bind: {
    protocol: "fuchsia.usb.BIND_PROTOCOL.INTERFACE",
    usb: {
      class: "usb.CLASS.MASS_STORAGE",
      subclass: "usb.MASS_STORAGE_SUBCLASS.SCSI",
      protocol: "usb.MASS_STORAGE_PROTOCOL.BULK_ONLY"
    }
  }
}
```

---

### 3.3 The use section

The `use` section serves a dual purpose:

1. **Component Capability Routing**: Passing standard CML capabilities (`service`, `protocol`, `directory`).
2. **Composite Parent Node Specification**: Defining the parent nodes that a composite driver binds to.

| Property | Type | Description |
| :--- | :--- | :--- |
| `service` | string | FIDL service name (e.g. `"fuchsia.hardware.gpio.Service"`). Emits `fuchsia.Service == "<service>";` in parent bind rules. |
| `protocol` | string | FIDL protocol name. |
| `name` | string | Name of the parent node in a composite device specification. |
| `primary` | boolean | Set to `true` on exactly one `use` entry to designate it as the primary parent node. |
| `availability` | string | `"required"` (default) or `"optional"`. Generates `optional parent "<name>"` in bind rules. |
| `bind` | object | Inline bind rules for this parent node (see [Hardware bus blocks](#4-hardware-bus-blocks)). |

#### Special handling for initialization steps

Services representing platform init steps (such as `fuchsia.gpio.Init`, `fuchsia.pwm.Init`, and `fuchsia.interrupt.Init`) are automatically detected:

* They generate the standard service bind rule (e.g. `fuchsia.Service == "fuchsia.gpio.Init";`).
* They are automatically filtered out of runtime CML `use` entries because init steps are transient bind milestones rather than connectable runtime FIDL services.

---

### 3.4 The capabilities and expose sections

#### Capabilities

Declares capabilities provided by the driver. In addition to standard CML capability types, DML supports **`devfs_class`** declarations and declarative **`driver_config`** and service **`constraints`** schemas:

```json5
capabilities: [
  {
    service: "fuchsia.hardware.buttons.Service"
  },
  {
    driver_config: "fuchsia.hardware.buttons.ButtonsMetadata",
    defs: {
      ButtonItem: {
        type: "object",
        properties: {
          type: { type: "uint8" },
          gpio: { type: "uint32" }
        },
        required: [ "type", "gpio" ]
      }
    },
    properties: {
      buttons: {
        type: "vector",
        element: { ref: "#/defs/ButtonItem" },
        max_count: "MAX"
      }
    },
    required: [ "buttons" ]
  }
]
```

`driver_config` entries are stripped from the generated `.cml` (and `constraints`/`defs`/`required` fields are stripped from service capabilities). When `dmlc compile-driver` is executed with `--h-output`, `--cc-output`, or `--rs-output`, it generates complete C++ and Rust parser code that parses and validates incoming metadata against the schema.

##### Devfs class capabilities (`devfs_class`) {:#devfs-class-capabilities}

Note: `devfs` is deprecated. New drivers should expose FIDL [service capabilities](/docs/concepts/drivers/driver_communication.md) instead of adding `devfs_class` entries. To migrate an existing driver off `devfs`, see [Migrating from devfs to services](/docs/contribute/open_projects/drivers/devfs_to_service.md).

Legacy drivers that publish nodes under `/dev/class/<name>` declare allowed class names using `devfs_class` entries in `capabilities` (either a single non-empty string or a non-empty array of unique strings):

```json5
capabilities: [
  { devfs_class: "adc" },
  {
    devfs_class: [
      "audio-input",
      "audio-output",
      "midi",
    ],
  },
]
```

* Each name is validated against the canonical list in `//src/devices/bin/driver_manager/devfs/class_names.h` (unknown names, empty strings, empty arrays `[]`, and duplicates within an array or across entries are rejected).
* A `devfs_class` entry must not be combined with other keys (such as `service` or `protocol`) in the same capability object.
* `dmlc` strips `devfs_class` entries from the generated `.cml` `capabilities` array and lowers all declared names (flattened in declaration order) into `program.devfs_class_names` in the generated `.cml`. Writing `program.devfs_class_names` directly in a `.dml` file is rejected.
* At runtime, `driver_manager` checks `devfs_args.class_name` during `Node.AddChild` against the owning driver component (walking primary parents while in the `OwnedByParent` state) and fails disallowed names (or nodes without an owning driver component) with `NodeError.UNSUPPORTED_ARGS`. Declaring `devfs_class` replaces the temporary transition allowlist with no fallback; omitting it omits `program.devfs_class_names` from the generated `.cml`, which currently falls back to the temporary transition allowlist for unmigrated drivers. See [Driver runner: Devfs class names](/docs/concepts/components/v2/driver_runner.md#devfs-class-names) for raw `.cml` details (including explicit `[]`, which `.dml` does not allow).
* Note: before removing a class name from `class_names.h`, remove all `devfs_class` declarations referencing it from driver `.dml` manifests (including external/vendor repositories) first.

#### Expose

Standard DFv2 capability exposure:

```json5
expose: [
  {
    service: "fuchsia.hardware.buttons.Service",
    from: "self"
  }
]
```

---

### 3.5 Board manifest top-level sections

Board manifests (compiled with `dmlc compile-board`) configure the platform bus and topology:

#### children

Declares devices published to the platform bus:

```json5
children: [
  {
    name: "adc-buttons",
    url: "fuchsia-pkg://fuchsia.com/adc-buttons#meta/adc-buttons.cm",
    compatible: "fuchsia,adc-buttons",
    metadata: [
      {
        id: "fuchsia.hardware.adc.Metadata",
        data: [ 1, 0, 0, 0 ]
      }
    ]
  }
]
```

#### offer

Routes capabilities between parent controllers and child drivers with hardware constraints:

```json5
offer: [
  {
    service: "fuchsia.hardware.gpio.Service",
    name: "power",
    from: "#gpio-controller-ff634400",
    to: "#gpio-buttons",
    constraints: {
      pin: 92,
      name: "power"
    }
  }
]
```

##### Userspace interrupt controllers

When a platform device consumes an interrupt managed by a userspace interrupt controller driver (rather than the kernel interrupt controller directly), two `offer` entries are required:

1. Route `fuchsia.hardware.interrupt.ControllerRegistryService` from `"parent"` to the interrupt controller node (`name: "pdev"`). `dmlc` automatically allocates a unique platform bus `interrupt_controller_id` for that controller node.
2. Reference the controller node in the consumer's `fuchsia.hardware.platform.device.Service` `interrupts` constraint via `controller: "#<controller-node>"`.

```json5
offer: [
  {
    name: "pdev",
    service: "fuchsia.hardware.interrupt.ControllerRegistryService",
    from: "parent",
    to: "#gpio-controller-ff634400",
  },
  {
    name: "pdev",
    service: "fuchsia.hardware.platform.device.Service",
    from: "parent",
    to: "#touchscreen",
    constraints: {
      interrupts: [
        {
          name: "touch-irq",
          number: 14,
          mode: "EdgeLow",
          controller: "#gpio-controller-ff634400",
        },
      ],
    },
  },
]
```

For each distinct userspace interrupt controller referenced by a device's interrupts, `dml-config` synthesizes a composite parent named `"interrupt-controller-0"` (and `"interrupt-controller-1"`, etc., in first-reference order) with `fuchsia.Service = "fuchsia.interrupt.Init"`. Consumer drivers declare this optional parent with `service: "fuchsia.interrupt.Init"`, which `dmlc` treats as an init-step service (generating `fuchsia.Service == "fuchsia.interrupt.Init";` in `.bind` and omitting it from `.cml`):

```json5
use: [
  {
    name: "interrupt-controller-0",
    service: "fuchsia.interrupt.Init",
    availability: "optional",
  },
]
```

#### metadata_mappings

Aggregates child device constraints into unified FIDL metadata:

```json5
metadata_mappings: [
  {
    metadata_id: "fuchsia.hardware.pinimpl.Metadata",
    aggregations: [
      {
        service: "fuchsia.hardware.gpio.Service",
        field: "pins"
      },
      {
        service: "fuchsia.hardware.pin.PinStatesService",
        field: "device_pin_states",
        use_node_name: true
      }
    ]
  }
]
```

---

### 3.6 Named constants

DML supports compile-time named constants so hardware IDs, clock IDs, pin numbers, and shared bind values can be named once instead of repeated as raw literals.

#### Inline constants and namespaces

Define constants in a top-level `constants` object containing integer (including JSON5 hex literals such as `0x1000b`), string, or boolean values. Constants may be grouped into arbitrarily nested namespace objects, which are flattened with `.` separators:

```json5
{
  name: "sample_pci_driver",
  constants: {
    LOCAL_DID: 0x1234,
    pci: {
      VID: {
        INTEL: 0x8086,
      },
    },
  },
  program: {
    bind: {
      pci: {
        vid: "pci.VID.INTEL",
        did: "LOCAL_DID",
      },
    },
  },
}
```

#### Referencing and scoped resolution

* **Unprefixed lookup (`"name"` / `"ns.name"`)**: Reference constants directly by their flattened name (such as `"g12b_clk.AUDIO"`, `"pci.VID.INTEL"`, or `"AX88179_PID"`). Matching string values are replaced in place with the constant's typed value (integer, string, or boolean) before the manifest is parsed.
* **Single-pass resolution**: Resolution runs in a single pass, so a string constant whose value matches another constant name is never re-resolved.
* **Scoped to data and bind fields**: Constant resolution applies only to data and bind sections (`program.bind`, `use[].bind` / `use[].constraints`, and in board manifests `offer[]` constraints and driver-config payload fields, `children[]` non-structural fields such as `compatible`/`driver_host`/`id`/`metadata[].data`, and `iommus[]` non-`name` fields). Structural identifiers (including top-level `name`, `composite_name`, `include`, `constants`, `program.binary`, `use[].name`, `use[].service`, `capabilities[].devfs_class`, `children[].name`/`url`/`metadata[].id`, and `offer[].name`/`from`/`to`/`service`/`driver_config`) are never rewritten.
* **Namespace typo detection**: If an unresolved dotted string matches a known constant namespace (such as `"pci.VID"`) or falls inside a known constant namespace (such as `"pci.VID.GOOGEL"` or `"pci.TYPO.GOOGLE"`), `dmlc` fails with a compile error. Plain non-constant strings (including bare strings matching a top-level namespace name like `"pci"`, or standard `fuchsia.*` protocol and service identifiers) pass through untouched.

#### Board shard merging

When compiling a board manifest (`dmlc compile-board`), `dmlc` collects `constants` blocks from the root manifest and all transitively `include`d `.dml` shards in a first pass before resolving any references. As a result, a shard may reference constants defined in another shard regardless of `include` order.

#### Shared constant files (`include`)

To share constants across multiple manifests, place them in a standalone `.constants.dml` file containing only `constants` (and optionally nested `.dml` `include` entries) and reference it explicitly in the manifest's `include` array:

```json5
// sdk/lib/driver/dml/pci.constants.dml
{
  constants: {
    pci: {
      VID: {
        INTEL: 0x8086,
      },
    },
  },
}
```

```json5
// meta/my_pci_driver.dml
{
  name: "my_pci_driver",
  include: [
    "driver/dml/pci.constants.dml",
    "driver_component/driver.shard.cml",
  ],
  program: {
    bind: {
      pci: {
        vid: "pci.VID.INTEL",
      },
    },
  },
}
```

`dmlc` resolves `include` paths using the same conventions as `cmc` (`--includeroot` and repeatable `--includepath`, defaulting in GN and Bazel to `//` and `//sdk/lib`):

* Paths starting with `//` (such as `"//sdk/lib/driver/dml/pci.constants.dml"`) resolve relative to `--includeroot`.
* Other paths first check relative to the including file's directory (e.g., `"g12b-clk.constants.dml"`), then search each `--includepath` directory (e.g., `"driver/dml/pci.constants.dml"`).
* In driver manifests (`compile-driver`), `.dml` entries in `include` are loaded as constant shards and stripped from the generated `.cml`, while `.cml` shards are forwarded to the generated `.cml` unchanged.
* In GN (`fuchsia_driver_dml` and `fuchsia_board_dml`), `dmlc` emits a Ninja depfile via `--depfile`, so included `.dml` files are tracked automatically with no build-file boilerplate.
* In Bazel (`dml_outputs` and `board_dml_outputs`), list included `.dml` files alongside `.cml` shards in `includes = [...]` so Bazel makes them available in the action sandbox.

#### Generating C++ and Rust libraries

Standalone `.constants.dml` files can also be compiled into C++ headers and Rust crates so driver and board source code shares the exact same definitions as DML manifests without duplicating constants.

In GN (`//build/drivers/dml.gni`), declare a `dml_constants_library`:

```gn
import("//build/drivers/dml.gni")

dml_constants_library("pci") {
  source = "pci.constants.dml"
}
```

In Bazel (`//build/bazel/rules/drivers:dml_constants_library.bzl`), declare the equivalent macro (passing any transitively included `.dml` files or `dml_constants_library` targets via `includes`):

```starlark
load("//build/bazel/rules/drivers:dml_constants_library.bzl", "dml_constants_library")

dml_constants_library(
    name = "pci",
    src = "pci.constants.dml",
    includes = [],
)
```

Both GN and Bazel expand to:

* `:pci`: Primary target exposing the `.constants.dml` source (in Bazel, also provides transitive `.dml` inputs so downstream `dml_outputs`, `board_dml_outputs`, and `dml_constants_library` targets can list `:pci` in `includes`).
* `:pci_cpp`: C++ library (`source_set` in GN, `fx_cc_library` in Bazel) providing `#include <dml/pci.h>` (overridable with `header_path`) with `inline constexpr` declarations inside `namespace dml` (overridable with `namespace`, or `""` for no outer wrapper) and nested namespaces mirroring the DML constant hierarchy.
* `:pci_rust`: Rust `rustc_library` crate (omitted in GN Zircon toolchains) named `dml_pci` (overridable with `crate_name`) with `pub const` declarations inside nested `pub mod` modules.

Generated leaf constants map DML scalar values to C++ and Rust types as follows:

| DML value range / type | C++ type | Rust type |
| :--- | :--- | :--- |
| Non-negative integer `0 ..= u32::MAX` | `uint32_t` | `u32` |
| Non-negative integer `> u32::MAX` (`<= u64::MAX`) | `uint64_t` | `u64` |
| Negative integer `i32::MIN ..= -1` | `int32_t` | `i32` |
| Negative integer `i64::MIN ..< i32::MIN` | `int64_t` | `i64` |
| Boolean | `bool` | `bool` |
| String | `::std::string_view` | `&str` |

Under the hood, `dml_constants_library` invokes `dmlc generate-constants` (at least one of `--h-output` or `--rs-output` is required):

```sh
dmlc generate-constants <input.constants.dml> \
  [--h-output <out.h> [--header-path <dml/foo.h>] [--namespace <dml>]] \
  [--rs-output <out.rs>] \
  [--includeroot <root>] [--includepath <dir>] [--depfile <out.d>]
```

Transitively included `.dml` constant shards are merged into the generated outputs and recorded in `--depfile`.

#### Validation and error rules

* Key segments must start with an ASCII letter or `_` and contain only ASCII alphanumeric characters or `_` (dots, hyphens, spaces, and leading digits are rejected).
* When generating C++ or Rust code (`generate-constants`), key segments (and C++ `--namespace` segments) must not be `"_"` or reserved keywords in the target language (C++20/23 keywords and alternative operator tokens for `--h-output`; Rust edition 2024 strict and reserved keywords for `--rs-output`).
* Nested namespace objects cannot be empty (`{}` is an error).
* Only integer, string, and boolean leaf values are allowed; floating-point numbers, `null`, and arrays are rejected.
* Duplicate definitions of the same key with the exact same value are idempotent (safe across diamond includes); conflicting values for the same key, or redefining a namespace as a scalar (or vice versa), are compile errors.
* Referencing a qualified constant namespace as a value (e.g., `"pci.VID"`) or an undefined constant inside a known constant namespace (e.g., `"pci.VID.MISSING"`) is a compile error.
* Included driver constant shards (`.dml`) accept only `constants` and `.dml` `include` entries and reject unknown top-level fields, non-`.dml` includes, and circular includes.

---

## 4. Hardware bus blocks {:#4-hardware-bus-blocks}

DML provides structured blocks for major hardware interconnects and discovery protocols.

### 4.1 Platform bus & devicetree

Platform devices match on Devicetree/platform `compatible` strings (`compat`):

```json5
bind: {
  compat: "fuchsia,gpio-buttons"
}
```

Generated bind rules:

```bind
fuchsia.COMPATIBLE == "fuchsia,gpio-buttons";
```

### 4.2 PCI bus

PCI devices match on PCI vendor, device, class, subclass, or interface:

Note: Legacy flat PCI fields (`pci_class`, `pci_subclass`, `pci_interface`) are rejected by `dmlc`. Always use the structured `pci: { ... }` block.

```json5
bind: {
  service: "fuchsia.hardware.pci.Service",
  pci: {
    vid: "fuchsia.pci.VID.INTEL",
    did: "0x1234",
    class: "fuchsia.pci.CLASS.GENERIC_SYSTEM_PERIPHERAL",
    subclass: "0x05",
    interface: "0x01"
  }
}
```

Generated bind rules:

```bind
fuchsia.Service == "fuchsia.hardware.pci.Service";
fuchsia.pci.VID == fuchsia.pci.VID.INTEL;
fuchsia.pci.DID == 0x1234;
fuchsia.pci.CLASS == fuchsia.pci.CLASS.GENERIC_SYSTEM_PERIPHERAL;
fuchsia.pci.SUBCLASS == 0x05;
fuchsia.pci.INTERFACE == 0x01;
```

### 4.3 USB bus

USB interfaces and devices match on USB vendor, product, class, subclass, and protocol:

```json5
bind: {
  protocol: "fuchsia.usb.BIND_PROTOCOL.INTERFACE",
  usb: {
    vid: "fuchsia.usb.VID.GOOGLE",
    pid: "0x1234",
    class: "fuchsia.usb.CLASS.MASS_STORAGE",
    subclass: "0x02",
    protocol: 0
  }
}
```

Generated bind rules:

```bind
fuchsia.BIND_PROTOCOL == fuchsia.usb.BIND_PROTOCOL.INTERFACE;
fuchsia.usb.VID == fuchsia.usb.VID.GOOGLE;
fuchsia.usb.PID == 0x1234;
fuchsia.usb.CLASS == fuchsia.usb.CLASS.MASS_STORAGE;
fuchsia.usb.SUBCLASS == 0x02;
fuchsia.usb.PROTOCOL == 0;
```

### 4.4 ACPI bus

ACPI devices match on Hardware ID (`hid`), Compatible ID (`first_cid`), or ACPI Bus Type:

```json5
bind: {
  acpi: {
    hid: "PNP0C0A",
    first_cid: "PNP0C0B",
    bus_type: "fuchsia.acpi.BUS_TYPE.PCI"
  }
}
```

Generated bind rules:

```bind
fuchsia.acpi.HID == "PNP0C0A";
fuchsia.acpi.FIRST_CID == "PNP0C0B";
fuchsia.acpi.BUS_TYPE == fuchsia.acpi.BUS_TYPE.PCI;
```

---

## 5. Composite binding rules & parent matching

Composite drivers require binding to multiple parent devices (e.g. a platform device, plus GPIO pins, plus I2C buses).

### 5.1 Primary parent node

Designate the primary parent with `primary: true` in its `use` entry:

```json5
use: [
  {
    service: "fuchsia.hardware.platform.device.Service",
    name: "pdev",
    primary: true,
    bind: {
      compat: "sample,buttons"
    }
  },
  {
    service: "fuchsia.hardware.gpio.Service",
    name: "mic-mute",
    availability: "optional"
  }
]
```

Generated bind rules:

```bind
composite sample_composite;

using fuchsia;

primary parent "pdev" {
  fuchsia.COMPATIBLE == "sample,buttons";
}

optional parent "mic-mute" {
  fuchsia.Service == "fuchsia.hardware.gpio.Service";
}
```

Note: If a driver is a composite driver, specifying bind rules under `program.bind` is forbidden. Place all bind rules in the corresponding `use` entries instead.

### 5.2 Explicit node name matching (node_name)

`driver-index` automatically enforces `fuchsia.NAME` parity with a composite parent's `name` whenever the candidate parent publishes `fuchsia.NAME`. Therefore, on composite parents in `use`, `node_name` is only allowed when it is the **sole** bind constraint (no `service`, `protocol`, `one_of`, or other `bind` fields) and its value is a single string matching the parent's `name`, such as bare topological or partition parents that publish no service property:

```json5
use: [
  {
    name: "partition-0",
    bind: {
      node_name: "partition-0"
    }
  }
]
```

Generated bind rules:

```bind
parent "partition-0" {
  fuchsia.NAME == "partition-0";
}
```

`dmlc` rejects `node_name` on a composite parent if the parent already has any other constraint (`service`, `protocol`, or another `bind` field) or if `node_name` is an array or differs from the parent's `name`. For non-composite drivers (`program.bind`), `node_name` accepts any string or array of strings.

---

## 6. Conditional branching and array acceptance

### 6.1 Array acceptance (accept)

To match against any one of multiple acceptable values, pass an array instead of a single scalar. `dmlc` will generate an `accept <property> { ... }` block in bind rules.

```json5
bind: {
  pci: {
    vid: "fuchsia.pci.VID.INTEL",
    did: [ "0x1234", "0x5678" ]
  }
}
```

Generated bind rules:

```bind
fuchsia.pci.VID == fuchsia.pci.VID.INTEL;
accept fuchsia.pci.DID {
  0x1234,
  0x5678,
}
```

Works for `protocol`, `compat`, `node_name` (in non-composite `program.bind`), PCI properties, USB properties, ACPI properties, and custom `rules`.

### 6.2 Conditional branching (one_of)

When matching logic requires branching across different buses or device generations, use `one_of`. `dmlc` inspects each non-last branch's trigger condition and compiles them into `if ... else if ... else ...` statements:

```json5
bind: {
  one_of: [
    {
      pci: {
        vid: "fuchsia.pci.VID.INTEL",
        did: "0x1234"
      }
    },
    {
      pci: {
        class: "0x02",
        subclass: "0x00"
      }
    }
  ]
}
```

Generated bind rules:

```bind
if fuchsia.pci.VID == fuchsia.pci.VID.INTEL {
    fuchsia.pci.DID == 0x1234;
} else {
    fuchsia.pci.CLASS == 0x02;
    fuchsia.pci.SUBCLASS == 0x00;
}
```

Supported trigger properties in `one_of` include:

* `node_name` (`fuchsia.NAME`, in non-composite `program.bind`)
* `acpi.hid` and `acpi.bus_type`
* `compat` (`fuchsia.COMPATIBLE`)
* `protocol` (`fuchsia.BIND_PROTOCOL`)
* `service` (`fuchsia.Service`)
* `pci.vid`, `pci.did`, `pci.class`
* `usb.vid`, `usb.pid`, `usb.class`
* Custom `rules` keys without a first-class shorthand (e.g. `fuchsia.BIND_AUTOBIND`)

When a `one_of` has at least two alternatives, every alternative constrains the exact same set of keys (each at most once) using only `==` / `accept`, all alternatives differ in exactly one key `K`, and every non-last alternative whose single-valued trigger is selected branches on `K` (rather than a shared key), `dmlc` folds the alternatives into a single `accept` list alongside the shared conditions instead of an `if`/`else` chain:

```json5
bind: {
  one_of: [
    { compat: "fuchsia,test-parent" },
    { compat: "fuchsia,test-composite" }
  ]
}
```

Generated bind rules:

```bind
accept fuchsia.COMPATIBLE {
  "fuchsia,test-parent",
  "fuchsia,test-composite",
}
```

### 6.3 Custom rules

Use `rules` to match bind properties that do not have a first-class shorthand. Each entry accepts a single value or an array (emitting `accept`).

Note: `rules` is strictly for bind properties that do not have a first-class shorthand. `dmlc` rejects any key in `rules` that has a dedicated shorthand field (for example, `fuchsia.pci.VID` must use `pci: { vid: ... }` and `fuchsia.NAME` must use `node_name`).

```json5
bind: {
  rules: {
    "fuchsia.BIND_AUTOBIND": 0
  }
}
```

Generated bind rules:

```bind
fuchsia.BIND_AUTOBIND == 0;
```

---

## 7. Real-world before / after examples

### Example 1: Standalone USB mass storage driver

#### Before: Separate files

`meta/usb_mass_storage.cml`:

```json5
{
  include: [
    "inspect/client.shard.cml",
    "syslog/client.shard.cml",
  ],
  program: {
    runner: "driver",
    binary: "driver/usb_mass_storage.so",
    bind: "meta/bind/usb_mass_storage.bindbc",
    colocate: "true",
    default_dispatcher_opts: [ "allow_sync_calls" ],
  },
  capabilities: [
    { service: "fuchsia.hardware.block.volume.Service" }
  ],
  expose: [
    {
      service: "fuchsia.hardware.block.volume.Service",
      from: "self"
    }
  ]
}
```

`meta/usb_mass_storage.bind`:

```bind
using fuchsia.usb;

fuchsia.BIND_PROTOCOL == fuchsia.usb.BIND_PROTOCOL.INTERFACE;
fuchsia.usb.CLASS == fuchsia.usb.CLASS.MASS_STORAGE;
fuchsia.usb.SUBCLASS == 0x06; // SCSI
fuchsia.usb.PROTOCOL == 0x50; // BULK_ONLY
```

#### After: Unified meta/usb_mass_storage.dml

```json5
{
  name: "usb-mass-storage",
  include: [ "driver/dml/usb.constants.dml" ],
  program: {
    colocate: "true",
    default_dispatcher_opts: [ "allow_sync_calls" ],
    bind: {
      protocol: "fuchsia.usb.BIND_PROTOCOL.INTERFACE",
      usb: {
        class: "usb.CLASS.MASS_STORAGE",
        subclass: "usb.MASS_STORAGE_SUBCLASS.SCSI",
        protocol: "usb.MASS_STORAGE_PROTOCOL.BULK_ONLY"
      }
    }
  },
  capabilities: [
    { service: "fuchsia.hardware.block.volume.Service" }
  ],
  expose: [
    {
      service: "fuchsia.hardware.block.volume.Service",
      from: "self"
    }
  ]
}
```

---

### Example 2: Composite buttons driver

#### Before: Separate files

`meta/buttons.cml`:

```json5
{
  include: [
    "inspect/client.shard.cml",
    "syslog/client.shard.cml",
  ],
  program: {
    runner: "driver",
    binary: "driver/buttons.so",
    bind: "meta/bind/buttons.bindbc",
  },
  use: [
    { service: "fuchsia.hardware.platform.device.Service" },
    { service: "fuchsia.hardware.gpio.Service" },
  ],
  capabilities: [
    { service: "fuchsia.input.report.Service" }
  ],
  expose: [
    {
      service: "fuchsia.input.report.Service",
      from: "self"
    }
  ]
}
```

`meta/buttons.bind`:

```bind
composite buttons;

using fuchsia;

primary parent "pdev" {
  fuchsia.COMPATIBLE == "fuchsia,gpio-buttons";
}

optional parent "gpio-init" {
  fuchsia.Service == "fuchsia.gpio.Init";
}

optional parent "volume-up" {
  fuchsia.Service == "fuchsia.hardware.gpio.Service";
  fuchsia.NAME == "volume-up";
}
```

#### After: Unified meta/buttons.dml

```json5
{
  name: "buttons",
  use: [
    {
      service: "fuchsia.hardware.platform.device.Service",
      name: "pdev",
      primary: true,
      bind: {
        compat: "fuchsia,gpio-buttons"
      }
    },
    {
      service: "fuchsia.gpio.Init",
      name: "gpio-init",
      availability: "optional"
    },
    {
      service: "fuchsia.hardware.gpio.Service",
      name: "volume-up",
      availability: "optional"
    }
  ],
  capabilities: [
    { service: "fuchsia.input.report.Service" }
  ],
  expose: [
    {
      service: "fuchsia.input.report.Service",
      from: "self"
    }
  ]
}
```

Notice that:

* `pdev` is explicitly the primary parent.
* `fuchsia.gpio.Init` generates a `fuchsia.Service == "fuchsia.gpio.Init";` bind rule and is automatically filtered out of the generated CML.
* `volume-up` matches `fuchsia.Service == "fuchsia.hardware.gpio.Service";` (and `driver-index` enforces `fuchsia.NAME == "volume-up"` for parents that publish `fuchsia.NAME`).

---

[dfv2]: /docs/development/drivers/dfv2-overview.md
