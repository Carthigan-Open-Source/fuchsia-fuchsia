# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
import asyncio
import struct
import unittest
from typing import Any
from unittest import mock
from unittest.mock import MagicMock, Mock

import fidl_fuchsia_controller_test as fc_test
from fidl import HandleWaker
from fidl._registry import get_method_ordinal
from fuchsia_controller_py import Channel, FcTransportStatus


class MockWaker(HandleWaker):
    def __init__(self) -> None:
        self.queues: dict[int, asyncio.Queue[int]] = {}

    def _register(self, channel: Any, *, name: str) -> None:
        channel_id = channel.as_int()
        if channel_id not in self.queues:
            self.queues[channel_id] = asyncio.Queue()

    def _unregister(self, channel: Any) -> None:
        pass

    def registration(self, channel: Any, *, name: str) -> Any:
        self._register(channel, name=name)
        return MagicMock()

    def post_ready(self, channel: Any) -> None:
        channel_id = channel.as_int()
        if channel_id not in self.queues:
            self.queues[channel_id] = asyncio.Queue()
        self.queues[channel_id].put_nowait(channel_id)

    async def wait_ready(self, channel: Any) -> int:
        return await self.queues[channel.as_int()].get()


class FidlClientTests(unittest.IsolatedAsyncioTestCase):
    """Fidl Client tests."""

    async def test_read_and_decode_staged_message(self) -> None:
        channel: Any = Mock()
        channel.__class__ = Channel
        channel.as_int.return_value = 0
        channel.read.side_effect = [
            (bytearray([2, 0, 0, 0]), list[Any]()),
            FcTransportStatus(FcTransportStatus.FC_ERR_SHOULD_WAIT),
            (bytearray([1, 0, 0, 0]), list[Any]()),
        ]
        # The proxy here really doesn't matter, we're trying to access internal methods.
        waker: HandleWaker = MockWaker()
        proxy = fc_test.EchoClient(channel, channel_waker=waker)
        proxy.pending_txids.add(1)
        proxy.pending_txids.add(2)
        waker.post_ready(channel)
        self.enterContext(
            mock.patch.object(
                proxy,
                "_decode",
                return_value=(bytearray([1, 2, 3]), list[Any]()),
            )
        )
        loop = asyncio.get_running_loop()
        first_task = loop.create_task(proxy._read_and_decode(1))
        second_task = loop.create_task(proxy._read_and_decode(2))
        await asyncio.gather(first_task, second_task)

    async def test_read_and_decode_blocked(self) -> None:
        channel: Any = Mock()
        channel.__class__ = Channel
        channel.as_int.return_value = 0
        channel.read.side_effect = [
            FcTransportStatus(FcTransportStatus.FC_ERR_SHOULD_WAIT),
            FcTransportStatus(FcTransportStatus.FC_ERR_SHOULD_WAIT),
            FcTransportStatus(FcTransportStatus.FC_ERR_SHOULD_WAIT),
            (bytearray([1, 0, 0, 0]), list[Any]()),
        ]
        waker: HandleWaker = MockWaker()
        proxy = fc_test.EchoClient(channel, channel_waker=waker)
        proxy.pending_txids.add(1)
        waker.post_ready(channel)
        waker.post_ready(channel)
        waker.post_ready(channel)
        self.enterContext(
            mock.patch.object(
                proxy,
                "_decode",
                return_value=(bytearray([1, 2, 3]), list[Any]()),
            )
        )
        await proxy._read_and_decode(1)

    async def test_read_and_decode_simul_notification(self) -> None:
        channel: Any = Mock()
        channel.__class__ = Channel
        channel.as_int.return_value = 0
        channel.read.side_effect = [
            FcTransportStatus(FcTransportStatus.FC_ERR_SHOULD_WAIT),
            FcTransportStatus(FcTransportStatus.FC_ERR_SHOULD_WAIT),
        ]
        waker: HandleWaker = MockWaker()
        proxy = fc_test.EchoClient(channel, channel_waker=waker)
        proxy.pending_txids.add(1)
        waker.post_ready(channel)
        proxy.staged_messages[1] = asyncio.Queue(1)
        proxy.staged_messages[1].put_nowait((bytes([1, 0, 0, 0]), []))
        self.enterContext(
            mock.patch.object(
                proxy,
                "_decode",
                return_value=(bytearray([1, 2, 3]), list[Any]()),
            )
        )
        await proxy._read_and_decode(1)

    async def test_unexpected_txid(self) -> None:
        channel: Any = Mock()
        channel.__class__ = Channel
        channel.as_int.return_value = 0
        channel.read.side_effect = [(bytearray([1, 0, 0, 0]), ())]
        waker: HandleWaker = MockWaker()
        proxy = fc_test.EchoClient(channel, channel_waker=waker)
        waker.post_ready(channel)
        with self.assertRaises(RuntimeError):
            await proxy._read_and_decode(10)

    async def test_staging_stages(self) -> None:
        channel: Any = Mock()
        channel.__class__ = Channel
        channel.as_int.return_value = 0
        proxy = fc_test.EchoClient(channel)
        proxy.pending_txids.add(1)
        proxy._stage_message(1, (bytes([1, 2, 3]), []))
        self.assertEqual(len(proxy.staged_messages), 1)
        got = await proxy._get_staged_message(1)
        self.assertEqual(got, (bytes([1, 2, 3]), []))

        # Find ordinal from registry
        ordinal = get_method_ordinal("EchoEchoStringResponse")
        self.assertIsNotNone(ordinal)

        response_obj = fc_test.EchoEchoStringResponse(response="foo")
        payload, handles = response_obj.encode()

        header = struct.pack("<IHBBQ", 1, 0x02, 0x00, 0x01, ordinal)
        msg_bytes = header + payload

        proxy._decode(1, (msg_bytes, handles), fc_test.EchoEchoStringResponse)
        # Verifies state is cleaned up.
        self.assertEqual(len(proxy.staged_messages), 0)
        self.assertEqual(len(proxy.pending_txids), 0)

    def test_ordinal_mismatch(self) -> None:
        channel: Any = Mock()
        channel.__class__ = Channel
        channel.as_int.return_value = 0
        proxy = fc_test.EchoClient(channel)
        proxy.pending_txids.add(1)

        # Find ordinal from registry
        ordinal = get_method_ordinal("EchoEchoStringResponse")
        self.assertIsNotNone(ordinal)

        response_obj = fc_test.EchoEchoStringResponse(response="foo")
        payload, handles = response_obj.encode()

        # Create header with a different ordinal
        wrong_ordinal = (ordinal or 0) + 1
        header = struct.pack("<IHBBQ", 1, 0x02, 0x00, 0x01, wrong_ordinal)
        msg_bytes = header + payload

        proxy._stage_message(1, (msg_bytes, handles))

        with self.assertRaises(RuntimeError):
            proxy._decode(
                1,
                (msg_bytes, handles),
                fc_test.EchoEchoStringResponse,
                expected_ordinal=ordinal,
            )
