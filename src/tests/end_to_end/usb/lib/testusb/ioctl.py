#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Linux kernel usbtest ioctl backend for testusb.

Interfaces directly with Linux USB device nodes (/dev/bus/usb/BBB/DDD or
/dev/usbtest) using USBDEVFS ioctls to drive kernel usbtest driver test cases
and bidirectional loopback transfers.
"""

import collections.abc
import contextlib
import ctypes
import ctypes.util
import enum
import errno
import functools
import logging
import os
import select
import time
import typing

from .backend import USBTestBackend
from .models import (
    ALL_TEST_CASES,
    EP0_GENERIC_TESTS,
    USB_DT_CONFIG,
    USB_DT_DEVICE,
    TestParams,
    TestResult,
    TestStatus,
    UsbDescriptorType,
)


@functools.cache
def _get_libc() -> ctypes.CDLL:
    """Load and return C standard library with ioctl types configured."""
    libc_name = ctypes.util.find_library("c") or "libc.so.6"
    libc = ctypes.CDLL(libc_name, use_errno=True)
    libc.ioctl.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_void_p]
    libc.ioctl.restype = ctypes.c_int
    return libc


def _ioc(direction: int, io_type: int, seq_number: int, size: int) -> int:
    """Calculate a Linux ioctl command number from directional/type fields."""
    return (direction << 30) | (io_type << 8) | (seq_number << 0) | (size << 16)


def _iow(type_char: str, seq_number: int, size: int) -> int:
    """Calculate a Linux _IOW ioctl command number."""
    return _ioc(1, ord(type_char), seq_number, size)


def _ior(type_char: str, seq_number: int, size: int) -> int:
    """Calculate a Linux _IOR ioctl command number."""
    return _ioc(2, ord(type_char), seq_number, size)


def _iowr(type_char: str, seq_number: int, size: int) -> int:
    """Calculate a Linux _IOWR ioctl command number."""
    return _ioc(3, ord(type_char), seq_number, size)


def _io(type_char: str, seq_number: int) -> int:
    """Calculate a Linux _IO ioctl command number."""
    return _ioc(0, ord(type_char), seq_number, 0)


class UsbdevfsIoctl(ctypes.Structure):
    """Ctypes representation of struct usbdevfs_ioctl (<linux/usbdevice_fs.h>)."""

    _fields_ = [
        ("ifno", ctypes.c_int),
        ("ioctl_code", ctypes.c_int),
        ("data", ctypes.c_void_p),
    ]


class UsbdevfsSetinterface(ctypes.Structure):
    """Ctypes representation of struct usbdevfs_setinterface (<linux/usbdevice_fs.h>)."""

    _fields_ = [
        ("interface", ctypes.c_uint),
        ("altsetting", ctypes.c_uint),
    ]


class UsbdevfsBulktransfer(ctypes.Structure):
    """Ctypes representation of struct usbdevfs_bulktransfer (<linux/usbdevice_fs.h>)."""

    _fields_ = [
        ("ep", ctypes.c_uint),
        ("len", ctypes.c_uint),
        ("timeout", ctypes.c_uint),
        ("data", ctypes.c_void_p),
    ]


class UsbdevfsCtrltransfer(ctypes.Structure):
    """Ctypes representation of struct usbdevfs_ctrltransfer (<linux/usbdevice_fs.h>)."""

    _fields_ = [
        ("bRequestType", ctypes.c_uint8),
        ("bRequest", ctypes.c_uint8),
        ("wValue", ctypes.c_uint16),
        ("wIndex", ctypes.c_uint16),
        ("wLength", ctypes.c_uint16),
        ("timeout", ctypes.c_uint32),
        ("data", ctypes.c_void_p),
    ]


class UsbdevfsDisconnectClaim(ctypes.Structure):
    """Ctypes representation of struct usbdevfs_disconnect_claim (<linux/usbdevice_fs.h>)."""

    _fields_ = [
        ("interface", ctypes.c_uint),
        ("flags", ctypes.c_uint),
        ("driver", ctypes.c_char * 256),
    ]


class Timeval(ctypes.Structure):
    """Ctypes representation of struct timeval (<sys/time.h>)."""

    _fields_ = [
        ("tv_sec", ctypes.c_long),
        ("tv_usec", ctypes.c_long),
    ]


class UsbtestParam(ctypes.Structure):
    """Ctypes representation of struct usbtest_param (<linux/usb/test.h>)."""

    _fields_ = [
        ("test_num", ctypes.c_uint32),
        ("iterations", ctypes.c_uint32),
        ("length", ctypes.c_uint32),
        ("vary", ctypes.c_uint32),
        ("sglen", ctypes.c_uint32),
        ("duration", Timeval),
    ]


class UsbdevfsUrb(ctypes.Structure):
    """Ctypes representation of struct usbdevfs_urb (<linux/usbdevice_fs.h>).

    This is the request passed to USBDEVFS_SUBMITURB for asynchronous
    transfers. The trailing iso_frame_desc[] array is left out because only
    bulk and interrupt URBs are used.
    """

    _fields_ = [
        ("type", ctypes.c_ubyte),
        ("endpoint", ctypes.c_ubyte),
        ("status", ctypes.c_int),
        ("flags", ctypes.c_uint),
        ("buffer", ctypes.c_void_p),
        ("buffer_length", ctypes.c_int),
        ("actual_length", ctypes.c_int),
        ("start_frame", ctypes.c_int),
        ("number_of_packets", ctypes.c_int),
        ("error_count", ctypes.c_int),
        ("signr", ctypes.c_uint),
        ("usercontext", ctypes.c_void_p),
    ]


USBDEVFS_CONTROL = _iowr("U", 0, ctypes.sizeof(UsbdevfsCtrltransfer))
USBDEVFS_BULK = _iowr("U", 2, ctypes.sizeof(UsbdevfsBulktransfer))
USBDEVFS_SETINTERFACE = _ior("U", 4, ctypes.sizeof(UsbdevfsSetinterface))
USBDEVFS_SETCONFIGURATION = _ior("U", 5, ctypes.sizeof(ctypes.c_uint))
# Asynchronous transfers: SUBMITURB queues a URB and returns immediately,
# REAPURBNDELAY returns a completed URB (or EAGAIN if none has completed yet),
# and DISCARDURB cancels a queued URB.
USBDEVFS_SUBMITURB = _ior("U", 10, ctypes.sizeof(UsbdevfsUrb))
USBDEVFS_DISCARDURB = _io("U", 11)
USBDEVFS_REAPURBNDELAY = _iow("U", 13, ctypes.sizeof(ctypes.c_void_p))
USBDEVFS_CLAIMINTERFACE = _ior("U", 15, ctypes.sizeof(ctypes.c_uint))
USBDEVFS_RELEASEINTERFACE = _ior("U", 16, ctypes.sizeof(ctypes.c_uint))
USBDEVFS_IOCTL = _iowr("U", 18, ctypes.sizeof(UsbdevfsIoctl))
USBTEST_REQUEST = _iowr("U", 100, ctypes.sizeof(UsbtestParam))
USBDEVFS_DISCONNECT_CLAIM = _ior(
    "U", 27, ctypes.sizeof(UsbdevfsDisconnectClaim)
)
USBDEVFS_DISCONNECT = _io("U", 22)
USBDEVFS_CONNECT = _io("U", 23)
USBDEVFS_RESET = _io("U", 20)
USBDEVFS_CLEAR_HALT = _ior("U", 21, ctypes.sizeof(ctypes.c_uint))
USBDEVFS_GET_SPEED = _io("U", 31)

USBDEVFS_DISCONNECT_CLAIM_IF_DRIVER = 0x01

USBDEVFS_URB_TYPE_INTERRUPT = 1
USBDEVFS_URB_TYPE_BULK = 3

USB_DIR_OUT = 0x00
USB_DIR_IN = 0x80


USB_ENDPOINT_XFER_CONTROL = 0x00
USB_ENDPOINT_XFER_ISOC = 0x01
USB_ENDPOINT_XFER_BULK = 0x02
USB_ENDPOINT_XFER_INT = 0x03
USB_ENDPOINT_XFERTYPE_MASK = 0x03


def reset_usb_device(device_path: str) -> bool:
    """Resets a USB device's port with the USBDEVFS_RESET ioctl.

    The host drives a bus reset on the device's port and then reconfigures
    it, without dropping VBUS. The call blocks until the reset completes.

    Args:
        device_path: Path to the usbfs device node (/dev/bus/usb/BBB/DDD).

    Returns:
        True if the kernel could not reset the device in place (e.g. its
        descriptors changed) and logically disconnected it to re-enumerate
        it, which the ioctl reports as ENODEV. False if the device was reset
        in place.

    Raises:
        OSError: If the device node cannot be opened or the ioctl fails.
    """
    fd = os.open(device_path, os.O_RDWR)
    try:
        if _get_libc().ioctl(fd, USBDEVFS_RESET, 0) < 0:
            err = ctypes.get_errno()
            if err == errno.ENODEV:
                return True
            raise OSError(
                err,
                f"USBDEVFS_RESET on {device_path} failed: {os.strerror(err)}",
            )
        return False
    finally:
        os.close(fd)


class MalformedDescriptorError(Exception):
    """Raised when a USB configuration descriptor payload is malformed."""


def iter_descriptors(
    config_descriptor: bytes,
) -> collections.abc.Iterator[bytes]:
    """Yield descriptor chunks from a raw USB configuration descriptor."""
    idx = 0
    total_len = len(config_descriptor)
    while idx < total_len:
        b_length = config_descriptor[idx]
        if b_length < 2 or idx + b_length > total_len:
            raise MalformedDescriptorError(
                f"Malformed descriptor at offset {idx}: length {b_length}, "
                f"total remaining {total_len - idx}"
            )
        yield config_descriptor[idx : idx + b_length]
        idx += b_length


def parse_endpoints_from_config_descriptor(
    config_descriptor: bytes,
    xfer_type: int = USB_ENDPOINT_XFER_BULK,
) -> tuple[int | None, int | None, int | None]:
    """Walk raw USB config descriptor bytes to locate paired endpoints."""
    curr_intf = None
    intf_eps: dict[int, tuple[int | None, int | None]] = {}

    try:
        for descriptor in iter_descriptors(config_descriptor):
            if len(descriptor) < 2:
                continue
            b_descriptor_type = descriptor[1]
            match b_descriptor_type:
                case UsbDescriptorType.INTERFACE:
                    if len(descriptor) >= 9:
                        curr_intf = descriptor[2]
                        if curr_intf not in intf_eps:
                            intf_eps[curr_intf] = (None, None)
                case UsbDescriptorType.ENDPOINT:
                    if len(descriptor) >= 7 and curr_intf is not None:
                        ep_addr = descriptor[2]
                        ep_attr = descriptor[3]
                        if (ep_attr & USB_ENDPOINT_XFERTYPE_MASK) == xfer_type:
                            out_ep, in_ep = intf_eps[curr_intf]
                            if (ep_addr & USB_DIR_IN) != 0 and in_ep is None:
                                intf_eps[curr_intf] = out_ep, ep_addr
                            elif (ep_addr & USB_DIR_IN) == 0 and out_ep is None:
                                intf_eps[curr_intf] = ep_addr, in_ep
                case _:
                    pass
    except MalformedDescriptorError as err:
        _LOGGER.warning(
            "Malformed descriptor encountered while parsing USB endpoints: %s",
            err,
        )
        return None, None, None

    for ifnum, (out_ep, in_ep) in intf_eps.items():
        if out_ep is not None and in_ep is not None:
            assert ifnum is not None
            return out_ep, in_ep, ifnum

    for ifnum, (out_ep, in_ep) in intf_eps.items():
        if out_ep is not None or in_ep is not None:
            assert ifnum is not None
            return out_ep, in_ep, ifnum

    return None, None, None


_LOGGER = logging.getLogger(__name__)

_MAX_USB_INTERFACES: int = 8

# Standard USB Request Codes (USB 2.0 Spec Table 9-4)
_USB_REQ_GET_STATUS: int = 0x00
_USB_REQ_CLEAR_FEATURE: int = 0x01
_USB_REQ_SET_FEATURE: int = 0x03
_USB_REQ_SET_ADDRESS: int = 0x05
_USB_REQ_GET_DESCRIPTOR: int = 0x06
_USB_REQ_SET_DESCRIPTOR: int = 0x07
_USB_REQ_GET_CONFIGURATION: int = 0x08
_USB_REQ_SET_CONFIGURATION: int = 0x09
_USB_REQ_GET_INTERFACE: int = 0x0A
_USB_REQ_SET_INTERFACE: int = 0x0B
_USB_REQ_SYNCH_FRAME: int = 0x0C

# USB Request Types and Recipients
_USB_TYPE_STANDARD: int = 0x00
_USB_TYPE_VENDOR: int = 0x40
_USB_RECIP_DEVICE: int = 0x00
_USB_RECIP_INTERFACE: int = 0x01
_USB_RECIP_ENDPOINT: int = 0x02

# USB Zero Function Vendor Control Loopback Requests. These match the Linux
# usbtest host driver (drivers/usb/misc/usbtest.c) and f_sourcesink gadget.
_USB_ZERO_REQ_CTRL_LOOPBACK_OUT: int = 0x5B
_USB_ZERO_REQ_CTRL_LOOPBACK_IN: int = 0x5C
_CTRL_LOOPBACK_LENGTHS: tuple[int, ...] = (63, 64, 65, 512)

# Standard USB Device & Endpoint Feature Selectors
# [USB 2.0 Specification, Chapter 9, Section 9.4: Standard Device Requests]
_USB_ENDPOINT_HALT: int = 0x00
USB_DEVICE_TEST_MODE: int = 0x02


class UsbTestModeSelector(enum.IntEnum):
    """Standard USB 2.0 Test Mode Selectors.

    Defined in Table 9-7 of
    [USB 2.0 Specification, Chapter 9, Section 9.4.9: Set Feature].
    """

    TEST_J = 0x01
    TEST_K = 0x02
    TEST_SE0_NAK = 0x03
    TEST_PACKET = 0x04
    TEST_FORCE_ENABLE = 0x05


# Number of URBs that run_pipelined_bulk keeps queued in each active
# direction. With 64 KiB transfers this keeps about 1 MiB in flight per
# direction, which is enough to keep a USB 2.0 link busy.
_BULK_PIPELINE_DEPTH: int = 16
# How long to wait for cancelled URBs to come back before giving up.
_URB_CANCEL_TIMEOUT_SECS: float = 1.0
# Period of the payload that run_pipelined_bulk sends in loopback. A prime
# doesn't divide any max packet size, so every packet of a transfer carries
# different bytes and a repeated or reordered packet fails verification.
_LOOPBACK_PATTERN_PERIOD: int = 251

_USB_DT_DEVICE_SIZE: int = 18
_USB_DT_CONFIG_SIZE: int = 9
_DEFAULT_CTRL_TIMEOUT_MS: int = 1000

_SYSFS_SPEED_MAP: dict[str, str] = {
    "1.5": "low",
    "12": "full",
    "480": "high",
    "5000": "super",
    "10000": "super",
}

_USB_SPEED_NAMES: tuple[str, ...] = (
    "unknown",
    "low",
    "full",
    "high",
    "wireless",
    "super",
    "super-plus",
)

_EP0_GENERIC_TESTS: frozenset[int] = EP0_GENERIC_TESTS
_ZERO_BYTE_TRANSFER_TESTS: frozenset[int] = frozenset({0, 9, 10, 13, 14, 21})
_SCATTER_GATHER_TESTS: frozenset[int] = frozenset(
    {5, 6, 7, 8, 11, 12, 27, 28, 30, 31}
)


def _make_ctrl_transfer(
    request_type: int,
    request: int,
    value: int = 0,
    index: int = 0,
    length: int = 0,
    timeout_ms: int = _DEFAULT_CTRL_TIMEOUT_MS,
    data_ptr: int = 0,
) -> UsbdevfsCtrltransfer:
    """Builds and initializes a UsbdevfsCtrltransfer structure."""
    ctrl = UsbdevfsCtrltransfer()
    ctrl.bRequestType = request_type
    ctrl.bRequest = request
    ctrl.wValue = value
    ctrl.wIndex = index
    ctrl.wLength = length
    ctrl.timeout = timeout_ms
    ctrl.data = data_ptr
    return ctrl


def _make_get_descriptor_transfer(
    desc_type: int,
    desc_index: int = 0,
    length: int = 256,
    timeout_ms: int = _DEFAULT_CTRL_TIMEOUT_MS,
    data_ptr: int = 0,
) -> UsbdevfsCtrltransfer:
    """Builds a UsbdevfsCtrltransfer for standard GET_DESCRIPTOR."""
    return _make_ctrl_transfer(
        request_type=USB_DIR_IN | _USB_TYPE_STANDARD | _USB_RECIP_DEVICE,
        request=_USB_REQ_GET_DESCRIPTOR,
        value=(desc_type << 8) | (desc_index & 0xFF),
        index=0,
        length=length,
        timeout_ms=timeout_ms,
        data_ptr=data_ptr,
    )


def _make_get_configuration_transfer(
    timeout_ms: int = _DEFAULT_CTRL_TIMEOUT_MS,
    data_ptr: int = 0,
) -> UsbdevfsCtrltransfer:
    """Builds a UsbdevfsCtrltransfer for standard GET_CONFIGURATION."""
    return _make_ctrl_transfer(
        request_type=USB_DIR_IN | _USB_TYPE_STANDARD | _USB_RECIP_DEVICE,
        request=_USB_REQ_GET_CONFIGURATION,
        value=0,
        index=0,
        length=1,
        timeout_ms=timeout_ms,
        data_ptr=data_ptr,
    )


def _make_set_feature_transfer(
    feature_selector: int,
    index: int = 0,
    recipient: int = _USB_RECIP_DEVICE,
    length: int = 0,
    timeout_ms: int = _DEFAULT_CTRL_TIMEOUT_MS,
    data_ptr: int = 0,
) -> UsbdevfsCtrltransfer:
    """Builds a UsbdevfsCtrltransfer for standard SET_FEATURE."""
    return _make_ctrl_transfer(
        request_type=USB_DIR_OUT | _USB_TYPE_STANDARD | recipient,
        request=_USB_REQ_SET_FEATURE,
        value=feature_selector,
        index=index,
        length=length,
        timeout_ms=timeout_ms,
        data_ptr=data_ptr,
    )


def _make_clear_feature_transfer(
    feature_selector: int,
    index: int = 0,
    recipient: int = _USB_RECIP_DEVICE,
    length: int = 0,
    timeout_ms: int = _DEFAULT_CTRL_TIMEOUT_MS,
    data_ptr: int = 0,
) -> UsbdevfsCtrltransfer:
    """Builds a UsbdevfsCtrltransfer for standard CLEAR_FEATURE."""
    return _make_ctrl_transfer(
        request_type=USB_DIR_OUT | _USB_TYPE_STANDARD | recipient,
        request=_USB_REQ_CLEAR_FEATURE,
        value=feature_selector,
        index=index,
        length=length,
        timeout_ms=timeout_ms,
        data_ptr=data_ptr,
    )


class LoopbackTestId(enum.IntEnum):
    """Test IDs for userspace bidirectional loopback tests."""

    BULK_FIXED = 32
    BULK_VARY = 33
    BULK_SHORT = 34
    BULK_ZLP = 35
    CTRL = 36
    INT_FIXED = 37
    INT_VARY = 38
    INT_SHORT = 39
    INT_ZLP = 40


class InterruptTestId(enum.IntEnum):
    """Test IDs for userspace interrupt source/sink, unlink, and halt tests."""

    SOURCE_SINK_QUEUED = 41
    UNLINK_QUEUED = 42
    HALT_TOGGLE_SYNC = 43


class USBTestIoctlBackend(USBTestBackend):
    """Linux usbtest ioctl backend.

    Interfaces via /dev/bus/usb/BBB/DDD or /dev/usbtest.

    Attributes:
        device_path: Optional path to the USB character device node.
        ifnum: Target USB interface number for test execution.
        is_open: Boolean indicating whether the device is currently opened.
        speed_name: String name of the device operating speed.
        current_config: Currently active configuration value.
    """

    def __init__(self, device_path: str | None = None, ifnum: int = 0) -> None:
        """Initializes the USBTestIoctlBackend.

        Args:
            device_path: Optional path to the USB character device.
            ifnum: Target USB interface number for test execution.
        """
        super().__init__(device_path)
        self.ifnum = ifnum
        self._fd: int | None = None
        self._maxpacket: int | None = None
        self._intr_maxpacket: int | None = None
        # Cancelled URBs that the kernel had not returned yet, by address,
        # each mapped to the URBs and buffers of its transfer. The kernel
        # writes into them when such a URB is reaped, so they must stay alive
        # until then, or until the fd is closed.
        self._orphaned_urbs: dict[int, object] = {}

    def open(self) -> None:
        """Opens the USB character device node and reads device parameters.

        Raises:
            RuntimeError: If no suitable USB device can be discovered, or if
                opening the device node fails due to permissions or OS errors.
        """
        if self.is_open:
            return

        if not self.device_path:
            devices = self.discover_devices()
            if not devices:
                raise RuntimeError(
                    "No USB test devices found on /dev/bus/usb. "
                    "Specify -D <path> or ensure a test gadget is connected."
                )
            self.device_path = devices[0]

        assert self.device_path is not None
        try:
            self._fd = os.open(self.device_path, os.O_RDWR)
        except OSError as e:
            raise RuntimeError(
                f"Failed to open USB device '{self.device_path}': {e}. "
                "Ensure you have write permissions (e.g., sudo chmod 666)."
            ) from e

        self.is_open = True
        try:
            self.speed_name = self.get_speed()
            self.current_config = self.get_configuration()
        except Exception:
            self.is_open = False
            os.close(self._fd)
            self._fd = None
            raise

    def close(self) -> None:
        """Closes the device node and restores kernel driver bindings."""
        if self._fd is not None:
            try:
                # Re-attach kernel drivers across interfaces before closing fd
                self._reconnect_kernel_drivers()
            except OSError as err:
                _LOGGER.debug(
                    "Failed to reconnect kernel drivers on close: %s", err
                )
            finally:
                try:
                    os.close(self._fd)
                except OSError as err:
                    _LOGGER.debug(
                        "Error closing file descriptor %d: %s", self._fd, err
                    )
                self._fd = None
                # Closing the fd frees any URBs still owned by the kernel.
                self._orphaned_urbs.clear()
        self.is_open = False

    def _reconnect_kernel_drivers(self) -> None:
        """Re-bind detached kernel drivers (usbtest) across all interfaces."""
        if self._fd is None:
            return
        cdll = _get_libc()
        for ifnum in range(_MAX_USB_INTERFACES):
            try:
                wrapper = UsbdevfsIoctl()
                wrapper.ifno = ifnum
                wrapper.ioctl_code = USBDEVFS_CONNECT
                wrapper.data = None
                res = cdll.ioctl(
                    self._fd, USBDEVFS_IOCTL, ctypes.byref(wrapper)
                )
                if res < 0:
                    err = ctypes.get_errno()
                    _LOGGER.debug(
                        "USBDEVFS_CONNECT on iface %d error %d: %s",
                        ifnum,
                        err,
                        os.strerror(err),
                    )
            except OSError as err:
                _LOGGER.debug(
                    "Exception during USBDEVFS_CONNECT on iface %d: %s",
                    ifnum,
                    err,
                )

    def get_speed(self) -> str:
        """Queries the USB connection speed of the target device.

        Returns:
            A string describing connection speed ('low', 'full', 'high',
            'super', 'super-plus', or 'unknown').
        """
        if self._fd is None:
            return "unknown"

        try:
            # USBDEVFS_GET_SPEED returns an integer speed code directly
            res = typing.cast(
                int, _get_libc().ioctl(self._fd, USBDEVFS_GET_SPEED, 0)
            )
            if 0 <= res < len(_USB_SPEED_NAMES):
                return _USB_SPEED_NAMES[res]
        except OSError as err:
            _LOGGER.debug("USBDEVFS_GET_SPEED ioctl failed: %s", err)

        # Sysfs fallback
        sysfs_path = self._get_sysfs_device_path()
        if sysfs_path:
            speed_file = os.path.join(sysfs_path, "speed")
            if os.path.exists(speed_file):
                try:
                    with open(speed_file, encoding="utf-8") as f:
                        spd = f.read().strip()
                        return _SYSFS_SPEED_MAP.get(spd, "unknown")
                except OSError as err:
                    _LOGGER.debug("Failed reading sysfs speed file: %s", err)
        return "unknown"

    def _get_sysfs_device_path(self) -> str | None:
        """Finds corresponding /sys/bus/usb/devices/ path for self.device_path.

        Returns:
            The sysfs directory path if resolved, or None.
        """
        if not self.device_path or not os.path.exists("/sys/bus/usb/devices"):
            return None

        # Parse target bus and device numbers from /dev/bus/usb/BBB/DDD
        parts = self.device_path.rstrip("/").split("/")
        if len(parts) < 2:
            return None
        try:
            target_bus = int(parts[-2])
            target_dev = int(parts[-1])
        except ValueError:
            # Non-bus paths like /dev/usbtest do not encode numeric bus/dev
            return None

        try:
            for entry in os.listdir("/sys/bus/usb/devices"):
                sysfs_dir_path = os.path.join("/sys/bus/usb/devices", entry)
                devnum_p = os.path.join(sysfs_dir_path, "devnum")
                busnum_p = os.path.join(sysfs_dir_path, "busnum")
                if os.path.exists(devnum_p) and os.path.exists(busnum_p):
                    with (
                        open(devnum_p, encoding="utf-8") as f1,
                        open(busnum_p, encoding="utf-8") as f2,
                    ):
                        devnum = int(f1.read().strip())
                        busnum = int(f2.read().strip())
                    if target_bus == busnum and target_dev == devnum:
                        return sysfs_dir_path
        except (OSError, ValueError) as err:
            _LOGGER.debug("Failed resolving sysfs device path: %s", err)
        return None

    def _clear_halt(self, ep: int) -> None:
        """Clears stall/halt condition on an endpoint.

        Args:
            ep: Endpoint address to clear halt condition on.
        """
        if self._fd is not None:
            try:
                ep_c = ctypes.c_uint(ep)
                _get_libc().ioctl(
                    self._fd, USBDEVFS_CLEAR_HALT, ctypes.byref(ep_c)
                )
            except OSError as err:
                _LOGGER.debug(
                    "USBDEVFS_CLEAR_HALT failed for ep %#x: %s", ep, err
                )

    @contextlib.contextmanager
    def claimed_interface(self, ifnum: int) -> collections.abc.Iterator[None]:
        """Context manager to claim a USB interface and release it on exit.

        Disconnects existing kernel drivers before claiming, and re-attaches
        them upon exiting the context.

        Args:
            ifnum: USB interface number to claim.

        Yields:
            None once the interface is claimed.

        Raises:
            RuntimeError: If backend is not currently open.
            OSError: If claiming the interface fails.
        """
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        cdll = _get_libc()
        ifno_c = ctypes.c_uint(ifnum)

        # 1. Disconnect existing kernel driver via USBDEVFS_DISCONNECT if bound
        try:
            wrapper = UsbdevfsIoctl()
            wrapper.ifno = ifnum
            wrapper.ioctl_code = USBDEVFS_DISCONNECT
            wrapper.data = None
            cdll.ioctl(self._fd, USBDEVFS_IOCTL, ctypes.byref(wrapper))
        except OSError as err:
            _LOGGER.debug(
                "USBDEVFS_DISCONNECT on iface %d failed: %s", ifnum, err
            )

        # 2. Claim interface in userspace
        res = cdll.ioctl(
            self._fd, USBDEVFS_CLAIMINTERFACE, ctypes.byref(ifno_c)
        )
        if res < 0:
            errno_val = ctypes.get_errno()
            raise OSError(
                errno_val,
                f"Failed to claim interface {ifnum}: errno {errno_val} "
                f"({os.strerror(errno_val)})",
            )

        try:
            yield
        finally:
            # 1. Release userspace claim
            try:
                cdll.ioctl(
                    self._fd, USBDEVFS_RELEASEINTERFACE, ctypes.byref(ifno_c)
                )
            except OSError as err:
                _LOGGER.debug(
                    "USBDEVFS_RELEASEINTERFACE on iface %d failed: %s",
                    ifnum,
                    err,
                )
            # 2. Re-bind kernel driver (usbtest) via USBDEVFS_CONNECT
            try:
                wrapper = UsbdevfsIoctl()
                wrapper.ifno = ifnum
                wrapper.ioctl_code = USBDEVFS_CONNECT
                wrapper.data = None
                cdll.ioctl(self._fd, USBDEVFS_IOCTL, ctypes.byref(wrapper))
            except OSError as err:
                _LOGGER.debug(
                    "USBDEVFS_CONNECT on iface %d failed: %s", ifnum, err
                )

    def set_configuration(self, config_val: int) -> bool:
        """Sets USB configuration using USBDEVFS_SETCONFIGURATION and/or sysfs.

        Args:
            config_val: Target configuration value to activate.

        Returns:
            True if the configuration was successfully set or already active,
            False otherwise.

        Raises:
            RuntimeError: If backend is not currently open.
        """
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        if self.get_configuration() == config_val:
            self.current_config = config_val
            return True

        self._maxpacket = None
        self._intr_maxpacket = None

        cdll = _get_libc()

        # 1. Release userspace claims and disconnect kernel drivers on valid
        # interfaces for this specific USB device node (self._fd). Linux devio
        # proc_setconfig returns -EBUSY if any interface is claimed by userspace
        # or driver.
        # USBDEVFS ioctls are scoped strictly to self._fd
        # (/dev/bus/usb/BBB/DDD), so this does not affect other USB devices on
        # the host.
        for ifnum in self._get_valid_interfaces(config_val):
            ifno_c = ctypes.c_uint(ifnum)
            try:
                cdll.ioctl(
                    self._fd, USBDEVFS_RELEASEINTERFACE, ctypes.byref(ifno_c)
                )
            except OSError as err:
                _LOGGER.debug(
                    "USBDEVFS_RELEASEINTERFACE on iface %d failed: %s",
                    ifnum,
                    err,
                )
            try:
                wrapper = UsbdevfsIoctl()
                wrapper.ifno = ifnum
                wrapper.ioctl_code = USBDEVFS_DISCONNECT
                wrapper.data = None
                cdll.ioctl(self._fd, USBDEVFS_IOCTL, ctypes.byref(wrapper))
            except OSError as err:
                _LOGGER.debug(
                    "USBDEVFS_DISCONNECT on iface %d failed: %s",
                    ifnum,
                    err,
                )

        # 2. Try USBDEVFS_SETCONFIGURATION ioctl
        success = False
        try:
            cfg_c = ctypes.c_uint(config_val)
            res = cdll.ioctl(
                self._fd, USBDEVFS_SETCONFIGURATION, ctypes.byref(cfg_c)
            )
            if res >= 0:
                success = True
        except OSError as err:
            _LOGGER.debug("USBDEVFS_SETCONFIGURATION failed: %s", err)

        # 3. Fallback: try writing to sysfs bConfigurationValue
        if not success:
            sysfs_path = self._get_sysfs_device_path()
            if sysfs_path:
                cfg_file = os.path.join(sysfs_path, "bConfigurationValue")
                if os.path.exists(cfg_file) and os.access(cfg_file, os.W_OK):
                    try:
                        with open(cfg_file, "w", encoding="utf-8") as f:
                            f.write(str(config_val))
                        success = True
                    except OSError as err:
                        _LOGGER.debug(
                            "Failed writing to sysfs bConfigurationValue: %s",
                            err,
                        )

        # Always re-attach kernel drivers on interfaces so usbtest is probed
        self._reconnect_kernel_drivers()

        if success:
            self.current_config = config_val
            return True

        self.current_config = self.get_configuration()
        return self.current_config == config_val

    def get_num_configurations(self) -> int:
        """Gets the number of configurations supported by the device.

        Returns:
            Total number of configurations, defaulting to 1 on failure.
        """
        # 1. Issue standard USB Chapter 9 GET_DESCRIPTOR for Device Descriptor
        if self._fd is not None:
            try:
                desc_buf = ctypes.create_string_buffer(_USB_DT_DEVICE_SIZE)
                ctrl = _make_get_descriptor_transfer(
                    desc_type=USB_DT_DEVICE,
                    length=_USB_DT_DEVICE_SIZE,
                    data_ptr=ctypes.addressof(desc_buf),
                )
                cdll = _get_libc()
                res = cdll.ioctl(self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl))
                if res >= _USB_DT_DEVICE_SIZE:
                    # bNumConfigurations is byte 17 of the Device Descriptor
                    val = desc_buf.raw[17]
                    if val > 0:
                        return val
            except OSError as err:
                _LOGGER.debug("GET_DESCRIPTOR for device failed: %s", err)

        # 2. Sysfs fallback
        sysfs_path = self._get_sysfs_device_path()
        if sysfs_path:
            num_cfg_file = os.path.join(sysfs_path, "bNumConfigurations")
            if os.path.exists(num_cfg_file):
                try:
                    with open(num_cfg_file, encoding="utf-8") as f:
                        val = int(f.read().strip())
                        if val > 0:
                            return val
                except (OSError, ValueError) as err:
                    _LOGGER.debug(
                        "Failed reading sysfs bNumConfigurations: %s", err
                    )

        return 1

    def get_configuration(self) -> int:
        """Queries the currently active USB configuration value.

        Returns:
            The active configuration integer (typically 1 or 2).
        """
        # 1. Issue standard USB Chapter 9 GET_CONFIGURATION request via EP0
        if self._fd is not None:
            try:
                cfg_buf = ctypes.create_string_buffer(1)
                ctrl = _make_get_configuration_transfer(
                    data_ptr=ctypes.addressof(cfg_buf),
                )
                cdll = _get_libc()
                res = cdll.ioctl(self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl))
                if res >= 1:
                    val = cfg_buf.raw[0]
                    self.current_config = val
                    return val
            except OSError as err:
                _LOGGER.debug(
                    "GET_CONFIGURATION control transfer failed: %s", err
                )

        # 2. Sysfs fallback
        sysfs_path = self._get_sysfs_device_path()
        if sysfs_path:
            cfg_file = os.path.join(sysfs_path, "bConfigurationValue")
            if os.path.exists(cfg_file):
                try:
                    with open(cfg_file, encoding="utf-8") as f:
                        val = int(f.read().strip())
                        self.current_config = val
                        return val
                except (OSError, ValueError) as err:
                    _LOGGER.debug(
                        "Failed reading sysfs bConfigurationValue: %s", err
                    )
        return getattr(self, "current_config", 1)

    def _store_maxpacket(self, xfer_type: int, maxp: int) -> None:
        """Caches the wMaxPacketSize discovered for `xfer_type` endpoints."""
        if xfer_type == USB_ENDPOINT_XFER_INT:
            self._intr_maxpacket = maxp
        else:
            self._maxpacket = maxp

    def _parse_endpoints_from_sysfs(
        self,
        sysfs_path: str,
        curr_cfg: int,
        xfer_type: int = USB_ENDPOINT_XFER_BULK,
    ) -> tuple[int | None, int | None, int | None]:
        """Finds OUT and IN endpoints from sysfs interface directories.

        Args:
            sysfs_path: Path to device sysfs directory.
            curr_cfg: Target configuration value to inspect.
            xfer_type: USB endpoint transfer type (USB_ENDPOINT_XFER_BULK or
                USB_ENDPOINT_XFER_INT).

        Returns:
            A tuple of (ep_out, ep_in, target_ifnum).
        """
        expected_type = (
            "interrupt" if xfer_type == USB_ENDPOINT_XFER_INT else "bulk"
        )
        intf_eps: dict[int, dict[str, int]] = {}
        try:
            entries = os.listdir(sysfs_path)
        except OSError as err:
            _LOGGER.debug("Failed listing sysfs path %s: %s", sysfs_path, err)
            return None, None, None

        for item in entries:
            if f":{curr_cfg}." not in item:
                continue
            try:
                item_ifnum = int(item.rpartition(".")[2])
            except ValueError:
                item_ifnum = self.ifnum
            intf_dir = os.path.join(sysfs_path, item)
            if not os.path.isdir(intf_dir):
                continue

            if item_ifnum not in intf_eps:
                intf_eps[item_ifnum] = {}

            try:
                sub_entries = os.listdir(intf_dir)
            except OSError:
                continue

            for sub in sub_entries:
                if not sub.startswith("ep_"):
                    continue
                ep_dir = os.path.join(intf_dir, sub)
                type_file = os.path.join(ep_dir, "type")
                addr_file = os.path.join(ep_dir, "bEndpointAddress")
                if not (
                    os.path.exists(type_file) and os.path.exists(addr_file)
                ):
                    continue

                try:
                    with (
                        open(type_file, encoding="utf-8") as f_t,
                        open(addr_file, encoding="utf-8") as f_a,
                    ):
                        ep_type = f_t.read().strip()
                        addr_val = int(f_a.read().strip(), 16)
                except (OSError, ValueError):
                    continue

                if ep_type.lower() != expected_type:
                    continue

                is_in_ep = bool(addr_val & USB_DIR_IN)
                if is_in_ep and "in" not in intf_eps[item_ifnum]:
                    intf_eps[item_ifnum]["in"] = addr_val
                elif not is_in_ep and "out" not in intf_eps[item_ifnum]:
                    intf_eps[item_ifnum]["out"] = addr_val

                maxp_file = os.path.join(ep_dir, "wMaxPacketSize")
                if os.path.exists(maxp_file):
                    try:
                        with open(maxp_file, encoding="utf-8") as f_m:
                            maxp = int(f_m.read().strip(), 16) & 0x07FF
                            if maxp > 0:
                                intf_eps[item_ifnum]["maxpacket"] = maxp
                    except (ValueError, OSError):
                        pass

        # Prefer the first interface that contains both OUT and IN endpoints
        for ifnum in sorted(intf_eps.keys()):
            eps = intf_eps[ifnum]
            if "out" in eps and "in" in eps:
                if "maxpacket" in eps:
                    self._store_maxpacket(xfer_type, eps["maxpacket"])
                return eps["out"], eps["in"], ifnum

        # Fallback: interface with at least one endpoint
        for ifnum in sorted(intf_eps.keys()):
            eps = intf_eps[ifnum]
            if "out" in eps or "in" in eps:
                if "maxpacket" in eps:
                    self._store_maxpacket(xfer_type, eps["maxpacket"])
                return eps.get("out"), eps.get("in"), ifnum

        return None, None, None

    def _get_valid_interfaces(self, config_val: int | None = None) -> set[int]:
        """Discovers valid interface numbers for the specified configuration.

        Args:
            config_val: Optional configuration value to inspect.

        Returns:
            A set of integer interface numbers present in the configuration.
        """
        interfaces: set[int] = set()
        if config_val is None:
            config_val = (
                getattr(self, "current_config", None)
                or self.get_configuration()
            )

        # 1. Query configuration descriptor via EP0 control transfer
        if self._fd is not None:
            try:
                cfg_idx = max(config_val - 1, 0)
                cdll = _get_libc()

                hdr_buf = ctypes.create_string_buffer(_USB_DT_CONFIG_SIZE)
                ctrl_hdr = _make_get_descriptor_transfer(
                    desc_type=USB_DT_CONFIG,
                    desc_index=cfg_idx,
                    length=_USB_DT_CONFIG_SIZE,
                    data_ptr=ctypes.addressof(hdr_buf),
                )
                res_hdr = cdll.ioctl(
                    self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl_hdr)
                )
                if res_hdr >= _USB_DT_CONFIG_SIZE:
                    raw_hdr = hdr_buf.raw[:res_hdr]
                    total_len = raw_hdr[2] | (raw_hdr[3] << 8)
                    if _USB_DT_CONFIG_SIZE <= total_len <= 4096:
                        full_buf = ctypes.create_string_buffer(total_len)
                        ctrl_full = _make_get_descriptor_transfer(
                            desc_type=USB_DT_CONFIG,
                            desc_index=cfg_idx,
                            length=total_len,
                            data_ptr=ctypes.addressof(full_buf),
                        )
                        res_full = cdll.ioctl(
                            self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl_full)
                        )
                        if res_full >= _USB_DT_CONFIG_SIZE:
                            raw_desc = full_buf.raw[:res_full]
                            for desc in iter_descriptors(raw_desc):
                                if (
                                    len(desc) >= 9
                                    and desc[1] == UsbDescriptorType.INTERFACE
                                ):
                                    interfaces.add(desc[2])
            except (OSError, ValueError) as err:
                _LOGGER.debug(
                    "Failed querying configuration descriptor for "
                    "interfaces: %s",
                    err,
                )

        if interfaces:
            return interfaces

        # 2. Sysfs fallback
        sysfs_path = self._get_sysfs_device_path()
        if sysfs_path and os.path.exists(sysfs_path):
            try:
                for item in os.listdir(sysfs_path):
                    if f":{config_val}." in item:
                        try:
                            ifnum = int(item.rpartition(".")[2])
                            interfaces.add(ifnum)
                        except ValueError:
                            pass
            except OSError as err:
                _LOGGER.debug(
                    "Failed listing sysfs path for interfaces: %s", err
                )

        if interfaces:
            return interfaces

        # Fallback to default ifnum or 0 if nothing discovered
        return {getattr(self, "ifnum", 0)}

    def _find_endpoints(
        self,
        config_val: int | None = None,
        xfer_type: int = USB_ENDPOINT_XFER_BULK,
    ) -> tuple[int | None, int | None, int | None]:
        """Finds first OUT and IN endpoints matching xfer_type for configuration.

        Args:
            config_val: Optional configuration value to target.
            xfer_type: USB endpoint transfer type (USB_ENDPOINT_XFER_BULK or
                USB_ENDPOINT_XFER_INT).

        Returns:
            A tuple of (ep_out, ep_in, target_ifnum).
        """
        ep_out = None
        ep_in = None
        target_ifnum = None
        if config_val is not None:
            curr_cfg = config_val
        elif getattr(self, "current_config", None) is not None:
            curr_cfg = self.current_config
        else:
            curr_cfg = self.get_configuration()

        # 1. Dynamically query configuration descriptor via EP0 control transfer
        if self._fd is not None:
            try:
                cfg_idx = max(curr_cfg - 1, 0)
                cdll = _get_libc()

                # Step 1a: Request 9-byte header to read wTotalLength
                hdr_buf = ctypes.create_string_buffer(_USB_DT_CONFIG_SIZE)
                ctrl_hdr = _make_get_descriptor_transfer(
                    desc_type=USB_DT_CONFIG,
                    desc_index=cfg_idx,
                    length=_USB_DT_CONFIG_SIZE,
                    data_ptr=ctypes.addressof(hdr_buf),
                )

                res_hdr = cdll.ioctl(
                    self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl_hdr)
                )
                if res_hdr >= _USB_DT_CONFIG_SIZE:
                    raw_hdr = hdr_buf.raw[:res_hdr]
                    total_len = raw_hdr[2] | (raw_hdr[3] << 8)
                    if _USB_DT_CONFIG_SIZE <= total_len <= 4096:
                        # Step 1b: Fetch full configuration descriptor
                        full_buf = ctypes.create_string_buffer(total_len)
                        ctrl_full = _make_get_descriptor_transfer(
                            desc_type=USB_DT_CONFIG,
                            desc_index=cfg_idx,
                            length=total_len,
                            data_ptr=ctypes.addressof(full_buf),
                        )
                        res_full = cdll.ioctl(
                            self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl_full)
                        )
                        if res_full >= _USB_DT_CONFIG_SIZE:
                            raw_desc = full_buf.raw[:res_full]
                            (
                                ep_out,
                                ep_in,
                                target_ifnum,
                            ) = parse_endpoints_from_config_descriptor(
                                raw_desc, xfer_type=xfer_type
                            )
                            # Extract wMaxPacketSize only once both endpoints
                            # are found; otherwise the sysfs fallback below
                            # rediscovers them along with their max packet size.
                            if ep_out is not None and ep_in is not None:
                                for desc in iter_descriptors(raw_desc):
                                    if (
                                        len(desc) >= 7
                                        and desc[1] == 0x05
                                        and desc[2] in (ep_out, ep_in)
                                    ):
                                        maxp = (
                                            desc[4] | (desc[5] << 8)
                                        ) & 0x07FF
                                        if maxp > 0:
                                            self._store_maxpacket(
                                                xfer_type, maxp
                                            )
            except (OSError, ValueError) as err:
                _LOGGER.debug(
                    "Failed querying configuration descriptor: %s", err
                )

        # 2. Sysfs fallback if endpoints not found via descriptor query
        if ep_out is None or ep_in is None:
            sysfs_path = self._get_sysfs_device_path()
            if sysfs_path and os.path.exists(sysfs_path):
                ep_out, ep_in, target_ifnum = self._parse_endpoints_from_sysfs(
                    sysfs_path, curr_cfg, xfer_type=xfer_type
                )

        return ep_out, ep_in, target_ifnum

    def _reap_urb(
        self,
        reap_ptr: ctypes.c_void_p,
        poller: select.poll,
        timeout_ms: int,
    ) -> int | None:
        """Waits for the next completed URB and returns its address, or None on timeout."""
        assert self._fd is not None
        cdll = _get_libc()
        while True:
            reap_ptr.value = 0
            res = cdll.ioctl(
                self._fd, USBDEVFS_REAPURBNDELAY, ctypes.byref(reap_ptr)
            )
            if res >= 0:
                return reap_ptr.value or 0
            errno_val = ctypes.get_errno()
            if errno_val == errno.EINTR:
                continue
            if errno_val != errno.EAGAIN:
                raise OSError(
                    errno_val,
                    "REAPURBNDELAY failed: "
                    f"errno {errno_val} ({os.strerror(errno_val)})",
                )
            if not poller.poll(timeout_ms):
                return None

    def _cancel_urbs(
        self,
        in_flight: collections.abc.Mapping[int, tuple[UsbdevfsUrb, object]],
        reap_ptr: ctypes.c_void_p,
        poller: select.poll,
    ) -> None:
        """Cancels in-flight URBs and waits for the kernel to return them.

        Discards every URB in `in_flight` (keyed by URB address, mapping to
        `(urb, keep_alive)`) and reaps them for up to _URB_CANCEL_TIMEOUT_SECS.
        Only URBs that are still not returned are kept alive in _orphaned_urbs
        with their own buffer reference.
        """
        assert self._fd is not None
        cdll = _get_libc()
        remaining = dict(in_flight)
        try:
            for urb, _keep_alive in remaining.values():
                # EINVAL only means that the URB has already completed.
                cdll.ioctl(self._fd, USBDEVFS_DISCARDURB, ctypes.byref(urb))
            deadline = time.monotonic() + _URB_CANCEL_TIMEOUT_SECS
            while remaining:
                # poll() wakes up as soon as a URB completes, so wait for
                # whatever is left of the deadline.
                remaining_ms = int((deadline - time.monotonic()) * 1000)
                try:
                    reaped = self._reap_urb(
                        reap_ptr, poller, max(remaining_ms, 0)
                    )
                except OSError:
                    break
                if reaped is None:
                    break
                remaining.pop(reaped, None)
                self._orphaned_urbs.pop(reaped, None)
        finally:
            # The kernel writes the status and IN data of URBs that are still
            # in flight into their buffers when they are reaped, so keep
            # those buffers alive until then, or until the fd is closed, even
            # if waiting for them was interrupted.
            if remaining:
                _LOGGER.warning(
                    "%d cancelled URBs were not returned within %.1fs",
                    len(remaining),
                    _URB_CANCEL_TIMEOUT_SECS,
                )
                for addr, entry in remaining.items():
                    self._orphaned_urbs[addr] = entry

    @staticmethod
    def _format_urb_status(status: int) -> str:
        """Formats a usbdevfs URB status code with errno text when negative."""
        if status < 0:
            return f"{status} ({os.strerror(-status)})"
        return str(status)

    def _transfer_pipelined_urbs(
        self,
        params: TestParams,
        ep_out: int | None,
        ep_in: int | None,
        verify: bool,
        *,
        urb_type: int = USBDEVFS_URB_TYPE_BULK,
        max_depth: int = _BULK_PIPELINE_DEPTH,
        in_length: int | None = None,
        allow_short_in: bool = False,
        transfers_per_dir: int | None = None,
    ) -> tuple[int, int, str | None]:
        """Runs pipelined bulk or interrupt transfers with several URBs in flight.

        Keeps up to `max_depth` URBs queued per active direction via
        USBDEVFS_SUBMITURB and USBDEVFS_REAPURBNDELAY. If `verify` is set
        (loopback), every received IN buffer is compared against the
        transmitted pattern.
        """
        assert self._fd is not None
        out_len = params.length
        in_len = in_length if in_length is not None else out_len
        target_transfers = (
            transfers_per_dir
            if transfers_per_dir is not None
            else params.iterations
        )
        depth = min(target_transfers, max_depth)
        label = (
            "Interrupt" if urb_type == USBDEVFS_URB_TYPE_INTERRUPT else "Bulk"
        )

        period = _LOOPBACK_PATTERN_PERIOD
        pattern = (bytes(range(period)) * (out_len // period + 1))[:out_len]
        out_buf = ctypes.create_string_buffer(pattern, out_len)
        expected = memoryview(out_buf).cast("B")[:out_len]
        in_bufs: list[ctypes.Array[ctypes.c_char]] = (
            [ctypes.create_string_buffer(in_len) for _ in range(depth)]
            if ep_in is not None
            else []
        )
        received = [memoryview(buf).cast("B")[:in_len] for buf in in_bufs]

        # Queue IN URBs before OUT URBs so the host is ready to receive
        # looped-back data as soon as the device sends it.
        urbs: dict[int, tuple[bool, int, UsbdevfsUrb]] = {}
        initial_addrs: list[int] = []
        for is_in, ep in ((True, ep_in), (False, ep_out)):
            if ep is None:
                continue
            buf_len = in_len if is_in else out_len
            for slot in range(depth):
                buf = in_bufs[slot] if is_in else out_buf
                urb = UsbdevfsUrb(
                    type=urb_type,
                    endpoint=ep,
                    buffer=ctypes.addressof(buf),
                    buffer_length=buf_len,
                )
                addr = ctypes.addressof(urb)
                urbs[addr] = (is_in, slot, urb)
                initial_addrs.append(addr)

        active_dirs = [
            is_in
            for is_in, ep in ((False, ep_out), (True, ep_in))
            if ep is not None
        ]
        submitted = {is_in: 0 for is_in in active_dirs}
        completed = {is_in: 0 for is_in in active_dirs}
        in_flight: set[int] = set()
        total_bytes = 0
        cdll = _get_libc()

        def submit(addr: int) -> None:
            is_in, slot, urb = urbs[addr]
            if verify and is_in:
                received[slot][0] = expected[0] ^ 0xFF
            urb.status = 0
            urb.actual_length = 0
            urb.error_count = 0
            res = cdll.ioctl(self._fd, USBDEVFS_SUBMITURB, ctypes.byref(urb))
            if res < 0:
                err = ctypes.get_errno()
                raise OSError(
                    err, f"SUBMITURB failed: errno {err} ({os.strerror(err)})"
                )
            in_flight.add(addr)
            submitted[is_in] += 1

        poller = select.poll()
        poller.register(self._fd, select.POLLOUT)
        reap_ptr = ctypes.c_void_p()
        error_msg: str | None = None
        try:
            for addr in initial_addrs:
                submit(addr)

            while min(completed.values()) < target_transfers:
                reaped = self._reap_urb(reap_ptr, poller, params.timeout_ms)
                if reaped is None:
                    raise TimeoutError(
                        f"Timed out after {params.timeout_ms}ms waiting for URB completion"
                    )
                if self._orphaned_urbs.pop(reaped, None) is not None:
                    # A URB cancelled by an earlier transfer came back late.
                    continue
                if reaped not in urbs:
                    raise RuntimeError(
                        f"Reaped unknown URB address {reaped:#x}"
                    )
                in_flight.discard(reaped)

                is_in, slot, urb = urbs[reaped]
                direction = "IN" if is_in else "OUT"
                index = completed[is_in]
                expected_len = in_len if is_in else out_len
                if urb.status != 0:
                    raise RuntimeError(
                        f"{label} {direction} transfer {index} failed: status "
                        f"{self._format_urb_status(urb.status)}"
                    )
                if is_in and allow_short_in:
                    if urb.actual_length <= 0:
                        raise RuntimeError(
                            f"{label} {direction} transfer {index} returned "
                            f"{urb.actual_length} bytes"
                        )
                elif urb.actual_length != expected_len:
                    raise RuntimeError(
                        f"{label} {direction} transfer {index} was short: "
                        f"requested {expected_len} bytes, transferred "
                        f"{urb.actual_length} bytes"
                    )
                if verify and is_in and received[slot] != expected:
                    data = bytes(received[slot])
                    offset = next(
                        i
                        for i, (a, b) in enumerate(zip(data, pattern))
                        if a != b
                    )
                    raise RuntimeError(
                        f"Loopback data corruption in transfer {index} at byte "
                        f"{offset}: received {data[offset:offset + 16].hex()} "
                        f"!= sent {pattern[offset:offset + 16].hex()}"
                    )
                total_bytes += urb.actual_length
                completed[is_in] += 1

                if submitted[is_in] < target_transfers:
                    submit(reaped)
        except (OSError, RuntimeError, TimeoutError) as err:
            error_msg = str(err)
        finally:
            self._cancel_urbs(
                {
                    addr: (
                        urbs[addr][2],
                        in_bufs[urbs[addr][1]] if urbs[addr][0] else out_buf,
                    )
                    for addr in in_flight
                },
                reap_ptr,
                poller,
            )

        return (
            total_bytes,
            min(completed.values()),
            error_msg,
        )

    def run_pipelined_bulk(
        self,
        params: TestParams,
        *,
        config_val: int,
        use_out: bool,
        use_in: bool,
        verify_loopback: bool = False,
        test_id: int = 0,
        test_name: str = "BULK_PIPELINED",
        ep_out: int | None = None,
        ep_in: int | None = None,
    ) -> TestResult:
        """Runs pipelined bulk transfers on OUT, IN, or both endpoints.

        Args:
            params: Transfer length, number of transfers per direction, and
                completion timeout.
            config_val: USB configuration to run the transfers in.
            use_out: Whether to run bulk OUT transfers.
            use_in: Whether to run bulk IN transfers.
            verify_loopback: Whether to compare every IN transfer with the
                pattern sent on OUT. Only meaningful in a loopback
                configuration, and requires both `use_out` and `use_in`.
            test_id: Integer test identifier.
            test_name: Human-readable test name.
            ep_out: Optional explicit Bulk OUT endpoint address.
            ep_in: Optional explicit Bulk IN endpoint address.

        Returns:
            TestResult recording status, duration, throughput, and errors.

        Raises:
            RuntimeError: If the backend is not open.
            ValueError: If neither direction is enabled, or if
                `verify_loopback` is set without both directions.
        """
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")
        if not (use_out or use_in):
            raise ValueError("run_pipelined_bulk requires use_out or use_in")
        if verify_loopback and not (use_out and use_in):
            raise ValueError("verify_loopback requires use_out and use_in")

        if self.get_configuration() != config_val:
            if not self.set_configuration(config_val):
                return TestResult(
                    test_id=test_id,
                    test_name=test_name,
                    status=TestStatus.FAIL,
                    duration_secs=0.0,
                    error_message=f"Failed to set Configuration {config_val}",
                )

        disc_out, disc_in, disc_if = self._find_endpoints(config_val=config_val)
        target_out = (ep_out or disc_out) if use_out else None
        target_in = (ep_in or disc_in) if use_in else None
        claim_ifnum = disc_if if disc_if is not None else self.ifnum

        if (use_out and target_out is None) or (use_in and target_in is None):
            return TestResult(
                test_id=test_id,
                test_name=test_name,
                status=TestStatus.ERROR,
                duration_secs=0.0,
                error_message=(
                    "Could not discover required bulk endpoint(s) from "
                    "USB configuration descriptor"
                ),
            )

        with self.claimed_interface(claim_ifnum):
            start_time = time.perf_counter()
            (
                total_bytes,
                iterations_done,
                error_msg,
            ) = self._transfer_pipelined_urbs(
                params,
                ep_out=target_out,
                ep_in=target_in,
                verify=verify_loopback,
            )
            elapsed = time.perf_counter() - start_time
            if error_msg:
                # USBDEVFS_CLEAR_HALT needs the interface to be claimed.
                if target_out is not None:
                    self._clear_halt(target_out)
                if target_in is not None:
                    self._clear_halt(target_in)

        throughput_mbps = (
            (total_bytes * 8 / 1e6) / elapsed if elapsed > 0 else 0.0
        )
        throughput_mbs = (
            (total_bytes / (1024 * 1024)) / elapsed if elapsed > 0 else 0.0
        )

        return TestResult(
            test_id=test_id,
            test_name=test_name,
            status=TestStatus.FAIL if error_msg else TestStatus.PASS,
            duration_secs=elapsed,
            error_message=error_msg,
            iterations_completed=iterations_done,
            bytes_transferred=total_bytes,
            throughput_mbps=throughput_mbps,
            throughput_mbs=throughput_mbs,
        )

    def _default_maxpacket(self, xfer_type: int) -> int:
        """Returns cached or speed-based default wMaxPacketSize."""
        if xfer_type == USB_ENDPOINT_XFER_INT:
            if self._intr_maxpacket is not None:
                return self._intr_maxpacket
            if self.speed_name == "low":
                return 8
            if self.speed_name == "full":
                return 64
            return 512
        if self._maxpacket is not None:
            return self._maxpacket
        if self.speed_name == "high":
            return 512
        if self.speed_name.startswith("super"):
            return 1024
        return 64

    def _run_endpoint_loopback(
        self,
        params: TestParams,
        xfer_type: int,
        length_vary: bool,
        is_short: bool,
        is_zlp: bool,
        test_id: int,
        test_name: str,
        ep_out: int | None,
        ep_in: int | None,
    ) -> TestResult:
        """Executes bidirectional bulk or interrupt loopback via USBDEVFS_BULK."""
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        label = "Interrupt" if xfer_type == USB_ENDPOINT_XFER_INT else "Bulk"

        # Automatically ensure Loopback configuration is active
        num_configs = self.get_num_configurations()
        target_config = (
            2 if num_configs > 1 else (self.get_configuration() or 1)
        )
        if self.get_configuration() != target_config:
            if not self.set_configuration(target_config):
                return TestResult(
                    test_id=test_id,
                    test_name=test_name,
                    status=TestStatus.FAIL,
                    duration_secs=0.0,
                    error_message=(
                        f"Failed to set Configuration {target_config} "
                        "for loopback"
                    ),
                )

        disc_out, disc_in, disc_if = self._find_endpoints(
            config_val=target_config, xfer_type=xfer_type
        )
        ep_out = ep_out or disc_out
        ep_in = ep_in or disc_in

        if disc_out is not None and disc_in is not None:
            assert (
                disc_if is not None
            ), "Interface number must be present when endpoints are discovered"
            claim_ifnum = disc_if
        else:
            claim_ifnum = disc_if if disc_if is not None else self.ifnum

        if ep_out is None or ep_in is None:
            # usb-zero-function exposes interrupt endpoints only when the
            # controller has enough of them (e.g. DWC2 boards fall back to
            # bulk-only), so missing interrupt endpoints are skipped.
            return TestResult(
                test_id=test_id,
                test_name=test_name,
                status=(
                    TestStatus.SKIP
                    if xfer_type == USB_ENDPOINT_XFER_INT
                    else TestStatus.ERROR
                ),
                duration_secs=0.0,
                error_message=(
                    f"Could not discover {label} OUT and {label} IN endpoints from "
                    "USB configuration descriptor"
                ),
            )

        cdll = _get_libc()
        start_time = time.perf_counter()
        total_bytes = 0
        iterations_done = 0
        error_msg = None

        maxpacket = self._default_maxpacket(xfer_type)

        max_buf_len = max(params.length, 65536)
        pattern = bytes((j % 256) for j in range(max_buf_len))
        out_buf = ctypes.create_string_buffer(pattern, max_buf_len)
        in_buf = ctypes.create_string_buffer(max_buf_len)
        mv_out = memoryview(out_buf)
        mv_in = memoryview(in_buf)

        xfer_out = UsbdevfsBulktransfer()
        xfer_out.ep = ep_out
        xfer_out.timeout = params.timeout_ms
        xfer_out.data = ctypes.addressof(out_buf)

        xfer_in = UsbdevfsBulktransfer()
        xfer_in.ep = ep_in
        xfer_in.timeout = params.timeout_ms
        xfer_in.data = ctypes.addressof(in_buf)

        completed_ok = False
        with self.claimed_interface(claim_ifnum):
            try:
                for i in range(params.iterations):
                    # Calculate transfer length
                    if length_vary:
                        step = (
                            params.vary
                            if (params.vary % params.length != 0)
                            else 127
                        )
                        curr_len = ((i * step) % params.length) + 1
                    elif is_short:
                        curr_len = (
                            max(1, maxpacket - 1)
                            if (i % 2 == 0)
                            else maxpacket + 1
                        )
                    elif is_zlp:
                        curr_len = maxpacket
                    else:
                        curr_len = params.length

                    # Write OUT
                    xfer_out.len = curr_len
                    try:
                        res_out = cdll.ioctl(
                            self._fd, USBDEVFS_BULK, ctypes.byref(xfer_out)
                        )
                    except OSError as err:
                        error_msg = f"{label} OUT transfer failed at iteration {i}: {err}"
                        break
                    if res_out < 0:
                        errno_val = ctypes.get_errno()
                        error_msg = (
                            f"{label} OUT write failed at iteration {i}: "
                            f"errno {errno_val} ({os.strerror(errno_val)})"
                        )
                        break
                    if res_out != curr_len:
                        error_msg = (
                            f"{label} OUT short write at iteration {i}: "
                            f"requested {curr_len} bytes, sent {res_out} bytes"
                        )
                        break

                    # Read IN
                    xfer_in.len = curr_len
                    try:
                        res_in = cdll.ioctl(
                            self._fd, USBDEVFS_BULK, ctypes.byref(xfer_in)
                        )
                    except OSError as err:
                        error_msg = f"{label} IN transfer failed at iteration {i}: {err}"
                        break
                    if res_in < 0:
                        errno_val = ctypes.get_errno()
                        error_msg = (
                            f"{label} IN read failed at iteration {i}: "
                            f"errno {errno_val} ({os.strerror(errno_val)})"
                        )
                        break

                    bytes_read = res_in
                    if bytes_read != curr_len:
                        error_msg = (
                            f"Loopback short read at iteration {i}: "
                            f"requested {curr_len} bytes, "
                            f"got {bytes_read} bytes"
                        )
                        break

                    # Compare data integrity via fast memoryview comparison
                    if mv_in[:curr_len] != mv_out[:curr_len]:
                        recv_head = bytes(mv_in[: min(curr_len, 16)]).hex()
                        sent_head = bytes(mv_out[: min(curr_len, 16)]).hex()
                        error_msg = (
                            f"Loopback data corruption at iteration {i}: "
                            f"recv {bytes_read} bytes (head: {recv_head}) != "
                            f"sent {curr_len} bytes (head: {sent_head})"
                        )
                        break

                    total_bytes += curr_len * 2
                    iterations_done += 1
                completed_ok = error_msg is None
            finally:
                if not completed_ok:
                    self._clear_halt(ep_out)
                    self._clear_halt(ep_in)

        elapsed = time.perf_counter() - start_time
        throughput_mbps = (
            (total_bytes * 8 / 1e6) / elapsed if elapsed > 0 else 0.0
        )
        throughput_mbs = (
            (total_bytes / (1024 * 1024)) / elapsed if elapsed > 0 else 0.0
        )

        if error_msg:
            return TestResult(
                test_id=test_id,
                test_name=test_name,
                status=TestStatus.FAIL,
                duration_secs=elapsed,
                error_message=error_msg,
                iterations_completed=iterations_done,
                bytes_transferred=total_bytes,
                throughput_mbps=throughput_mbps,
                throughput_mbs=throughput_mbs,
            )

        return TestResult(
            test_id=test_id,
            test_name=test_name,
            status=TestStatus.PASS,
            duration_secs=elapsed,
            iterations_completed=iterations_done,
            bytes_transferred=total_bytes,
            throughput_mbps=throughput_mbps,
            throughput_mbs=throughput_mbs,
        )

    def run_bulk_loopback(
        self,
        params: TestParams,
        length_vary: bool = False,
        is_short: bool = False,
        is_zlp: bool = False,
        test_id: int = 32,
        test_name: str = "Test 32: LOOPBACK_BULK_FIXED",
        ep_out: int | None = None,
        ep_in: int | None = None,
    ) -> TestResult:
        """Executes bidirectional bulk loopback test via USBDEVFS_BULK."""
        return self._run_endpoint_loopback(
            params=params,
            xfer_type=USB_ENDPOINT_XFER_BULK,
            length_vary=length_vary,
            is_short=is_short,
            is_zlp=is_zlp,
            test_id=test_id,
            test_name=test_name,
            ep_out=ep_out,
            ep_in=ep_in,
        )

    def run_interrupt_loopback(
        self,
        params: TestParams,
        length_vary: bool = False,
        is_short: bool = False,
        is_zlp: bool = False,
        test_id: int = 37,
        test_name: str = "Test 37: LOOPBACK_INT_FIXED",
        ep_out: int | None = None,
        ep_in: int | None = None,
    ) -> TestResult:
        """Executes bidirectional interrupt loopback test via USBDEVFS_BULK."""
        return self._run_endpoint_loopback(
            params=params,
            xfer_type=USB_ENDPOINT_XFER_INT,
            length_vary=length_vary,
            is_short=is_short,
            is_zlp=is_zlp,
            test_id=test_id,
            test_name=test_name,
            ep_out=ep_out,
            ep_in=ep_in,
        )

    def _ensure_source_sink_interrupt_endpoints(
        self, test_id: int, test_name: str
    ) -> tuple[int | None, int | None, int, TestResult | None]:
        """Activates Config 1 and discovers Interrupt OUT and IN endpoints."""
        if self.get_configuration() != 1:
            if not self.set_configuration(1):
                return (
                    None,
                    None,
                    self.ifnum,
                    TestResult(
                        test_id=test_id,
                        test_name=test_name,
                        status=TestStatus.FAIL,
                        duration_secs=0.0,
                        error_message="Failed to set Configuration 1 for interrupt test",
                    ),
                )
        ep_out, ep_in, disc_if = self._find_endpoints(
            config_val=1, xfer_type=USB_ENDPOINT_XFER_INT
        )
        claim_ifnum = disc_if if disc_if is not None else self.ifnum
        if ep_out is None or ep_in is None:
            # usb-zero-function exposes interrupt endpoints only when the
            # controller has enough of them (e.g. DWC2 boards fall back to
            # bulk-only), so missing interrupt endpoints are skipped.
            return (
                None,
                None,
                claim_ifnum,
                TestResult(
                    test_id=test_id,
                    test_name=test_name,
                    status=TestStatus.SKIP,
                    duration_secs=0.0,
                    error_message=(
                        "Could not discover Interrupt OUT and Interrupt IN endpoints "
                        "from USB configuration descriptor"
                    ),
                ),
            )
        return ep_out, ep_in, claim_ifnum, None

    def _unlink_interrupt_urb_batch(
        self,
        *,
        ep_addr: int,
        xfer_len: int,
        depth: int,
        timeout_ms: int,
        iteration: int,
        in_flight: dict[int, tuple[UsbdevfsUrb, ctypes.Array[ctypes.c_char]]],
        reap_ptr: ctypes.c_void_p,
        poller: select.poll,
    ) -> tuple[int, str | None]:
        """Submits, discards, and reaps a batch of interrupt URBs.

        Reaped URBs are removed from `in_flight`; on failure, the URBs left in
        it are still owned by the kernel and must be passed to _cancel_urbs.
        """
        assert self._fd is not None
        cdll = _get_libc()
        is_in = bool(ep_addr & USB_DIR_IN)
        dir_name = "IN" if is_in else "OUT"
        allowed_unlink_statuses = (0, -errno.ENOENT, -errno.ECONNRESET)
        submitted: list[UsbdevfsUrb] = []
        batch_bytes = 0

        for slot in range(depth):
            buf = ctypes.create_string_buffer(xfer_len)
            urb = UsbdevfsUrb()
            urb.type = USBDEVFS_URB_TYPE_INTERRUPT
            urb.endpoint = ep_addr
            urb.buffer = ctypes.addressof(buf)
            urb.buffer_length = xfer_len
            urb_addr = ctypes.addressof(urb)
            in_flight[urb_addr] = (urb, buf)
            res = cdll.ioctl(self._fd, USBDEVFS_SUBMITURB, ctypes.byref(urb))
            if res < 0:
                in_flight.pop(urb_addr, None)
                err = ctypes.get_errno()
                return (
                    batch_bytes,
                    f"Interrupt {dir_name} SUBMITURB (slot {slot}) failed at "
                    f"iteration {iteration}: errno {err} ({os.strerror(err)})",
                )
            submitted.append(urb)

        for urb in reversed(submitted):
            res = cdll.ioctl(self._fd, USBDEVFS_DISCARDURB, ctypes.byref(urb))
            if res < 0:
                err = ctypes.get_errno()
                if err not in (errno.EINVAL, errno.ENOENT):
                    return (
                        batch_bytes,
                        f"Interrupt {dir_name} DISCARDURB failed at "
                        f"iteration {iteration}: errno {err} "
                        f"({os.strerror(err)})",
                    )

        remaining = len(submitted)
        while remaining:
            try:
                reaped_addr = self._reap_urb(reap_ptr, poller, timeout_ms)
            except OSError as reap_err:
                return (
                    batch_bytes,
                    f"Interrupt {dir_name} unlink reap failed at "
                    f"iteration {iteration}: {reap_err}",
                )
            if reaped_addr is None:
                return (
                    batch_bytes,
                    f"Interrupt {dir_name} unlink reap timed out after "
                    f"{timeout_ms}ms at iteration {iteration}",
                )
            if self._orphaned_urbs.pop(reaped_addr, None) is not None:
                # A URB cancelled by an earlier transfer came back late.
                continue
            remaining -= 1
            entry = in_flight.pop(reaped_addr, None)
            if entry is None:
                return (
                    batch_bytes,
                    f"Interrupt {dir_name} reaped unknown URB "
                    f"{reaped_addr:#x} at iteration {iteration}",
                )
            reaped_urb, _buf = entry
            if reaped_urb.status not in allowed_unlink_statuses:
                return (
                    batch_bytes,
                    f"Interrupt {dir_name} unlinked URB completed with "
                    f"unexpected status "
                    f"{self._format_urb_status(reaped_urb.status)} at "
                    f"iteration {iteration}",
                )
            if reaped_urb.actual_length > 0:
                batch_bytes += reaped_urb.actual_length

        return batch_bytes, None

    def run_interrupt_source_sink_queued(
        self,
        params: TestParams,
        test_id: int = 41,
        test_name: str = "Test 41: INT_SOURCE_SINK_QUEUED",
    ) -> TestResult:
        """Sustains pipelined async Interrupt OUT and IN URBs in Source/Sink mode."""
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        (
            ep_out,
            ep_in,
            claim_ifnum,
            err_res,
        ) = self._ensure_source_sink_interrupt_endpoints(test_id, test_name)
        if err_res is not None:
            return err_res
        assert ep_out is not None
        assert ep_in is not None

        intr_mps = self._default_maxpacket(USB_ENDPOINT_XFER_INT)
        depth = min(max(params.sglen, 1), 32)
        in_len = max(intr_mps, (params.length // intr_mps) * intr_mps)

        start_time = time.perf_counter()
        completed_ok = False
        with self.claimed_interface(claim_ifnum):
            try:
                (
                    total_bytes,
                    completed_per_dir,
                    error_msg,
                ) = self._transfer_pipelined_urbs(
                    params,
                    ep_out,
                    ep_in,
                    verify=False,
                    urb_type=USBDEVFS_URB_TYPE_INTERRUPT,
                    max_depth=depth,
                    in_length=in_len,
                    allow_short_in=True,
                    transfers_per_dir=params.iterations * depth,
                )
                completed_ok = error_msg is None
            finally:
                if not completed_ok:
                    self._clear_halt(ep_out)
                    self._clear_halt(ep_in)

        elapsed = time.perf_counter() - start_time
        iterations_done = completed_per_dir // depth
        throughput_mbps = (
            (total_bytes * 8 / 1e6) / elapsed if elapsed > 0 else 0.0
        )
        throughput_mbs = (
            (total_bytes / (1024 * 1024)) / elapsed if elapsed > 0 else 0.0
        )
        return TestResult(
            test_id=test_id,
            test_name=test_name,
            status=TestStatus.FAIL
            if error_msg is not None
            else TestStatus.PASS,
            duration_secs=elapsed,
            error_message=error_msg,
            iterations_completed=iterations_done,
            bytes_transferred=total_bytes,
            throughput_mbps=throughput_mbps,
            throughput_mbs=throughput_mbs,
        )

    def run_interrupt_unlink(
        self,
        params: TestParams,
        test_id: int = 42,
        test_name: str = "Test 42: INT_UNLINK_QUEUED",
    ) -> TestResult:
        """Submits queued Interrupt IN/OUT URBs, unlinks them, and verifies recovery."""
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        (
            ep_out,
            ep_in,
            claim_ifnum,
            err_res,
        ) = self._ensure_source_sink_interrupt_endpoints(test_id, test_name)
        if err_res is not None:
            return err_res
        assert ep_out is not None
        assert ep_in is not None

        cdll = _get_libc()
        intr_mps = self._default_maxpacket(USB_ENDPOINT_XFER_INT)
        depth = min(max(params.sglen, 2), 16)
        out_len = params.length
        in_len = max(intr_mps, (params.length // intr_mps) * intr_mps)

        recovery_buf = ctypes.create_string_buffer(intr_mps)
        start_time = time.perf_counter()
        total_bytes = 0
        iterations_done = 0
        error_msg: str | None = None
        in_flight: dict[
            int, tuple[UsbdevfsUrb, ctypes.Array[ctypes.c_char]]
        ] = {}
        reap_ptr = ctypes.c_void_p()
        poller = select.poll()
        poller.register(self._fd, select.POLLOUT)
        completed_ok = False

        with self.claimed_interface(claim_ifnum):
            try:
                for i in range(params.iterations):
                    for ep_addr, xfer_len in (
                        (ep_in, in_len),
                        (ep_out, out_len),
                    ):
                        (
                            batch_bytes,
                            error_msg,
                        ) = self._unlink_interrupt_urb_batch(
                            ep_addr=ep_addr,
                            xfer_len=xfer_len,
                            depth=depth,
                            timeout_ms=params.timeout_ms,
                            iteration=i,
                            in_flight=in_flight,
                            reap_ptr=reap_ptr,
                            poller=poller,
                        )
                        total_bytes += batch_bytes
                        if error_msg is not None:
                            break
                    if error_msg is not None:
                        break

                    # Verify both Interrupt OUT and Interrupt IN rings recover cleanly
                    for ep_addr, is_in, dir_name in (
                        (ep_out, False, "OUT"),
                        (ep_in, True, "IN"),
                    ):
                        xfer = UsbdevfsBulktransfer()
                        xfer.ep = ep_addr
                        xfer.len = intr_mps
                        xfer.timeout = params.timeout_ms
                        xfer.data = ctypes.addressof(recovery_buf)
                        res = cdll.ioctl(
                            self._fd, USBDEVFS_BULK, ctypes.byref(xfer)
                        )
                        if res < 0:
                            err = ctypes.get_errno()
                            error_msg = (
                                f"Interrupt {dir_name} post-unlink recovery "
                                f"transfer failed at iteration {i}: errno {err} "
                                f"({os.strerror(err)})"
                            )
                            break
                        if not is_in and res != intr_mps:
                            error_msg = (
                                f"Interrupt OUT post-unlink recovery short "
                                f"write at iteration {i}: expected {intr_mps}, "
                                f"got {res}"
                            )
                            break
                        if is_in and res <= 0:
                            error_msg = (
                                f"Interrupt IN post-unlink recovery zero read "
                                f"at iteration {i}: got {res}"
                            )
                            break
                        total_bytes += res

                    if error_msg is not None:
                        break
                    iterations_done += 1
                completed_ok = error_msg is None
            finally:
                self._cancel_urbs(
                    in_flight,
                    reap_ptr,
                    poller,
                )
                in_flight.clear()
                if not completed_ok:
                    self._clear_halt(ep_out)
                    self._clear_halt(ep_in)

        elapsed = time.perf_counter() - start_time
        return TestResult(
            test_id=test_id,
            test_name=test_name,
            status=TestStatus.FAIL
            if error_msg is not None
            else TestStatus.PASS,
            duration_secs=elapsed,
            error_message=error_msg,
            iterations_completed=iterations_done,
            bytes_transferred=total_bytes,
        )

    def run_interrupt_halt_toggle_sync(
        self,
        params: TestParams,
        test_id: int = 43,
        test_name: str = "Test 43: INT_HALT_TOGGLE_SYNC",
    ) -> TestResult:
        """Exercises Interrupt OUT/IN ENDPOINT_HALT, EPIPE, CLEAR_HALT, and toggle sync."""
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        (
            ep_out,
            ep_in,
            claim_ifnum,
            err_res,
        ) = self._ensure_source_sink_interrupt_endpoints(test_id, test_name)
        if err_res is not None:
            return err_res
        assert ep_out is not None
        assert ep_in is not None

        cdll = _get_libc()
        intr_mps = self._default_maxpacket(USB_ENDPOINT_XFER_INT)
        pkt_buf = ctypes.create_string_buffer(intr_mps)
        status_buf = ctypes.create_string_buffer(2)

        start_time = time.perf_counter()
        total_bytes = 0
        iterations_done = 0
        error_msg: str | None = None
        completed_ok = False

        def set_endpoint_halt(
            ep_addr: int, dir_name: str, context: str
        ) -> str | None:
            assert self._fd is not None
            set_halt = _make_set_feature_transfer(
                feature_selector=_USB_ENDPOINT_HALT,
                index=ep_addr,
                recipient=_USB_RECIP_ENDPOINT,
                timeout_ms=params.timeout_ms,
            )
            if (
                cdll.ioctl(self._fd, USBDEVFS_CONTROL, ctypes.byref(set_halt))
                < 0
            ):
                err = ctypes.get_errno()
                return (
                    f"Interrupt {dir_name} SET_FEATURE(ENDPOINT_HALT) "
                    f"failed {context}: errno {err} ({os.strerror(err)})"
                )
            return None

        def clear_endpoint_halt(
            ep_addr: int, dir_name: str, context: str
        ) -> str | None:
            assert self._fd is not None
            ep_c = ctypes.c_uint(ep_addr)
            if (
                cdll.ioctl(self._fd, USBDEVFS_CLEAR_HALT, ctypes.byref(ep_c))
                < 0
            ):
                err = ctypes.get_errno()
                return (
                    f"Interrupt {dir_name} USBDEVFS_CLEAR_HALT failed "
                    f"{context}: errno {err} ({os.strerror(err)})"
                )
            return None

        def check_endpoint_status(
            ep_addr: int,
            dir_name: str,
            expected_status: int,
            phase: str,
            iteration: int,
        ) -> str | None:
            assert self._fd is not None
            # Pre-fill with a non-matching sentinel (0x00 when expecting halted,
            # 0xFF when expecting cleared) so stale buffer contents cannot pass.
            ctypes.memset(status_buf, 0x00 if expected_status else 0xFF, 2)
            get_status = _make_ctrl_transfer(
                request_type=USB_DIR_IN
                | _USB_TYPE_STANDARD
                | _USB_RECIP_ENDPOINT,
                request=_USB_REQ_GET_STATUS,
                value=0,
                index=ep_addr,
                length=2,
                timeout_ms=params.timeout_ms,
                data_ptr=ctypes.addressof(status_buf),
            )
            res_stat = cdll.ioctl(
                self._fd, USBDEVFS_CONTROL, ctypes.byref(get_status)
            )
            if res_stat < 0:
                err = ctypes.get_errno()
                return (
                    f"Interrupt {dir_name} GET_STATUS {phase} "
                    f"failed at iteration {iteration}: errno {err} "
                    f"({os.strerror(err)})"
                )
            if res_stat != 2:
                raw_hex = status_buf.raw[: max(res_stat, 0)].hex()
                return (
                    f"Interrupt {dir_name} GET_STATUS {phase} "
                    f"returned unexpected length at iteration {iteration} "
                    f"(res={res_stat}, raw={raw_hex!r}, "
                    f"expected=0x{expected_status:04x})"
                )
            actual_status = int.from_bytes(status_buf.raw[:2], "little")
            if actual_status != expected_status:
                return (
                    f"Interrupt {dir_name} GET_STATUS {phase} "
                    f"returned unexpected status at iteration {iteration} "
                    f"(status=0x{actual_status:04x}, "
                    f"expected=0x{expected_status:04x})"
                )
            return None

        def run_endpoint_cycle(
            ep_addr: int, dir_name: str, iteration: int
        ) -> tuple[int, str | None]:
            assert self._fd is not None
            ep_bytes = 0
            xfer = UsbdevfsBulktransfer()
            xfer.ep = ep_addr
            xfer.len = intr_mps
            xfer.timeout = params.timeout_ms
            xfer.data = ctypes.addressof(pkt_buf)

            # 1. Advance toggle/sequence to 1 before halting so a missing
            # toggle/sequence reset on CLEAR_HALT is exposed (deterministically
            # via SuperSpeed sequence numbers; on USB 2.0 Source/Sink, a
            # 1-packet DATA0/DATA1 mismatch can still be absorbed by
            # duplicate-packet ACK/discard).
            res_pre = cdll.ioctl(self._fd, USBDEVFS_BULK, ctypes.byref(xfer))
            if res_pre < 0:
                err = ctypes.get_errno()
                return (
                    ep_bytes,
                    f"Interrupt {dir_name} pre-halt transfer failed at "
                    f"iteration {iteration}: errno {err} ({os.strerror(err)})",
                )
            if res_pre != intr_mps:
                return (
                    ep_bytes,
                    f"Interrupt {dir_name} pre-halt transfer short at "
                    f"iteration {iteration}: expected {intr_mps}, got {res_pre}",
                )
            ep_bytes += res_pre

            # 2. Set ENDPOINT_HALT via standard SET_FEATURE
            err_msg = set_endpoint_halt(
                ep_addr, dir_name, f"at iteration {iteration}"
            )
            if err_msg is not None:
                return ep_bytes, err_msg

            # 3. Verify GET_STATUS(ENDPOINT) reports 0x0001 (Halt bit == 1,
            # reserved bits D1..D15 == 0 per USB 2.0/3.x §9.4.5).
            err_msg = check_endpoint_status(
                ep_addr, dir_name, 0x0001, "after SET_HALT", iteration
            )
            if err_msg is not None:
                return ep_bytes, err_msg

            # 4. Verify transfer against halted endpoint fails with EPIPE
            res_halted = cdll.ioctl(self._fd, USBDEVFS_BULK, ctypes.byref(xfer))
            if res_halted >= 0:
                return (
                    ep_bytes,
                    f"Interrupt {dir_name} transfer on halted endpoint "
                    f"expected EPIPE at iteration {iteration}, got res={res_halted}",
                )
            err_halted = ctypes.get_errno()
            if err_halted != errno.EPIPE:
                return (
                    ep_bytes,
                    f"Interrupt {dir_name} transfer on halted endpoint "
                    f"expected EPIPE at iteration {iteration}, got errno "
                    f"{err_halted} ({os.strerror(err_halted)})",
                )

            # 5. Clear halt via USBDEVFS_CLEAR_HALT (resets host + device toggle/seq)
            err_msg = clear_endpoint_halt(
                ep_addr, dir_name, f"at iteration {iteration}"
            )
            if err_msg is not None:
                return ep_bytes, err_msg

            # 6. Verify GET_STATUS(ENDPOINT) reports 0x0000 (Halt bit == 0,
            # reserved bits D1..D15 == 0).
            err_msg = check_endpoint_status(
                ep_addr, dir_name, 0x0000, "after CLEAR_HALT", iteration
            )
            if err_msg is not None:
                return ep_bytes, err_msg

            # 7. Execute two consecutive transfers to verify DATA0/DATA1 (or seq 0/1) sync
            for pkt_idx in range(2):
                res_rec = cdll.ioctl(
                    self._fd, USBDEVFS_BULK, ctypes.byref(xfer)
                )
                if res_rec < 0:
                    err = ctypes.get_errno()
                    return (
                        ep_bytes,
                        f"Interrupt {dir_name} post-halt recovery packet "
                        f"{pkt_idx} failed at iteration {iteration}: errno {err} "
                        f"({os.strerror(err)})",
                    )
                if res_rec != intr_mps:
                    return (
                        ep_bytes,
                        f"Interrupt {dir_name} post-halt recovery packet "
                        f"{pkt_idx} short at iteration {iteration}: expected "
                        f"{intr_mps}, got {res_rec}",
                    )
                ep_bytes += res_rec

            return ep_bytes, None

        def run_all() -> str | None:
            nonlocal total_bytes, iterations_done
            # Establish a known DATA0 / sequence-0 baseline on both endpoints
            # before iteration 0 so even a single-iteration run after prior
            # Config 1 traffic starts from a known toggle/sequence state.
            # Halt before clearing so controllers that ignore CLEAR_HALT on
            # unhalted endpoints (e.g. DWC3) still execute a real clear-stall.
            for ep_addr, dir_name in ((ep_out, "OUT"), (ep_in, "IN")):
                err_msg = set_endpoint_halt(
                    ep_addr, dir_name, "during baseline reset"
                )
                if err_msg is not None:
                    return err_msg
                err_msg = clear_endpoint_halt(
                    ep_addr, dir_name, "during baseline reset"
                )
                if err_msg is not None:
                    return err_msg

            for i in range(params.iterations):
                for ep_addr, dir_name in ((ep_out, "OUT"), (ep_in, "IN")):
                    ep_bytes, err_msg = run_endpoint_cycle(ep_addr, dir_name, i)
                    total_bytes += ep_bytes
                    if err_msg is not None:
                        return err_msg
                iterations_done += 1
            return None

        with self.claimed_interface(claim_ifnum):
            try:
                error_msg = run_all()
                completed_ok = error_msg is None
            finally:
                if not completed_ok:
                    self._clear_halt(ep_out)
                    self._clear_halt(ep_in)

        elapsed = time.perf_counter() - start_time
        return TestResult(
            test_id=test_id,
            test_name=test_name,
            status=TestStatus.FAIL
            if error_msg is not None
            else TestStatus.PASS,
            duration_secs=elapsed,
            error_message=error_msg,
            iterations_completed=iterations_done,
            bytes_transferred=total_bytes,
        )

    def run_control_loopback(
        self,
        params: TestParams,
        test_id: int = 36,
        test_name: str = "Test 36: LOOPBACK_CTRL",
    ) -> TestResult:
        """Executes bidirectional EP0 control loopback test via USBDEVFS_CONTROL.

        Sends unaligned and MPS-aligned control-write (0x5b) and control-read
        (0x5c) vendor requests across payload lengths (63, 64, 65, 512 bytes)
        and verifies payload integrity.

        Args:
            params: Parameters controlling iterations and timeout.
            test_id: Integer test identifier.
            test_name: Human-readable test name.

        Returns:
            TestResult recording status, duration, throughput, and errors.

        Raises:
            RuntimeError: If backend is not open.
        """
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        num_configs = self.get_num_configurations()
        target_config = (
            2 if num_configs > 1 else (self.get_configuration() or 1)
        )
        if self.get_configuration() != target_config:
            if not self.set_configuration(target_config):
                return TestResult(
                    test_id=test_id,
                    test_name=test_name,
                    status=TestStatus.FAIL,
                    duration_secs=0.0,
                    error_message=(
                        f"Failed to set Configuration {target_config} "
                        "for control loopback"
                    ),
                )

        cdll = _get_libc()
        start_time = time.perf_counter()
        total_bytes = 0
        iterations_done = 0
        error_msg = None

        max_buf_len = max(_CTRL_LOOPBACK_LENGTHS)
        pattern = bytes((j % 256) for j in range(max_buf_len))
        out_buf = ctypes.create_string_buffer(pattern, max_buf_len)
        in_buf = ctypes.create_string_buffer(max_buf_len)
        mv_out = memoryview(out_buf)
        mv_in = memoryview(in_buf)

        for i in range(params.iterations):
            for curr_len in _CTRL_LOOPBACK_LENGTHS:
                ctypes.memset(in_buf, 0, curr_len)

                ctrl_out = _make_ctrl_transfer(
                    request_type=USB_DIR_OUT
                    | _USB_TYPE_VENDOR
                    | _USB_RECIP_DEVICE,
                    request=_USB_ZERO_REQ_CTRL_LOOPBACK_OUT,
                    length=curr_len,
                    timeout_ms=params.timeout_ms,
                    data_ptr=ctypes.addressof(out_buf),
                )
                try:
                    res_out = cdll.ioctl(
                        self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl_out)
                    )
                except OSError as err:
                    error_msg = (
                        f"Control OUT transfer (wLength={curr_len}) failed "
                        f"at iteration {i}: {err}"
                    )
                    break
                if res_out < 0:
                    errno_val = ctypes.get_errno()
                    error_msg = (
                        f"Control OUT write (wLength={curr_len}) failed "
                        f"at iteration {i}: errno {errno_val} "
                        f"({os.strerror(errno_val)})"
                    )
                    break
                if res_out != curr_len:
                    error_msg = (
                        f"Control OUT short write (wLength={curr_len}) "
                        f"at iteration {i}: requested {curr_len} bytes, "
                        f"sent {res_out} bytes"
                    )
                    break

                ctrl_in = _make_ctrl_transfer(
                    request_type=USB_DIR_IN
                    | _USB_TYPE_VENDOR
                    | _USB_RECIP_DEVICE,
                    request=_USB_ZERO_REQ_CTRL_LOOPBACK_IN,
                    length=curr_len,
                    timeout_ms=params.timeout_ms,
                    data_ptr=ctypes.addressof(in_buf),
                )
                try:
                    res_in = cdll.ioctl(
                        self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl_in)
                    )
                except OSError as err:
                    error_msg = (
                        f"Control IN transfer (wLength={curr_len}) failed "
                        f"at iteration {i}: {err}"
                    )
                    break
                if res_in < 0:
                    errno_val = ctypes.get_errno()
                    error_msg = (
                        f"Control IN read (wLength={curr_len}) failed "
                        f"at iteration {i}: errno {errno_val} "
                        f"({os.strerror(errno_val)})"
                    )
                    break
                if res_in != curr_len:
                    error_msg = (
                        f"Control loopback short read (wLength={curr_len}) "
                        f"at iteration {i}: requested {curr_len} bytes, "
                        f"got {res_in} bytes"
                    )
                    break

                if mv_in[:curr_len] != mv_out[:curr_len]:
                    recv_head = bytes(mv_in[: min(curr_len, 16)]).hex()
                    sent_head = bytes(mv_out[: min(curr_len, 16)]).hex()
                    error_msg = (
                        f"Control loopback data corruption (wLength={curr_len})"
                        f" at iteration {i}: recv {res_in} bytes "
                        f"(head: {recv_head}) != sent {curr_len} bytes "
                        f"(head: {sent_head})"
                    )
                    break

                total_bytes += curr_len * 2

            if error_msg:
                break
            iterations_done += 1

        elapsed = time.perf_counter() - start_time
        throughput_mbps = (
            (total_bytes * 8 / 1e6) / elapsed if elapsed > 0 else 0.0
        )
        throughput_mbs = (
            (total_bytes / (1024 * 1024)) / elapsed if elapsed > 0 else 0.0
        )

        if error_msg:
            return TestResult(
                test_id=test_id,
                test_name=test_name,
                status=TestStatus.FAIL,
                duration_secs=elapsed,
                error_message=error_msg,
                iterations_completed=iterations_done,
                bytes_transferred=total_bytes,
                throughput_mbps=throughput_mbps,
                throughput_mbs=throughput_mbs,
            )

        return TestResult(
            test_id=test_id,
            test_name=test_name,
            status=TestStatus.PASS,
            duration_secs=elapsed,
            iterations_completed=iterations_done,
            bytes_transferred=total_bytes,
            throughput_mbps=throughput_mbps,
            throughput_mbs=throughput_mbs,
        )

    def reset_device(self) -> bool:
        """Issues a USB port reset to the device via USBDEVFS_RESET.

        Per [USB 2.0 Specification, Chapter 7, Section 7.1.20: Test Mode Support],
        exiting a USB 2.0 test mode requires a bus reset or power cycle.

        Returns:
            True if USBDEVFS_RESET succeeded, False otherwise.

        Raises:
            RuntimeError: If the backend is not currently open.
        """
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        try:
            res = _get_libc().ioctl(self._fd, USBDEVFS_RESET, 0)
            if res < 0:
                errno_val = ctypes.get_errno()
                if errno_val == errno.ENODEV:
                    self._maxpacket = None
                    self._intr_maxpacket = None
                    return True
                _LOGGER.debug(
                    "USBDEVFS_RESET failed with errno %d (%s)",
                    errno_val,
                    os.strerror(errno_val),
                )
                return False
            self._maxpacket = None
            self._intr_maxpacket = None
            return True
        except OSError as err:
            _LOGGER.debug("USBDEVFS_RESET raised OSError: %s", err)
            return False

    def run_test_mode_negative(
        self,
        params: TestParams | None = None,
        test_id: int = 0,
        test_name: str = "Test Mode: Negative Checks",
    ) -> TestResult:
        """Verifies EP0 stalls on invalid USB_DEVICE_TEST_MODE requests.

        Issues direct USBDEVFS_CONTROL transfers testing invalid test mode
        selectors (0x00, >= 0x06), non-zero wIndex[7:0], and
        CLEAR_FEATURE(USB_DEVICE_TEST_MODE) per
        [USB 2.0 Specification, Chapter 9, Section 9.4.9: Set Feature] and
        [USB 2.0 Specification, Chapter 9, Section 9.4.1: Clear Feature],
        verifying that each control transfer fails with errno.EPIPE (EP0
        protocol stall) and that EP0 remains responsive afterward.

        Args:
            params: Optional TestParams controlling iteration count and timeout.
            test_id: Integer test identifier for reporting.
            test_name: Human-readable test name for reporting.

        Returns:
            TestResult recording status, duration, and completed iterations.

        Raises:
            RuntimeError: If the backend is not currently open.
        """
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        iterations = params.iterations if params is not None else 1
        timeout_ms = (
            params.timeout_ms
            if params is not None
            else _DEFAULT_CTRL_TIMEOUT_MS
        )

        negative_cases: tuple[tuple[str, UsbdevfsCtrltransfer], ...] = (
            (
                "SET_FEATURE(TEST_MODE, selector=0x00)",
                _make_set_feature_transfer(
                    feature_selector=USB_DEVICE_TEST_MODE,
                    index=0x0000,
                    timeout_ms=timeout_ms,
                ),
            ),
            (
                "SET_FEATURE(TEST_MODE, selector=0x06)",
                _make_set_feature_transfer(
                    feature_selector=USB_DEVICE_TEST_MODE,
                    index=0x06 << 8,
                    timeout_ms=timeout_ms,
                ),
            ),
            (
                "SET_FEATURE(TEST_MODE, selector=0xc0)",
                _make_set_feature_transfer(
                    feature_selector=USB_DEVICE_TEST_MODE,
                    index=0xC0 << 8,
                    timeout_ms=timeout_ms,
                ),
            ),
            (
                "SET_FEATURE(TEST_MODE, non-zero wIndex[7:0])",
                _make_set_feature_transfer(
                    feature_selector=USB_DEVICE_TEST_MODE,
                    index=(int(UsbTestModeSelector.TEST_J) << 8) | 0x01,
                    timeout_ms=timeout_ms,
                ),
            ),
            (
                "CLEAR_FEATURE(TEST_MODE, wIndex=0x0000)",
                _make_clear_feature_transfer(
                    feature_selector=USB_DEVICE_TEST_MODE,
                    index=0x0000,
                    timeout_ms=timeout_ms,
                ),
            ),
            (
                "CLEAR_FEATURE(TEST_MODE, wIndex=TEST_J<<8)",
                _make_clear_feature_transfer(
                    feature_selector=USB_DEVICE_TEST_MODE,
                    index=int(UsbTestModeSelector.TEST_J) << 8,
                    timeout_ms=timeout_ms,
                ),
            ),
        )

        cdll = _get_libc()
        cfg_buf = ctypes.create_string_buffer(1)
        ctrl_cfg = _make_get_configuration_transfer(
            timeout_ms=timeout_ms,
            data_ptr=ctypes.addressof(cfg_buf),
        )

        start_time = time.perf_counter()
        iterations_done = 0
        error_msg: str | None = None

        for i in range(iterations):
            for label, ctrl in negative_cases:
                try:
                    res = cdll.ioctl(
                        self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl)
                    )
                except OSError as err:
                    if err.errno == errno.EPIPE:
                        continue
                    error_msg = f"{label} failed at iteration {i}: {err}"
                    break

                if res >= 0:
                    error_msg = (
                        f"{label} unexpectedly succeeded at iteration {i} "
                        f"(returned {res}); expected EP0 stall (EPIPE)"
                    )
                    break

                errno_val = ctypes.get_errno()
                if errno_val != errno.EPIPE:
                    error_msg = (
                        f"{label} failed at iteration {i} with errno "
                        f"{errno_val} ({os.strerror(errno_val)}); "
                        f"expected errno {errno.EPIPE} (EPIPE)"
                    )
                    break

            if error_msg is not None:
                break

            # Verify EP0 recovers from the protocol stall and has not entered
            # test mode by issuing a standard GET_CONFIGURATION request.
            try:
                res_cfg = cdll.ioctl(
                    self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl_cfg)
                )
            except OSError as err:
                error_msg = (
                    "GET_CONFIGURATION recovery check failed at iteration "
                    f"{i}: {err}"
                )
                break

            if res_cfg < 1:
                errno_val = ctypes.get_errno()
                error_msg = (
                    "EP0 unresponsive after negative test mode checks at "
                    f"iteration {i}: GET_CONFIGURATION returned {res_cfg}, "
                    f"errno {errno_val} ({os.strerror(errno_val)})"
                )
                break

            iterations_done += 1

        elapsed = time.perf_counter() - start_time
        if error_msg is not None:
            return TestResult(
                test_id=test_id,
                test_name=test_name,
                status=TestStatus.FAIL,
                duration_secs=elapsed,
                error_message=error_msg,
                iterations_completed=iterations_done,
            )

        return TestResult(
            test_id=test_id,
            test_name=test_name,
            status=TestStatus.PASS,
            duration_secs=elapsed,
            iterations_completed=iterations_done,
        )

    def run_test_mode(
        self,
        selector: int = UsbTestModeSelector.TEST_SE0_NAK,
        reset_after: bool = True,
        reset_callback: collections.abc.Callable[[], None] | None = None,
        timeout_ms: int = _DEFAULT_CTRL_TIMEOUT_MS,
        test_id: int = 0,
        test_name: str | None = None,
    ) -> TestResult:
        """Executes an opt-in positive SET_FEATURE(USB_DEVICE_TEST_MODE) check.

        Sends SET_FEATURE(USB_DEVICE_TEST_MODE) with a valid test mode selector
        in wIndex[15:8] per
        [USB 2.0 Specification, Chapter 9, Section 9.4.9: Set Feature],
        verifies the Status stage succeeds, and resets or power-cycles the
        port afterward to exit test mode per
        [USB 2.0 Specification, Chapter 7, Section 7.1.20: Test Mode Support].

        Args:
            selector: Valid USB 2.0 test mode selector in range 1..5
                (UsbTestModeSelector.TEST_J..TEST_FORCE_ENABLE).
            reset_after: If True and reset_callback is None, issues
                USBDEVFS_RESET via reset_device() after entering test mode.
            reset_callback: Optional callback to reset or power-cycle the USB
                port after entering test mode. Takes precedence over
                reset_after when provided.
            timeout_ms: Control transfer timeout in milliseconds.
            test_id: Integer test identifier for reporting.
            test_name: Optional human-readable test name for reporting.

        Returns:
            TestResult recording status and duration.

        Raises:
            RuntimeError: If the backend is not currently open.
            ValueError: If selector is not a valid UsbTestModeSelector (1..5).
        """
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        try:
            mode_selector = UsbTestModeSelector(selector)
        except ValueError as err:
            raise ValueError(
                f"Invalid USB 2.0 test mode selector {selector:#x}; expected "
                "1..5 (TEST_J..TEST_FORCE_ENABLE)"
            ) from err

        if test_name is None:
            test_name = f"Test Mode: {mode_selector.name}"

        ctrl = _make_set_feature_transfer(
            feature_selector=USB_DEVICE_TEST_MODE,
            index=int(mode_selector) << 8,
            timeout_ms=timeout_ms,
        )

        start_time = time.perf_counter()
        try:
            res = _get_libc().ioctl(
                self._fd, USBDEVFS_CONTROL, ctypes.byref(ctrl)
            )
        except OSError as err:
            elapsed = time.perf_counter() - start_time
            return TestResult(
                test_id=test_id,
                test_name=test_name,
                status=TestStatus.ERROR,
                duration_secs=elapsed,
                error_message=str(err),
            )

        if res < 0:
            elapsed = time.perf_counter() - start_time
            errno_val = ctypes.get_errno()
            return TestResult(
                test_id=test_id,
                test_name=test_name,
                status=TestStatus.FAIL,
                duration_secs=elapsed,
                error_message=(
                    f"SET_FEATURE(TEST_MODE={mode_selector.name}) failed: "
                    f"errno {errno_val} ({os.strerror(errno_val)})"
                ),
            )

        if reset_callback is not None:
            try:
                reset_callback()
            except Exception as err:  # pylint: disable=broad-except
                elapsed = time.perf_counter() - start_time
                return TestResult(
                    test_id=test_id,
                    test_name=test_name,
                    status=TestStatus.FAIL,
                    duration_secs=elapsed,
                    error_message=(
                        f"Port reset callback failed after entering "
                        f"{mode_selector.name}: {err}"
                    ),
                )
        elif reset_after:
            if not self.reset_device():
                elapsed = time.perf_counter() - start_time
                return TestResult(
                    test_id=test_id,
                    test_name=test_name,
                    status=TestStatus.FAIL,
                    duration_secs=elapsed,
                    error_message=(
                        f"USBDEVFS_RESET failed after entering "
                        f"{mode_selector.name}"
                    ),
                )

        elapsed = time.perf_counter() - start_time
        return TestResult(
            test_id=test_id,
            test_name=test_name,
            status=TestStatus.PASS,
            duration_secs=elapsed,
            iterations_completed=1,
        )

    def run_test(self, test_id: int, params: TestParams) -> TestResult:
        """Executes a single test case against the target USB device.

        Args:
            test_id: Integer identifier of the test case to execute.
            params: Parameters controlling iteration count, buffer length, etc.

        Returns:
            A TestResult recording execution outcome and metrics.

        Raises:
            RuntimeError: If the backend is not currently open.
        """
        if not self.is_open or self._fd is None:
            raise RuntimeError("Backend is not open")

        test_case = ALL_TEST_CASES.get(test_id)
        test_name = test_case.name if test_case else f"Test {test_id}"

        # Dispatch userspace loopback and interrupt tests (32..43) via pattern matching
        match test_id:
            case LoopbackTestId.BULK_FIXED:
                return self.run_bulk_loopback(
                    params,
                    length_vary=False,
                    test_id=test_id,
                    test_name=test_name,
                )
            case LoopbackTestId.BULK_VARY:
                return self.run_bulk_loopback(
                    params,
                    length_vary=True,
                    test_id=test_id,
                    test_name=test_name,
                )
            case LoopbackTestId.BULK_SHORT:
                return self.run_bulk_loopback(
                    params,
                    is_short=True,
                    test_id=test_id,
                    test_name=test_name,
                )
            case LoopbackTestId.BULK_ZLP:
                return self.run_bulk_loopback(
                    params,
                    is_zlp=True,
                    test_id=test_id,
                    test_name=test_name,
                )
            case LoopbackTestId.CTRL:
                return self.run_control_loopback(
                    params,
                    test_id=test_id,
                    test_name=test_name,
                )
            case LoopbackTestId.INT_FIXED:
                return self.run_interrupt_loopback(
                    params,
                    length_vary=False,
                    test_id=test_id,
                    test_name=test_name,
                )
            case LoopbackTestId.INT_VARY:
                return self.run_interrupt_loopback(
                    params,
                    length_vary=True,
                    test_id=test_id,
                    test_name=test_name,
                )
            case LoopbackTestId.INT_SHORT:
                return self.run_interrupt_loopback(
                    params,
                    is_short=True,
                    test_id=test_id,
                    test_name=test_name,
                )
            case LoopbackTestId.INT_ZLP:
                return self.run_interrupt_loopback(
                    params,
                    is_zlp=True,
                    test_id=test_id,
                    test_name=test_name,
                )
            case InterruptTestId.SOURCE_SINK_QUEUED:
                return self.run_interrupt_source_sink_queued(
                    params,
                    test_id=test_id,
                    test_name=test_name,
                )
            case InterruptTestId.UNLINK_QUEUED:
                return self.run_interrupt_unlink(
                    params,
                    test_id=test_id,
                    test_name=test_name,
                )
            case InterruptTestId.HALT_TOGGLE_SYNC:
                return self.run_interrupt_halt_toggle_sync(
                    params,
                    test_id=test_id,
                    test_name=test_name,
                )

        # For bulk endpoint tests targeting Source/Sink endpoints (EP1),
        # ensure Configuration 1 is active.
        # EP0 generic control tests can run on either configuration.
        if test_id not in _EP0_GENERIC_TESTS and self.get_configuration() != 1:
            if not self.set_configuration(1):
                return TestResult(
                    test_id=test_id,
                    test_name=test_name,
                    status=TestStatus.FAIL,
                    duration_secs=0.0,
                    error_message="Failed to set Configuration 1 for test",
                )

        # Prepare UsbtestParam
        param = UsbtestParam()
        param.test_num = test_id
        param.length = params.length
        param.vary = params.vary
        param.sglen = params.sglen
        param.iterations = params.iterations

        # Prepare UsbdevfsIoctl wrapper
        wrapper = UsbdevfsIoctl()
        wrapper.ifno = self.ifnum
        wrapper.ioctl_code = USBTEST_REQUEST
        wrapper.data = ctypes.addressof(param)

        start_time = time.perf_counter()
        try:
            res = _get_libc().ioctl(
                self._fd, USBDEVFS_IOCTL, ctypes.byref(wrapper)
            )
            elapsed = time.perf_counter() - start_time

            if res < 0:
                err = ctypes.get_errno()
                if err == errno.EOPNOTSUPP:
                    return TestResult(
                        test_id=test_id,
                        test_name=test_name,
                        status=TestStatus.SKIP,
                        duration_secs=elapsed,
                        error_message=(
                            f"Operation not supported by kernel usbtest "
                            f"driver (errno {err} EOPNOTSUPP)"
                        ),
                    )
                elif err == errno.ENOTTY:
                    return TestResult(
                        test_id=test_id,
                        test_name=test_name,
                        status=TestStatus.FAIL,
                        duration_secs=elapsed,
                        error_message=(
                            "usbtest driver is not bound to interface "
                            "(errno 25 ENOTTY). Ensure usbtest kernel module "
                            "is loaded."
                        ),
                    )
                err_str = os.strerror(err)
                return TestResult(
                    test_id=test_id,
                    test_name=test_name,
                    status=TestStatus.FAIL,
                    duration_secs=elapsed,
                    error_message=f"ioctl failed with errno {err} ({err_str})",
                )

            # Use duration from kernel if available, else elapsed
            kernel_duration = param.duration.tv_sec + (
                param.duration.tv_usec / 1e6
            )
            duration = kernel_duration if kernel_duration > 0 else elapsed

            # Calculate bytes transferred and throughput
            if test_id in _ZERO_BYTE_TRANSFER_TESTS:
                bytes_transferred = 0
                throughput_mbps = 0.0
                throughput_mbs = 0.0
            else:
                sg_mult = (
                    param.sglen
                    if (param.sglen > 0 and test_id in _SCATTER_GATHER_TESTS)
                    else 1
                )
                bytes_transferred = param.iterations * sg_mult * params.length
                throughput_mbps = (
                    (bytes_transferred * 8 / 1e6) / duration
                    if duration > 0
                    else 0.0
                )
                throughput_mbs = (
                    (bytes_transferred / (1024 * 1024)) / duration
                    if duration > 0
                    else 0.0
                )

            return TestResult(
                test_id=test_id,
                test_name=test_name,
                status=TestStatus.PASS,
                duration_secs=duration,
                iterations_completed=param.iterations,
                bytes_transferred=bytes_transferred,
                throughput_mbps=throughput_mbps,
                throughput_mbs=throughput_mbs,
            )
        except OSError as e:
            elapsed = time.perf_counter() - start_time
            return TestResult(
                test_id=test_id,
                test_name=test_name,
                status=TestStatus.ERROR,
                duration_secs=elapsed,
                error_message=str(e),
            )
