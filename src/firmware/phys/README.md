# firmware/phys -- Boot shims built on the Zircon phys environment

This directory holds the layer over the core phys runtime and libraries in
[`//zircon/kernel/phys`] that exists in specific service of boot shims and
related firmware logic.

Code here may depend on `//zircon/kernel/phys`. Outside of tests, the reverse is
not allowed.

[`//zircon/kernel/phys`]: /zircon/kernel/phys
