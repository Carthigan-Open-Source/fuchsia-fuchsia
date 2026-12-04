# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for storage_e2e_testing.keymint."""

import asyncio
import json
import types
import unittest
from collections.abc import Sequence
from unittest import mock

import fidl_fuchsia_fs as f_fs
import fidl_fuchsia_fs_startup as f_fs_startup
import fidl_fuchsia_io as f_io
import fidl_fuchsia_security_keymint as f_keymint
import fidl_fuchsia_unknown as f_unknown
import fuchsia_controller_py
from storage_e2e_testing import keymint


def _make_keymint_json_bytes(
    *,
    info: Sequence[int] | None = None,
    blob: Sequence[int] | None = None,
    data_key: Sequence[int] | None = None,
    metadata_key: Sequence[int] | None = None,
) -> bytes:
    payload = {
        "sealing_key_info": (1, 2, 3) if info is None else tuple(info),
        "sealing_key_blob": (4, 5, 6) if blob is None else tuple(blob),
        "sealed_keys": {
            "data.data": (7, 8, 9) if data_key is None else tuple(data_key),
            "data.metadata": (
                (10, 11, 12) if metadata_key is None else tuple(metadata_key)
            ),
        },
    }
    return json.dumps(payload).encode("utf-8")


def _make_mock_channel(
    take_value: int | None = None,
) -> mock.NonCallableMock:
    channel = mock.create_autospec(
        fuchsia_controller_py.Channel,
        instance=True,
        spec_set=True,
    )
    assert isinstance(channel, mock.NonCallableMock)
    if take_value is not None:
        channel.take.return_value = take_value
    return channel


def _make_mock_ctx() -> mock.NonCallableMock:
    fc_ctx = mock.create_autospec(
        fuchsia_controller_py.Context, instance=True, spec_set=True
    )
    assert isinstance(fc_ctx, mock.NonCallableMock)
    fc_ctx.connect_device_proxy.return_value = _make_mock_channel()
    channels = tuple(_make_mock_channel(take_value=idx) for idx in range(1, 7))
    fc_ctx.channel_create.side_effect = (
        (channels[0], channels[1]),
        (channels[2], channels[3]),
        (channels[4], channels[5]),
    )
    return fc_ctx


def _make_sample_metadata() -> keymint.KeymintSealedData:
    return keymint.KeymintSealedData(
        sealing_key_info=b"info",
        sealing_key_blob=b"blob",
        sealed_keys=types.MappingProxyType(
            {
                "data.data": b"sealed_data",
                "data.metadata": b"sealed_meta",
            }
        ),
    )


def _configure_read_mocks(
    mock_volume_client_cls: mock.MagicMock,
    mock_file_client_cls: mock.MagicMock,
    mock_admin_client_cls: mock.MagicMock,
    *,
    read_chunks: Sequence[f_io.ReadableReadResult] = (),
    read_side_effect: object = None,
    shutdown_side_effect: object = None,
) -> tuple[mock.AsyncMock, mock.AsyncMock, mock.AsyncMock, mock.AsyncMock]:
    mount_mock = mock.AsyncMock(
        return_value=f_fs_startup.VolumeMountResult(response=None)
    )
    mock_volume_client_cls.return_value.mount.side_effect = mount_mock

    file_client = mock_file_client_cls.return_value
    read_mock = mock.AsyncMock(
        side_effect=read_chunks
        if read_side_effect is None
        else read_side_effect
    )
    file_client.read.side_effect = read_mock

    close_mock = mock.AsyncMock(
        return_value=f_unknown.CloseableCloseResult(response=None)
    )
    file_client.close.side_effect = close_mock

    shutdown_mock = mock.AsyncMock(
        return_value=None, side_effect=shutdown_side_effect
    )
    mock_admin_client_cls.return_value.shutdown.side_effect = shutdown_mock
    return mount_mock, read_mock, close_mock, shutdown_mock


