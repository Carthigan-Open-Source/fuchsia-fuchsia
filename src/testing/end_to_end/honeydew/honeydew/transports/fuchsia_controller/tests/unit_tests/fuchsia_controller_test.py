# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for honeydew.transports.fuchsia_controller.py."""

import ast
import inspect
import ipaddress
import math
import multiprocessing
import textwrap
import unittest
from typing import Any
from unittest import mock

import fuchsia_controller_py as fuchsia_controller
from honeydew import affordances_capable, errors
from honeydew.transports.ffx import config as ffx_config
from honeydew.transports.fuchsia_controller import errors as fc_errors
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing import custom_types
from mobly import signals
from parameterized import parameterized

_TARGET_NAME: str = "fuchsia-emulator"

_IPV6: str = "fe80::4fce:3102:ef13:888c%1"
_IPV6_OBJ: ipaddress.IPv6Address = ipaddress.IPv6Address(_IPV6)

_SSH_ADDRESS: ipaddress.IPv6Address = _IPV6_OBJ
_SSH_PORT = 8022
_TARGET_IP_PORT = custom_types.IpPort(ip=_SSH_ADDRESS, port=_SSH_PORT)


_INPUT_ARGS: dict[str, Any] = {
    "target_name": _TARGET_NAME,
    "target_ip_port": _TARGET_IP_PORT,
    "BuildInfo": custom_types.FidlEndpoint(
        "/core/build-info", "fuchsia.buildinfo.Provider"
    ),
}

_SHARED_DATA: str = "/tmp/shared_data"

_MOCK_ARGS: dict[str, Any] = {
    "ffx_config_data": ffx_config.FfxConfigData(
        logs_dir="/tmp/logs",
        binary_path="/bin/ffx",
        logs_level="debug",
        enable_usb=False,
        usb_socket_path=None,
        usb_driver_autostart=False,
        subtools_search_path=None,
        proxy_timeout_secs=None,
        ssh_keepalive_timeout=None,
        ssh_private_keys=["/tmp/fuchsia_ed25519"],
        ssh_public_keys=None,
        shared_data=_SHARED_DATA,
    ),
}


