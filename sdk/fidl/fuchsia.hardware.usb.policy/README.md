# USB Hardware Policy FIDL interfaces

The fuchsia.hardware.usb.policy interfaces are the portions of the USB
policy solution that are served by driver components.

`Controller` (`Service`) is served by drivers that directly interact with
USB controller hardware (such as dwc3). `RoleWatcher` (`RoleService`) is
served by USB PHY or role-reporting drivers to expose passive reconciled
data-role telemetry.

Planned expansions of these interfaces include additional categories of
information flow, such as watchdog behavior and driver restarts during
testing and observed failures.
