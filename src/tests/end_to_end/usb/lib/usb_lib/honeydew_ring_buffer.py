# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Ring-buffered Honeydew log handler for long-running USB stress tests."""

import logging
from collections import deque
from types import TracebackType
from typing import Self

_LOGGER = logging.getLogger(__name__)
_DEFAULT_MAX_RECORDS = 200


class HoneydewRingBuffer(logging.Handler):
    """Scopes Honeydew logger output to a ring buffer inside stress epochs.

    Suppresses Honeydew DEBUG/INFO propagation to the root logger while active
    so multi-hour stress loops do not flood Mobly logs. WARNING+ records still
    forward live, and buffered records are replayed if an epoch fails.
    """

    def __init__(
        self,
        logger_name: str = "honeydew",
        maxlen: int = _DEFAULT_MAX_RECORDS,
    ) -> None:
        super().__init__(level=logging.DEBUG)
        self._target_logger = logging.getLogger(logger_name)
        self._buffer: deque[logging.LogRecord] = deque(maxlen=maxlen)
        self._prev_propagate = True
        self._prev_level = logging.NOTSET

    def emit(self, record: logging.LogRecord) -> None:
        """Forwards WARNING+ live and retains lower-severity records."""
        if record.levelno >= logging.WARNING:
            logging.getLogger().handle(record)
            return
        self._buffer.append(record)

    def __enter__(self) -> Self:
        self._prev_propagate = self._target_logger.propagate
        self._prev_level = self._target_logger.level
        self._target_logger.propagate = False
        self._target_logger.setLevel(logging.DEBUG)
        self._target_logger.addHandler(self)
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        try:
            self._target_logger.removeHandler(self)
            self._target_logger.propagate = self._prev_propagate
            self._target_logger.setLevel(self._prev_level)
        finally:
            self.acquire()
            try:
                records = tuple(self._buffer)
                self._buffer.clear()
            finally:
                self.release()

        if (
            exc_type is not None
            and not issubclass(exc_type, (KeyboardInterrupt, SystemExit))
            and records
        ):
            _LOGGER.error(
                "Workload failed; dumping last %d buffered Honeydew log "
                "records:",
                len(records),
            )
            root_logger = logging.getLogger()
            for record in records:
                root_logger.handle(record)
