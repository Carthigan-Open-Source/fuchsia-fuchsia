# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Host unit tests for HoneydewRingBuffer."""

import logging
import unittest

import usb_lib


class _RecordingHandler(logging.Handler):
    """Captures emitted LogRecords for test assertions."""

    def __init__(self) -> None:
        super().__init__(level=logging.DEBUG)
        self.records: list[logging.LogRecord] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.records.append(record)


class HoneydewRingBufferTest(unittest.TestCase):
    """Tests `usb_lib.HoneydewRingBuffer`."""

    def setUp(self) -> None:
        self._logger_name = f"honeydew_ring_buffer_test_{self.id()}"
        self._target_logger = logging.getLogger(self._logger_name)
        self._orig_level = self._target_logger.level
        self._orig_propagate = self._target_logger.propagate
        self._orig_handlers = list(self._target_logger.handlers)
        self._target_logger.setLevel(logging.INFO)
        self._target_logger.propagate = True

        self._root_logger = logging.getLogger()
        self._root_handler = _RecordingHandler()
        self._root_logger.addHandler(self._root_handler)

    def tearDown(self) -> None:
        self._root_logger.removeHandler(self._root_handler)
        self._target_logger.handlers = self._orig_handlers
        self._target_logger.setLevel(self._orig_level)
        self._target_logger.propagate = self._orig_propagate

    def test_suppresses_debug_info_on_normal_exit_and_forwards_warnings(
        self,
    ) -> None:
        with usb_lib.HoneydewRingBuffer(
            logger_name=self._logger_name, maxlen=5
        ):
            self._target_logger.debug("debug suppressed")
            self._target_logger.info("info suppressed")
            self._target_logger.warning("warning forwarded")

        messages = [r.getMessage() for r in self._root_handler.records]
        self.assertSequenceEqual(messages, ("warning forwarded",))

    def test_bounds_capacity_and_flushes_on_exception(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "boom"):
            with usb_lib.HoneydewRingBuffer(
                logger_name=self._logger_name, maxlen=3
            ):
                for idx in range(5):
                    self._target_logger.info("msg-%d", idx)
                raise RuntimeError("boom")

        messages = [
            r.getMessage()
            for r in self._root_handler.records
            if r.name == self._logger_name
        ]
        self.assertSequenceEqual(messages, ("msg-2", "msg-3", "msg-4"))

    def test_restores_level_propagate_and_handlers_after_exit(self) -> None:
        self._target_logger.setLevel(logging.WARNING)
        self._target_logger.propagate = False
        before_handlers = list(self._target_logger.handlers)

        with usb_lib.HoneydewRingBuffer(
            logger_name=self._logger_name, maxlen=5
        ):
            self.assertEqual(self._target_logger.level, logging.DEBUG)
            self.assertFalse(self._target_logger.propagate)
            self.assertEqual(
                len(self._target_logger.handlers), len(before_handlers) + 1
            )

        self.assertEqual(self._target_logger.level, logging.WARNING)
        self.assertFalse(self._target_logger.propagate)
        self.assertSequenceEqual(self._target_logger.handlers, before_handlers)

        with self.assertRaises(ValueError):
            with usb_lib.HoneydewRingBuffer(
                logger_name=self._logger_name, maxlen=5
            ):
                raise ValueError("fail")

        self.assertEqual(self._target_logger.level, logging.WARNING)
        self.assertFalse(self._target_logger.propagate)
        self.assertSequenceEqual(self._target_logger.handlers, before_handlers)


if __name__ == "__main__":
    unittest.main()