# pylint: disable=protected-access
class FuchsiaControllerTests(unittest.TestCase):
    """Unit tests for honeydew.transports.fuchsia_controller.py."""

    def setUp(self) -> None:
        super().setUp()

        with mock.patch.object(
            fuchsia_controller.Context,
            "target_wait",
            autospec=True,
        ) as mock_target_wait:
            self.fuchsia_controller_obj_wo_device_ip = (
                fc_transport.FuchsiaController(
                    target_name=_INPUT_ARGS["target_name"],
                    ffx_config_data=_MOCK_ARGS["ffx_config_data"],
                )
            )
        mock_target_wait.assert_called()

        mock_target_wait.reset_mock()

        with (
            mock.patch.object(
                fuchsia_controller.Context,
                "target_wait",
                autospec=True,
            ) as mock_target_wait,
        ):
            self.device_address_change = mock.MagicMock(
                spec=affordances_capable.FuchsiaDeviceAddressChange
            )

            self.fuchsia_controller_obj_with_device_ip = (
                fc_transport.FuchsiaController(
                    target_name=_INPUT_ARGS["target_name"],
                    target_addr=_INPUT_ARGS["target_ip_port"],
                    ffx_config_data=_MOCK_ARGS["ffx_config_data"],
                    device_address_change=self.device_address_change,
                )
            )
        mock_target_wait.assert_called()
        self.device_address_change.register_for_on_device_address_change.assert_called_once()

    def test_init_with_target_addr_raises_when_no_device_address_change(
        self,
    ) -> None:
        """Test case for FuchsiaController() when called with target_addr and no device_address_change."""
        with self.assertRaises(ValueError):
            fc_transport.FuchsiaController(
                target_name=_INPUT_ARGS["target_name"],
                target_addr=_INPUT_ARGS["target_ip_port"],
                ffx_config_data=_MOCK_ARGS["ffx_config_data"],
            )

    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    def test_init_bounds_check_connection_timeout(
        self,
        mock_check_connection: mock.Mock,
        mock_create_context: mock.Mock,
    ) -> None:
        """Test case verifying FuchsiaController.__init__() bounds check_connection()."""
        fc_obj = fc_transport.FuchsiaController(
            target_name=_INPUT_ARGS["target_name"],
            ffx_config_data=_MOCK_ARGS["ffx_config_data"],
        )
        mock_create_context.assert_called_once_with(fc_obj)
        mock_check_connection.assert_called_once_with(
            fc_obj,
            timeout=fc_transport._INIT_CHECK_CONNECTION_TIMEOUT_SECS,
        )

    def test_create_context(self) -> None:
        """Test case for fuchsia_controller_transport.create_context()."""
        self.fuchsia_controller_obj_with_device_ip.create_context()
        self.assertIsNone(
            self.fuchsia_controller_obj_with_device_ip.ctx._directory
        )

    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    def test_on_device_address_change(
        self,
        mock_check_connection: mock.Mock,
        mock_create_context: mock.Mock,
    ) -> None:
        """Test case for _on_device_address_change()."""
        new_ip_port = custom_types.IpPort(
            ip=ipaddress.ip_address("127.0.0.1"), port=8022
        )
        self.fuchsia_controller_obj_with_device_ip._on_device_address_change(
            new_ip_port
        )
        self.assertEqual(
            self.fuchsia_controller_obj_with_device_ip._target_addr,
            new_ip_port,
        )
        self.assertEqual(
            self.fuchsia_controller_obj_with_device_ip._target,
            str(new_ip_port),
        )
        mock_create_context.assert_called_once_with(
            self.fuchsia_controller_obj_with_device_ip
        )
        mock_check_connection.assert_called_once_with(
            self.fuchsia_controller_obj_with_device_ip,
            timeout=fc_transport._ADDRESS_CHANGE_CHECK_CONNECTION_TIMEOUT_SECS,
        )

    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    def test_on_device_address_change_usb(
        self,
        mock_check_connection: mock.Mock,
        mock_create_context: mock.Mock,
    ) -> None:
        """Test case for _on_device_address_change() with UsbAddress."""
        new_usb = custom_types.UsbAddress(target_id=42)
        self.fuchsia_controller_obj_with_device_ip._on_device_address_change(
            new_usb
        )
        self.assertEqual(
            self.fuchsia_controller_obj_with_device_ip._target_addr,
            new_usb,
        )
        self.assertEqual(
            self.fuchsia_controller_obj_with_device_ip._target,
            "usb:cid:42",
        )
        mock_create_context.assert_called_once_with(
            self.fuchsia_controller_obj_with_device_ip
        )
        mock_check_connection.assert_called_once_with(
            self.fuchsia_controller_obj_with_device_ip,
            timeout=fc_transport._ADDRESS_CHANGE_CHECK_CONNECTION_TIMEOUT_SECS,
        )

    @mock.patch.object(
        fuchsia_controller.Context,
        "target_wait",
        autospec=True,
    )
    def test_set_available_and_address_change_recovery(
        self,
        mock_target_wait: mock.Mock,
    ) -> None:
        """Verifies set_available(False) guards FC methods, skips address-change reconnect, and refreshes on recovery."""
        fc_obj = self.fuchsia_controller_obj_with_device_ip
        self.assertTrue(fc_obj.is_available)
        invalid_value: Any = "false"
        with self.assertRaises(TypeError):
            fc_obj.set_available(invalid_value)

        try:
            fc_obj.set_available(False)
            self.assertFalse(fc_obj.is_available)
            with self.assertRaises(errors.NotEnabledError):
                _ = fc_obj.ctx
            with self.assertRaises(errors.NotEnabledError):
                fc_obj.ctx = mock.MagicMock(spec=fuchsia_controller.Context)
            with self.assertRaises(errors.NotEnabledError):
                fc_obj.create_context()
            with self.assertRaises(errors.NotEnabledError):
                fc_obj.check_connection(timeout=5)
            with self.assertRaises(errors.NotEnabledError):
                fc_obj.connect_device_proxy(
                    custom_types.FidlEndpoint("/core/foo", "fuchsia.Foo")
                )
            with self.assertRaises(errors.NotEnabledError):
                fc_obj.channel_create()
            with self.assertRaises(errors.NotEnabledError):
                fc_obj.socket_create()

            new_usb = custom_types.UsbAddress(target_id=42)
            with mock.patch.object(
                fc_obj, "create_context", wraps=fc_obj.create_context
            ) as mock_create_context:
                fc_obj._on_device_address_change(new_usb)
                self.assertEqual(fc_obj._target_addr, new_usb)
                self.assertEqual(fc_obj._target, "usb:cid:42")
                self.assertTrue(fc_obj._context_stale)
                mock_create_context.assert_not_called()
                mock_target_wait.assert_not_called()

                fc_obj.set_available(True)
                self.assertTrue(fc_obj.is_available)
                fc_obj.check_connection(timeout=5)
                mock_create_context.assert_called_once_with()
                mock_target_wait.assert_called_once()
                self.assertFalse(fc_obj._context_stale)

                # Even without an address change, re-enabling marks context stale.
                fc_obj.set_available(False)
                fc_obj.set_available(True)
                self.assertTrue(fc_obj._context_stale)
                mock_create_context.reset_mock()

                with mock.patch.object(
                    fuchsia_controller.Context,
                    "connect_device_proxy",
                    autospec=True,
                ) as mock_connect_proxy:
                    fc_obj.connect_device_proxy(
                        custom_types.FidlEndpoint("/core/foo", "fuchsia.Foo")
                    )
                mock_create_context.assert_called_once_with()
                self.assertFalse(fc_obj._context_stale)
                mock_connect_proxy.assert_called_once_with(
                    fc_obj.ctx, "/core/foo", "fuchsia.Foo"
                )

                # Verify channel_create, socket_create, and direct ctx access
                # all refresh a stale context automatically via the ctx property.
                with (
                    mock.patch.object(
                        fuchsia_controller.Context,
                        "channel_create",
                        autospec=True,
                    ) as mock_channel_create,
                    mock.patch.object(
                        fuchsia_controller.Context,
                        "socket_create",
                        autospec=True,
                    ) as mock_socket_create,
                ):
                    for label, invoke, expected_mock in (
                        (
                            "channel_create",
                            fc_obj.channel_create,
                            mock_channel_create,
                        ),
                        (
                            "socket_create",
                            fc_obj.socket_create,
                            mock_socket_create,
                        ),
                        ("ctx", lambda: fc_obj.ctx, None),
                    ):
                        with self.subTest(method=label):
                            fc_obj.set_available(False)
                            fc_obj.set_available(True)
                            self.assertTrue(fc_obj._context_stale)
                            mock_create_context.reset_mock()
                            invoke()
                            mock_create_context.assert_called_once_with()
                            self.assertFalse(fc_obj._context_stale)
                            if expected_mock is not None:
                                expected_mock.assert_called_once_with(
                                    fc_obj.ctx
                                )

                # Assigning ctx directly while available clears _context_stale.
                fc_obj.set_available(False)
                fc_obj.set_available(True)
                self.assertTrue(fc_obj._context_stale)
                mock_ctx = mock.MagicMock(spec=fuchsia_controller.Context)
                fc_obj.ctx = mock_ctx
                self.assertFalse(fc_obj._context_stale)
                self.assertIs(fc_obj.ctx, mock_ctx)
        finally:
            fc_obj.set_available(True)

    def test_all_ctx_access_goes_through_ctx_property(self) -> None:
        """Verifies FuchsiaController methods access self.ctx rather than self._ctx directly."""
        source = textwrap.dedent(
            inspect.getsource(fc_transport.FuchsiaController)
        )
        tree = ast.parse(source)
        class_def = tree.body[0]
        self.assertIsInstance(class_def, ast.ClassDef)
        assert isinstance(class_def, ast.ClassDef)

        allowed_private_ctx_methods = {"ctx", "create_context"}
        violations: list[str] = []
        for stmt in class_def.body:
            if not isinstance(stmt, (ast.FunctionDef, ast.AsyncFunctionDef)):
                continue
            if stmt.name in allowed_private_ctx_methods:
                continue
            for node in ast.walk(stmt):
                if (
                    isinstance(node, ast.Attribute)
                    and node.attr == "_ctx"
                    and isinstance(node.value, ast.Name)
                    and node.value.id == "self"
                ):
                    # Allow the bare type declaration `self._ctx: Context` in `__init__`.
                    if stmt.name == "__init__" and any(
                        isinstance(init_stmt, ast.AnnAssign)
                        and init_stmt.target is node
                        and init_stmt.value is None
                        for init_stmt in stmt.body
                    ):
                        continue
                    violations.append(stmt.name)
                    break

        self.assertEqual(
            violations,
            [],
            "FuchsiaController methods must access self.ctx (not self._ctx) "
            "so stale contexts are refreshed automatically.",
        )

    @mock.patch.object(
        fuchsia_controller,
        "Context",
        autospec=True,
    )
    def test_create_context_with_ssh_auth_sock(
        self, mock_fc_context: mock.Mock
    ) -> None:
        """Test case for fuchsia_controller_transport.create_context() with ssh_auth_sock."""
        ssh_auth_sock = "/tmp/ssh_auth_sock"
        ffx_config_data = ffx_config.FfxConfigData(
            logs_dir="/tmp/logs",
            binary_path="/bin/ffx",
            logs_level="debug",
            enable_usb=False,
            usb_socket_path=None,
            usb_driver_autostart=False,
            subtools_search_path=None,
            proxy_timeout_secs=None,
            ssh_keepalive_timeout=None,
            ssh_private_keys=None,
            ssh_public_keys=None,
            ssh_auth_sock=ssh_auth_sock,
            shared_data=_SHARED_DATA,
        )
        fc_transport.FuchsiaController(
            target_name=_INPUT_ARGS["target_name"],
            ffx_config_data=ffx_config_data,
        )

        mock_fc_context.assert_called_with(
            config={
                "log": {"dir": "/tmp/logs", "level": "debug"},
                "shared_data": _SHARED_DATA,
                "connectivity": {
                    "enable_usb": False,
                    "usb_driver_autostart": False,
                },
                "ssh": {"auth-sock": ssh_auth_sock},
            },
            target=_INPUT_ARGS["target_name"],
        )

    @mock.patch.object(
        fuchsia_controller,
        "Context",
        autospec=True,
    )
    def test_create_context_with_identities_only(
        self,
        mock_fc_context: mock.Mock,
    ) -> None:
        """Verify create_context() with identities_only and SSH keys passed in ffx_config_data."""
        ffx_config_data = ffx_config.FfxConfigData(
            logs_dir="/tmp/logs",
            binary_path="/bin/ffx",
            logs_level="debug",
            enable_usb=False,
            usb_socket_path=None,
            usb_driver_autostart=False,
            subtools_search_path=None,
            proxy_timeout_secs=30,
            ssh_keepalive_timeout=60,
            ssh_private_keys=["/tmp/fuchsia_ed25519"],
            ssh_public_keys=["/tmp/fuchsia_ed25519.pub"],
            identities_only=True,
            shared_data=_SHARED_DATA,
        )
        fc_transport.FuchsiaController(
            target_name=_INPUT_ARGS["target_name"],
            ffx_config_data=ffx_config_data,
        )

        mock_fc_context.assert_called_with(
            config={
                "log": {"dir": "/tmp/logs", "level": "debug"},
                "shared_data": _SHARED_DATA,
                "proxy": {"timeout_secs": 30},
                "connectivity": {
                    "enable_usb": False,
                    "usb_driver_autostart": False,
                },
                "ssh": {
                    "keepalive_timeout": 60,
                    "priv": ["/tmp/fuchsia_ed25519"],
                    "pub": ["/tmp/fuchsia_ed25519.pub"],
                    "identities-only": True,
                },
            },
            target=_INPUT_ARGS["target_name"],
        )

    @mock.patch.object(
        fuchsia_controller,
        "Context",
        side_effect=fuchsia_controller.FcTransportStatus(
            fuchsia_controller.FcTransportStatus.FC_ERR_INVALID_ARGS
        ),
        autospec=True,
    )
    def test_create_context_creation_error(
        self, mock_fc_context: mock.Mock
    ) -> None:
        """Verify create_context() when the fuchsia controller Context creation
        raises an error."""
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            self.fuchsia_controller_obj_with_device_ip.create_context()

        mock_fc_context.assert_called()

    @mock.patch.object(
        fuchsia_controller.Context,
        "connect_device_proxy",
        autospec=True,
    )
    def test_connect_device_proxy(
        self, mock_fc_connect_device_proxy: mock.Mock
    ) -> None:
        """Test case for fuchsia_controller_transport.connect_device_proxy()"""
        self.fuchsia_controller_obj_with_device_ip.connect_device_proxy(
            _INPUT_ARGS["BuildInfo"]
        )

        mock_fc_connect_device_proxy.assert_called()

    @mock.patch.object(
        fuchsia_controller.Context,
        "connect_device_proxy",
        side_effect=fuchsia_controller.FcTransportStatus(
            fuchsia_controller.FcTransportStatus.FC_ERR_INVALID_ARGS
        ),
        autospec=True,
    )
    def test_connect_device_proxy_error(
        self, mock_fc_connect_device_proxy: mock.Mock
    ) -> None:
        """Test case for fuchsia_controller_transport.connect_device_proxy()"""
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            self.fuchsia_controller_obj_with_device_ip.connect_device_proxy(
                _INPUT_ARGS["BuildInfo"]
            )

        mock_fc_connect_device_proxy.assert_called()

    @mock.patch.object(
        fuchsia_controller.Context,
        "target_wait",
        autospec=True,
    )
    def test_check_connection(self, mock_target_wait: mock.Mock) -> None:
        """Testcase for FuchsiaController.check_connection()"""
        self.fuchsia_controller_obj_with_device_ip.check_connection()

        mock_target_wait.assert_called_once_with(
            self.fuchsia_controller_obj_with_device_ip.ctx, timeout=0
        )

    @parameterized.expand(
        (
            ("none", None, 0),
            ("int_seconds", 10, 10),
            ("whole_float_seconds", 10.0, 10),
            ("sub_second_float_rounds_up", 0.5, 1),
            ("fractional_float_rounds_up", 10.2, 11),
            ("positive_infinity", math.inf, 0),
            (
                "max_timeout_boundary",
                fc_transport._MAX_TARGET_WAIT_TIMEOUT_SECS,
                fc_transport._MAX_TARGET_WAIT_TIMEOUT_SECS,
            ),
            (
                "huge_finite_capped",
                1e20,
                fc_transport._MAX_TARGET_WAIT_TIMEOUT_SECS,
            ),
            (
                "u64_wrap_capped",
                float(2**64),
                fc_transport._MAX_TARGET_WAIT_TIMEOUT_SECS,
            ),
        )
    )
    @mock.patch.object(
        fuchsia_controller.Context,
        "target_wait",
        autospec=True,
    )
    def test_check_connection_with_timeout(
        self,
        _name: str,
        timeout: float | None,
        expected_target_wait_timeout: int,
        mock_target_wait: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaController.check_connection() forwarding timeout."""
        self.fuchsia_controller_obj_with_device_ip.check_connection(
            timeout=timeout
        )

        mock_target_wait.assert_called_once_with(
            self.fuchsia_controller_obj_with_device_ip.ctx,
            timeout=expected_target_wait_timeout,
        )
        self.assertIs(type(mock_target_wait.call_args.kwargs["timeout"]), int)

    @parameterized.expand(
        (
            ("zero_int", 0),
            ("zero_float", 0.0),
            ("negative_int", -1),
            ("negative_float", -0.5),
            ("negative_infinity", -math.inf),
        )
    )
    @mock.patch.object(
        multiprocessing,
        "Process",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_controller.Context,
        "target_wait",
        autospec=True,
    )
    def test_check_connection_non_positive_timeout_fails_fast(
        self,
        _name: str,
        timeout: float,
        mock_target_wait: mock.Mock,
        mock_process: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaController.check_connection() failing fast when timeout <= 0."""
        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fuchsia_controller_obj_with_device_ip.check_connection(
                timeout=timeout
            )

        mock_target_wait.assert_not_called()
        mock_process.assert_not_called()

    @mock.patch.object(
        multiprocessing,
        "Process",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_controller.Context,
        "target_wait",
        autospec=True,
    )
    def test_check_connection_nan_timeout_raises_value_error(
        self, mock_target_wait: mock.Mock, mock_process: mock.Mock
    ) -> None:
        """Testcase for FuchsiaController.check_connection() rejecting NaN timeout."""
        with self.assertRaises(ValueError):
            self.fuchsia_controller_obj_with_device_ip.check_connection(
                timeout=math.nan
            )

        mock_target_wait.assert_not_called()
        mock_process.assert_not_called()

    @parameterized.expand(
        (
            ("default", None, 0),
            ("with_timeout", 10, 10),
        )
    )
    @mock.patch.object(
        fuchsia_controller.Context,
        "target_wait",
        side_effect=RuntimeError("error"),
        autospec=True,
    )
    def test_check_connection_raises(
        self,
        _name: str,
        timeout: float | None,
        expected_target_wait_timeout: int,
        mock_target_wait: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaController.check_connection() raises
        FuchsiaControllerConnectionError"""
        with self.assertRaises(
            fc_errors.FuchsiaControllerConnectionError
        ) as ctx:
            if timeout is None:
                self.fuchsia_controller_obj_with_device_ip.check_connection()
            else:
                self.fuchsia_controller_obj_with_device_ip.check_connection(
                    timeout=timeout
                )

        self.assertIsInstance(ctx.exception.__cause__, RuntimeError)
        mock_target_wait.assert_called_once_with(
            self.fuchsia_controller_obj_with_device_ip.ctx,
            timeout=expected_target_wait_timeout,
        )
        self.assertIs(type(mock_target_wait.call_args.kwargs["timeout"]), int)

    @mock.patch.object(
        fuchsia_controller.Context,
        "target_wait",
        side_effect=fuchsia_controller.FcTransportStatus(
            fuchsia_controller.FcTransportStatus.FC_ERR_INVALID_ARGS
        ),
        autospec=True,
    )
    def test_check_connection_raises_on_fc_transport_status(
        self, mock_target_wait: mock.Mock
    ) -> None:
        """Test check_connection() wraps FcTransportStatus"""
        with self.assertRaises(fc_errors.FuchsiaControllerConnectionError):
            self.fuchsia_controller_obj_with_device_ip.check_connection()

        mock_target_wait.assert_called()

    @mock.patch.object(
        fuchsia_controller.Context,
        "target_wait",
        side_effect=errors.HoneydewError("error"),
        autospec=True,
    )
    def test_check_connection_raises_on_honeydew_error(
        self, mock_target_wait: mock.Mock
    ) -> None:
        """Test check_connection() wraps HoneydewError"""
        with self.assertRaises(fc_errors.FuchsiaControllerConnectionError):
            self.fuchsia_controller_obj_with_device_ip.check_connection()

        mock_target_wait.assert_called()

    @mock.patch.object(
        fuchsia_controller.Context,
        "target_wait",
        side_effect=signals.TestAbortAll("abort"),
        autospec=True,
    )
    def test_check_connection_propagates_unexpected_exceptions(
        self, mock_target_wait: mock.Mock
    ) -> None:
        """Test check_connection() propagates non-FC exceptions"""
        with self.assertRaises(signals.TestAbortAll):
            self.fuchsia_controller_obj_with_device_ip.check_connection()

        mock_target_wait.assert_called()

    @mock.patch.object(
        fuchsia_controller,
        "Context",
        side_effect=RuntimeError("internal error"),
        autospec=True,
    )
    def test_create_context_raises_on_runtime_error(
        self, mock_fc_context: mock.Mock
    ) -> None:
        """Test create_context() wraps RuntimeError"""
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            self.fuchsia_controller_obj_with_device_ip.create_context()

        mock_fc_context.assert_called()

    @mock.patch.object(
        fuchsia_controller,
        "Context",
        side_effect=signals.TestAbortAll("abort"),
        autospec=True,
    )
    def test_create_context_propagates_unexpected_exceptions(
        self, mock_fc_context: mock.Mock
    ) -> None:
        """Test create_context() propagates non-FC exceptions"""
        with self.assertRaises(signals.TestAbortAll):
            self.fuchsia_controller_obj_with_device_ip.create_context()

        mock_fc_context.assert_called()