class KeymintHelpersUnitTest(unittest.IsolatedAsyncioTestCase):
    """Tests KeyMint metadata parsing, volume unmount, and unseal checks."""

    def test_parse_valid_keymint_sealed_data(self) -> None:
        raw = _make_keymint_json_bytes()
        parsed = keymint.KeymintSealedData.from_json_bytes(raw)
        self.assertEqual(parsed.sealing_key_info, b"\x01\x02\x03")
        self.assertEqual(parsed.sealing_key_blob, b"\x04\x05\x06")
        self.assertEqual(parsed.sealed_keys["data.data"], b"\x07\x08\x09")
        self.assertEqual(parsed.sealed_keys["data.metadata"], b"\x0a\x0b\x0c")

    def test_parse_rejects_missing_expected_label(self) -> None:
        raw = json.dumps(
            {
                "sealing_key_info": (1,),
                "sealing_key_blob": (2,),
                "sealed_keys": {"data.data": (3,)},
            }
        ).encode("utf-8")
        with self.assertRaisesRegex(ValueError, "data.metadata"):
            keymint.KeymintSealedData.from_json_bytes(raw)

    def test_parse_rejects_invalid_inputs(self) -> None:
        with self.assertRaisesRegex(ValueError, "Expected JSON object"):
            keymint.KeymintSealedData.from_json_bytes(b"[]")
        with self.assertRaisesRegex(ValueError, "Expected mapping"):
            keymint.KeymintSealedData.from_json_bytes(
                json.dumps(
                    {
                        "sealing_key_info": (1,),
                        "sealing_key_blob": (2,),
                        "sealed_keys": (),
                    }
                ).encode("utf-8")
            )
        for bad_blob in ((256,), (-1,), (True,)):
            with self.subTest(bad_blob=bad_blob):
                with self.assertRaisesRegex(ValueError, "Invalid byte element"):
                    keymint.KeymintSealedData.from_json_bytes(
                        _make_keymint_json_bytes(blob=bad_blob)
                    )
        with self.assertRaisesRegex(ValueError, "Expected non-empty list"):
            keymint.KeymintSealedData.from_json_bytes(
                _make_keymint_json_bytes(info=())
            )

    @mock.patch.object(f_fs, "AdminClient", autospec=True, spec_set=True)
    @mock.patch.object(f_io, "FileClient", autospec=True, spec_set=True)
    @mock.patch.object(f_io, "DirectoryClient", autospec=True, spec_set=True)
    @mock.patch.object(
        f_fs_startup, "VolumeClient", autospec=True, spec_set=True
    )
    async def test_read_sealed_data_multi_chunk_and_unmounts(
        self,
        mock_volume_client_cls: mock.MagicMock,
        mock_dir_client_cls: mock.MagicMock,
        mock_file_client_cls: mock.MagicMock,
        mock_admin_client_cls: mock.MagicMock,
    ) -> None:
        raw = _make_keymint_json_bytes()
        split = len(raw) // 2

        fc_ctx = _make_mock_ctx()
        mount_mock, _, close_mock, shutdown_mock = _configure_read_mocks(
            mock_volume_client_cls,
            mock_file_client_cls,
            mock_admin_client_cls,
            read_chunks=(
                f_io.ReadableReadResult(
                    response=f_io.ReadableReadResponse(data=raw[:split])
                ),
                f_io.ReadableReadResult(
                    response=f_io.ReadableReadResponse(data=raw[split:])
                ),
                f_io.ReadableReadResult(
                    response=f_io.ReadableReadResponse(data=b"")
                ),
            ),
        )
        dir_client = mock_dir_client_cls.return_value

        parsed = await keymint.read_sealed_data(fc_ctx)

        fc_ctx.connect_device_proxy.assert_called_once_with(
            "bootstrap/fshost/fxfs", "volumes/unencrypted"
        )
        mount_mock.assert_awaited_once()
        mock_volume_client_cls.return_value.mount.assert_called_once_with(
            outgoing_directory=1, options=f_fs_startup.MountOptions()
        )
        self.assertEqual(dir_client.open_.call_count, 2)
        dir_client.open_.assert_any_call(
            path="root/keys/keymint.0",
            flags=f_io.Flags.PROTOCOL_FILE | f_io.PERM_READABLE,
            options=f_io.Options(),
            object_=3,
        )
        dir_client.open_.assert_any_call(
            path="svc/fuchsia.fs.Admin",
            flags=f_io.Flags.PROTOCOL_SERVICE,
            options=f_io.Options(),
            object_=5,
        )
        close_mock.assert_awaited_once()
        shutdown_mock.assert_awaited_once()
        mock_file_client_cls.return_value.close_cleanly.assert_called_once()
        mock_admin_client_cls.return_value.close_cleanly.assert_called_once()
        dir_client.close_cleanly.assert_called_once()
        mock_volume_client_cls.return_value.close_cleanly.assert_called_once()
        self.assertEqual(parsed.sealing_key_blob, b"\x04\x05\x06")

    @mock.patch.object(f_fs, "AdminClient", autospec=True, spec_set=True)
    @mock.patch.object(f_io, "FileClient", autospec=True, spec_set=True)
    @mock.patch.object(f_io, "DirectoryClient", autospec=True, spec_set=True)
    @mock.patch.object(
        f_fs_startup, "VolumeClient", autospec=True, spec_set=True
    )
    async def test_read_sealed_data_unmounts_on_read_error(
        self,
        mock_volume_client_cls: mock.MagicMock,
        mock_dir_client_cls: mock.MagicMock,
        mock_file_client_cls: mock.MagicMock,
        mock_admin_client_cls: mock.MagicMock,
    ) -> None:
        fc_ctx = _make_mock_ctx()
        _, _, _, shutdown_mock = _configure_read_mocks(
            mock_volume_client_cls,
            mock_file_client_cls,
            mock_admin_client_cls,
            read_side_effect=RuntimeError("read boom"),
        )

        with self.assertRaisesRegex(RuntimeError, "read boom"):
            await keymint.read_sealed_data(fc_ctx)

        shutdown_mock.assert_awaited_once()
        mock_file_client_cls.return_value.close_cleanly.assert_called_once()
        mock_admin_client_cls.return_value.close_cleanly.assert_called_once()
        mock_dir_client_cls.return_value.close_cleanly.assert_called_once()
        mock_volume_client_cls.return_value.close_cleanly.assert_called_once()

    @mock.patch.object(f_fs, "AdminClient", autospec=True, spec_set=True)
    @mock.patch.object(f_io, "FileClient", autospec=True, spec_set=True)
    @mock.patch.object(f_io, "DirectoryClient", autospec=True, spec_set=True)
    @mock.patch.object(
        f_fs_startup, "VolumeClient", autospec=True, spec_set=True
    )
    async def test_read_sealed_data_preserves_primary_error_when_unmount_fails(
        self,
        mock_volume_client_cls: mock.MagicMock,
        mock_dir_client_cls: mock.MagicMock,
        mock_file_client_cls: mock.MagicMock,
        mock_admin_client_cls: mock.MagicMock,
    ) -> None:
        del mock_dir_client_cls
        fc_ctx = _make_mock_ctx()
        _configure_read_mocks(
            mock_volume_client_cls,
            mock_file_client_cls,
            mock_admin_client_cls,
            read_side_effect=RuntimeError("read boom"),
            shutdown_side_effect=RuntimeError("shutdown boom"),
        )

        with (
            self.assertLogs(keymint._LOGGER, level="WARNING") as cm,
            self.assertRaisesRegex(RuntimeError, "read boom"),
        ):
            await keymint.read_sealed_data(fc_ctx)

        self.assertTrue(
            any(
                "Failed to unmount unencrypted volume" in msg
                for msg in cm.output
            )
        )

    @mock.patch.object(f_fs, "AdminClient", autospec=True, spec_set=True)
    @mock.patch.object(f_io, "FileClient", autospec=True, spec_set=True)
    @mock.patch.object(f_io, "DirectoryClient", autospec=True, spec_set=True)
    @mock.patch.object(
        f_fs_startup, "VolumeClient", autospec=True, spec_set=True
    )
    async def test_read_sealed_data_propagates_unmount_error_when_read_succeeds(
        self,
        mock_volume_client_cls: mock.MagicMock,
        mock_dir_client_cls: mock.MagicMock,
        mock_file_client_cls: mock.MagicMock,
        mock_admin_client_cls: mock.MagicMock,
    ) -> None:
        del mock_dir_client_cls
        fc_ctx = _make_mock_ctx()
        raw = _make_keymint_json_bytes()
        _configure_read_mocks(
            mock_volume_client_cls,
            mock_file_client_cls,
            mock_admin_client_cls,
            read_chunks=(
                f_io.ReadableReadResult(
                    response=f_io.ReadableReadResponse(data=raw)
                ),
                f_io.ReadableReadResult(
                    response=f_io.ReadableReadResponse(data=b"")
                ),
            ),
            shutdown_side_effect=RuntimeError("shutdown boom"),
        )

        with self.assertRaisesRegex(RuntimeError, "shutdown boom"):
            await keymint.read_sealed_data(fc_ctx)

    @mock.patch.object(f_fs, "AdminClient", autospec=True, spec_set=True)
    @mock.patch.object(f_io, "FileClient", autospec=True, spec_set=True)
    @mock.patch.object(f_io, "DirectoryClient", autospec=True, spec_set=True)
    @mock.patch.object(
        f_fs_startup, "VolumeClient", autospec=True, spec_set=True
    )
    async def test_read_sealed_data_preserves_cancelled_error_when_unmount_channel_create_fails(
        self,
        mock_volume_client_cls: mock.MagicMock,
        mock_dir_client_cls: mock.MagicMock,
        mock_file_client_cls: mock.MagicMock,
        mock_admin_client_cls: mock.MagicMock,
    ) -> None:
        fc_ctx = _make_mock_ctx()
        channels = tuple(
            _make_mock_channel(take_value=idx) for idx in range(1, 5)
        )
        fc_ctx.channel_create.side_effect = (
            (channels[0], channels[1]),
            (channels[2], channels[3]),
            RuntimeError("channel_create boom"),
        )
        _configure_read_mocks(
            mock_volume_client_cls,
            mock_file_client_cls,
            mock_admin_client_cls,
            read_side_effect=asyncio.CancelledError("cancelled"),
        )

        with (
            self.assertLogs(keymint._LOGGER, level="WARNING") as cm,
            self.assertRaises(asyncio.CancelledError),
        ):
            await keymint.read_sealed_data(fc_ctx)

        self.assertTrue(
            any(
                "Failed to unmount unencrypted volume" in msg
                for msg in cm.output
            )
        )
        mock_admin_client_cls.assert_not_called()
        mock_dir_client_cls.return_value.close_cleanly.assert_called_once()
        mock_volume_client_cls.return_value.close_cleanly.assert_called_once()

    @mock.patch.object(
        f_keymint, "SealingKeysClient", autospec=True, spec_set=True
    )
    async def test_verify_keys_unseal_checks_32_byte_keys(
        self,
        mock_sealing_keys_cls: mock.MagicMock,
    ) -> None:
        fc_ctx = _make_mock_ctx()
        metadata = _make_sample_metadata()
        sealing_keys = mock_sealing_keys_cls.return_value

        ok_result = f_keymint.SealingKeysUnsealResult(
            response=f_keymint.SealingKeysUnsealResponse(
                unsealed_secret=b"k" * 32
            )
        )
        unseal_mock = mock.AsyncMock(return_value=ok_result)
        sealing_keys.unseal.side_effect = unseal_mock
        await keymint.verify_keys_unseal(fc_ctx, metadata)
        fc_ctx.connect_device_proxy.assert_called_with(
            "core/tee_manager", "fuchsia.security.keymint.SealingKeys"
        )
        self.assertEqual(unseal_mock.await_count, 2)
        unseal_mock.assert_has_awaits(
            [
                mock.call(
                    key_info=b"info",
                    key_blob=b"blob",
                    sealed_secret=b"sealed_data",
                ),
                mock.call(
                    key_info=b"info",
                    key_blob=b"blob",
                    sealed_secret=b"sealed_meta",
                ),
            ]
        )

        unseal_mock = mock.AsyncMock(
            return_value=f_keymint.SealingKeysUnsealResult(
                response=f_keymint.SealingKeysUnsealResponse(
                    unsealed_secret=b"SECRET_SHORT"
                )
            )
        )
        sealing_keys.unseal.side_effect = unseal_mock
        with self.assertRaises(AssertionError) as ctx:
            await keymint.verify_keys_unseal(fc_ctx, metadata)
        self.assertNotIn("SECRET_SHORT", str(ctx.exception))

        unseal_mock = mock.AsyncMock(
            side_effect=(
                ok_result,
                f_keymint.SealingKeysUnsealResult(
                    err=f_keymint.UnsealError.FAILED_UNSEAL
                ),
            )
        )
        sealing_keys.unseal.side_effect = unseal_mock
        with self.assertRaisesRegex(AssertionError, "data.metadata"):
            await keymint.verify_keys_unseal(fc_ctx, metadata)
        self.assertEqual(sealing_keys.close_cleanly.call_count, 3)

    @mock.patch.object(
        f_keymint, "SealingKeysClient", autospec=True, spec_set=True
    )
    async def test_verify_replay_unseal_rejected(
        self,
        mock_sealing_keys_cls: mock.MagicMock,
    ) -> None:
        fc_ctx = _make_mock_ctx()
        metadata = _make_sample_metadata()
        sealing_keys = mock_sealing_keys_cls.return_value

        failed_result = f_keymint.SealingKeysUnsealResult(
            err=f_keymint.UnsealError.FAILED_UNSEAL
        )
        unseal_mock = mock.AsyncMock(return_value=failed_result)
        sealing_keys.unseal.side_effect = unseal_mock
        await keymint.verify_replay_unseal_rejected(fc_ctx, metadata)
        self.assertEqual(unseal_mock.await_count, 2)
        unseal_mock.assert_has_awaits(
            [
                mock.call(
                    key_info=b"info",
                    key_blob=b"blob",
                    sealed_secret=b"sealed_data",
                ),
                mock.call(
                    key_info=b"info",
                    key_blob=b"blob",
                    sealed_secret=b"sealed_meta",
                ),
            ]
        )

        sentinel_secret = b"SECRET_SHOULD_NOT_BE_LOGGED_1234"
        unseal_mock = mock.AsyncMock(
            side_effect=(
                failed_result,
                f_keymint.SealingKeysUnsealResult(
                    response=f_keymint.SealingKeysUnsealResponse(
                        unsealed_secret=sentinel_secret
                    )
                ),
            )
        )
        sealing_keys.unseal.side_effect = unseal_mock
        with self.assertRaisesRegex(AssertionError, "data.metadata") as ctx:
            await keymint.verify_replay_unseal_rejected(fc_ctx, metadata)
        self.assertNotIn("SECRET_SHOULD_NOT_BE_LOGGED", str(ctx.exception))

        unseal_mock = mock.AsyncMock(
            return_value=f_keymint.SealingKeysUnsealResult(
                err=f_keymint.UnsealError.KEY_REQUIRES_UPGRADE
            )
        )
        sealing_keys.unseal.side_effect = unseal_mock
        with self.assertRaises(AssertionError):
            await keymint.verify_replay_unseal_rejected(fc_ctx, metadata)
        self.assertEqual(sealing_keys.close_cleanly.call_count, 3)


if __name__ == "__main__":
    unittest.main()
