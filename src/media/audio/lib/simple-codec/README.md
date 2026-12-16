# An implementation of the audio codec protocol

This library is a C++ implementation of the audio codec protocol for both servers and clients.
The goal is to facilitate simple codec drivers writing and usage.

On the server side, i.e. the audio codec driver, this library simplifies publishing the composite
device, and provides C++ hooks to be overridden by the driver implementing the protocol.
Users of the library should only need to subclass the SimpleCodecServer class and implement
Initialization and Shutdown methods, and respond to protocol messages in their overloaded methods.

On the client side, i.e. the audio DAI controller driver communicating with an audio codec, this
library provides C++ synchronous versions of the protocol functions. Users of the library
should intantiate a SimpleCodecClient class and use it to query the codec capabilities and configure
it by calling the appropiate methods.

In the board configuration file, instantiate a composite codec device with binding rules for the
codec service and the `product_name` the driver returns from `GetInfo()`, which the library
publishes as `bind_fuchsia::NAME`, for instance:

```cpp
const std::vector<fuchsia_driver_framework::BindRule2> kCodecRules = {
    fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.audio.CodecService"),
    fdf::MakeAcceptBindRule(bind_fuchsia::NAME, "TAS2770"),
};
```

If there are more than one instance of the same codec in the system, also specify a non-zero
`bind_fuchsia::ID` value returned by each instance of the driver in `DriverIds.instance_count`,
for instance:

```cpp
const std::vector<fuchsia_driver_framework::BindRule2> kCodecWooferRules = {
    fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.audio.CodecService"),
    fdf::MakeAcceptBindRule(bind_fuchsia::NAME, "TAS5720"),
    fdf::MakeAcceptBindRule(bind_fuchsia::ID, 1u),
};
```
