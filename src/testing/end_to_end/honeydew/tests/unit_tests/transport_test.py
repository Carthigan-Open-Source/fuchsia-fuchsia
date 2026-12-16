# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for Transport runtime availability decorators and subclass wrapping."""

import abc
import functools
import inspect
import unittest
from typing import Any

from honeydew import errors
from honeydew.transports import transport
from honeydew.utils import properties


class _BaseFakeTransport(transport.Transport):
    """Abstract intermediate Transport base for testing MRO opt-out inheritance."""

    @abc.abstractmethod
    def op_sync(self, value: int) -> int:
        """Sample sync operation."""

    @abc.abstractmethod
    async def op_async(self, value: int) -> int:
        """Sample async operation."""

    @transport.allow_when_unavailable
    @abc.abstractmethod
    def base_opted_out(self) -> str:
        """Method opted out on the ABC."""

    @property
    @transport.allow_when_unavailable
    @abc.abstractmethod
    def base_opted_out_prop(self) -> str:
        """Property opted out on the ABC."""

    @property
    @transport.allow_when_unavailable
    @abc.abstractmethod
    def base_opted_out_cached_override(self) -> str:
        """Property opted out on the ABC and overridden with cached_property."""


class _ConcreteFakeTransport(_BaseFakeTransport):
    """Concrete Transport subclass exercising auto-wrapping and opt-outs."""

    def __init__(self) -> None:
        self._prop_val = "initial"
        self.cached_calls = 0
        self.persistent_calls = 0
        self.verify_supported()

    def verify_supported(self) -> None:
        pass

    def op_sync(self, value: int) -> int:
        return value + 1

    async def op_async(self, value: int) -> int:
        return value + 2

    def base_opted_out(self) -> str:
        return "base-allowed"

    @property
    def base_opted_out_prop(self) -> str:
        return "base-prop-allowed"

    @functools.cached_property
    def base_opted_out_cached_override(self) -> str:
        return "base-cached-override-allowed"

    @transport.allow_when_unavailable
    def local_opted_out(self) -> str:
        return "local-allowed"

    @transport.allow_when_unavailable
    async def local_opted_out_async(self) -> str:
        return "local-async-allowed"

    @property
    def guarded_prop(self) -> str:
        return self._prop_val

    @guarded_prop.setter
    def guarded_prop(self, value: str) -> None:
        self._prop_val = value

    @guarded_prop.deleter
    def guarded_prop(self) -> None:
        self._prop_val = "deleted"

    @properties.DynamicProperty
    def dynamic_prop(self) -> str:
        return self._prop_val

    @properties.PersistentProperty
    def persistent_prop(self) -> str:
        self.persistent_calls += 1
        return f"persistent-{self.persistent_calls}"

    @functools.cached_property
    def cached_prop(self) -> str:
        self.cached_calls += 1
        return f"cached-{self.cached_calls}"

    @properties.PersistentProperty
    @transport.allow_when_unavailable
    def opted_out_persistent_prop(self) -> str:
        return "persistent-allowed"

    def _private_helper(self) -> str:
        return "private"

    @staticmethod
    def static_helper() -> str:
        return "static"

    @classmethod
    def class_helper(cls) -> str:
        return cls.__name__


class TransportAvailabilityTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for Transport auto-guarding and opt-out decorators."""

    def setUp(self) -> None:
        super().setUp()
        self.transport = _ConcreteFakeTransport()

    def test_defaults_available_and_validates_bool(self) -> None:
        self.assertTrue(self.transport.is_available)
        invalid_values: tuple[Any, ...] = ("false", 0)
        for value in invalid_values:
            with self.assertRaises(TypeError):
                self.transport.set_available(value)
        self.assertTrue(self.transport.is_available)

    async def test_public_sync_and_async_methods_auto_guarded(self) -> None:
        self.assertEqual(self.transport.op_sync(1), 2)
        self.assertEqual(await self.transport.op_async(1), 3)

        self.transport.set_available(False)
        self.assertFalse(self.transport.is_available)
        with self.assertRaises(errors.NotEnabledError):
            self.transport.op_sync(1)
        with self.assertRaises(errors.NotEnabledError):
            await self.transport.op_async(1)

        self.transport.set_available(True)
        self.assertEqual(self.transport.op_sync(5), 6)
        self.assertEqual(await self.transport.op_async(5), 7)

    def test_properties_auto_guarded(self) -> None:
        self.assertEqual(self.transport.guarded_prop, "initial")
        self.transport.guarded_prop = "updated"
        self.assertEqual(self.transport.guarded_prop, "updated")
        self.assertEqual(self.transport.dynamic_prop, "updated")

        self.transport.set_available(False)
        with self.assertRaises(errors.NotEnabledError):
            _ = self.transport.guarded_prop
        with self.assertRaises(errors.NotEnabledError):
            self.transport.guarded_prop = "blocked"
        with self.assertRaises(errors.NotEnabledError):
            del self.transport.guarded_prop
        with self.assertRaises(errors.NotEnabledError):
            _ = self.transport.dynamic_prop

        self.transport.set_available(True)
        self.assertEqual(self.transport.guarded_prop, "updated")
        del self.transport.guarded_prop
        self.assertEqual(self.transport.guarded_prop, "deleted")

    def test_cached_and_persistent_properties_guarded_on_first_access_when_unavailable(
        self,
    ) -> None:
        self.transport.set_available(False)
        with self.assertRaises(errors.NotEnabledError):
            _ = self.transport.persistent_prop
        with self.assertRaises(errors.NotEnabledError):
            _ = self.transport.cached_prop
        self.assertEqual(self.transport.persistent_calls, 0)
        self.assertEqual(self.transport.cached_calls, 0)
        self.assertNotIn("persistent_prop", self.transport.__dict__)
        self.assertNotIn("cached_prop", self.transport.__dict__)

        self.transport.set_available(True)
        self.assertEqual(self.transport.persistent_prop, "persistent-1")
        self.assertEqual(self.transport.cached_prop, "cached-1")
        self.assertEqual(self.transport.persistent_calls, 1)
        self.assertEqual(self.transport.cached_calls, 1)

    def test_cached_and_persistent_properties_guarded_even_after_caching(
        self,
    ) -> None:
        # Populate caches while available.
        self.assertEqual(self.transport.persistent_prop, "persistent-1")
        self.assertEqual(self.transport.cached_prop, "cached-1")
        self.assertEqual(self.transport.persistent_calls, 1)
        self.assertEqual(self.transport.cached_calls, 1)

        # Even though values are cached in __dict__, accessing while unavailable
        # must still raise NotEnabledError.
        self.transport.set_available(False)
        with self.assertRaises(errors.NotEnabledError):
            _ = self.transport.persistent_prop
        with self.assertRaises(errors.NotEnabledError):
            _ = self.transport.cached_prop

        # Re-enabling returns the cached values without recomputing.
        self.transport.set_available(True)
        self.assertEqual(self.transport.persistent_prop, "persistent-1")
        self.assertEqual(self.transport.cached_prop, "cached-1")
        self.assertEqual(self.transport.persistent_calls, 1)
        self.assertEqual(self.transport.cached_calls, 1)

    async def test_allow_when_unavailable_and_mro_inheritance(self) -> None:
        self.transport.set_available(False)
        self.assertEqual(self.transport.base_opted_out(), "base-allowed")
        self.assertEqual(
            self.transport.base_opted_out_prop, "base-prop-allowed"
        )
        self.assertEqual(
            self.transport.base_opted_out_cached_override,
            "base-cached-override-allowed",
        )
        self.assertEqual(self.transport.local_opted_out(), "local-allowed")
        self.assertEqual(
            await self.transport.local_opted_out_async(), "local-async-allowed"
        )
        self.assertEqual(
            self.transport.opted_out_persistent_prop, "persistent-allowed"
        )

    def test_private_static_and_class_methods_not_wrapped(self) -> None:
        self.transport.set_available(False)
        self.assertEqual(self.transport._private_helper(), "private")
        self.assertEqual(self.transport.static_helper(), "static")
        self.assertEqual(
            self.transport.class_helper(), "_ConcreteFakeTransport"
        )

    def test_ensure_available_idempotent_and_preserves_signature(self) -> None:
        wrapped = _ConcreteFakeTransport.op_sync
        self.assertIs(transport.ensure_available(wrapped), wrapped)
        self.assertEqual(
            list(inspect.signature(wrapped).parameters.keys()),
            ["self", "value"],
        )


if __name__ == "__main__":
    unittest.main()
