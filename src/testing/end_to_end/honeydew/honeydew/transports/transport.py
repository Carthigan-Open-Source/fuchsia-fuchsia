# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Abstract base class for Honeydew transport."""

import abc
import functools
import inspect
from collections.abc import Callable, Coroutine
from typing import Any, ParamSpec, TypeVar, overload

from honeydew import errors

T = TypeVar("T")
R = TypeVar("R")
P = ParamSpec("P")

_ALLOW_UNAVAILABLE_ATTR = "_allow_unavailable"
_ENSURE_AVAILABLE_WRAPPED_ATTR = "_is_ensure_available_wrapped"


def allow_when_unavailable(obj: T) -> T:
    """Opt-out decorator allowing a Transport method or property while unavailable.

    By default, `Transport.__init_subclass__` wraps every public sync/async
    instance method and property on `Transport` subclasses with
    `ensure_available`. Decorate a method or property with
    `@allow_when_unavailable` when it must remain callable while
    `is_available` is `False` (for example, `is_available`, `set_available()`,
    teardown hooks like `close()`, or boot callbacks that handle unavailable
    transports gracefully). Opt-outs declared on a base class or ABC are
    inherited automatically by overriding subclasses.

    Args:
        obj: Function, `property`, or `functools.cached_property` to opt out.

    Returns:
        The original `obj` marked to skip `ensure_available` wrapping.
    """
    if isinstance(obj, property):
        for fn in (obj.fget, obj.fset, obj.fdel):
            if fn is not None:
                setattr(fn, _ALLOW_UNAVAILABLE_ATTR, True)
    elif isinstance(obj, functools.cached_property):
        setattr(obj.func, _ALLOW_UNAVAILABLE_ATTR, True)
    else:
        setattr(obj, _ALLOW_UNAVAILABLE_ATTR, True)
    return obj


def _check_available(instance: Any, member_description: str) -> None:
    """Raises NotEnabledError if `instance` is marked unavailable."""
    if not getattr(instance, "is_available", False):
        raise errors.NotEnabledError(
            f"{type(instance).__name__}.{member_description} while "
            f"transport is marked unavailable."
        )


@overload
def ensure_available(
    func: Callable[P, Coroutine[Any, Any, R]],
) -> Callable[P, Coroutine[Any, Any, R]]:
    ...


@overload
def ensure_available(func: Callable[P, R]) -> Callable[P, R]:
    ...


def ensure_available(func: Callable[P, Any]) -> Callable[P, Any]:
    """Decorator raising NotEnabledError if a Transport is marked unavailable.

    Wraps sync and async instance methods while preserving their signatures for
    static type checkers and `inspect.signature`.

    Args:
        func: Sync or async instance method on a `Transport` subclass.

    Returns:
        Wrapped method that checks `self.is_available` before invoking `func`.
    """
    if getattr(func, _ENSURE_AVAILABLE_WRAPPED_ATTR, False):
        return func

    if inspect.iscoroutinefunction(func):

        @functools.wraps(func)
        async def async_wrapper(*args: P.args, **kwargs: P.kwargs) -> Any:
            _check_available(args[0], f"{func.__name__}() called")
            return await func(*args, **kwargs)

        setattr(async_wrapper, _ENSURE_AVAILABLE_WRAPPED_ATTR, True)
        return async_wrapper

    @functools.wraps(func)
    def sync_wrapper(*args: P.args, **kwargs: P.kwargs) -> Any:
        _check_available(args[0], f"{func.__name__}() called")
        return func(*args, **kwargs)

    setattr(sync_wrapper, _ENSURE_AVAILABLE_WRAPPED_ATTR, True)
    return sync_wrapper


class _GuardedCachedProperty(functools.cached_property[Any]):
    """Data-descriptor cached_property that enforces Transport availability.

    Because `functools.cached_property` is a non-data descriptor, values cached
    in `instance.__dict__` would otherwise bypass availability checks once
    populated. Defining `__set__` and `__delete__` makes this a data descriptor
    so `is_available` is checked on every access while preserving caching and
    instance-level override/deletion semantics.
    """

    def __init__(self, func: Callable[[Any], Any], attrname: str) -> None:
        super().__init__(func)
        self.attrname: str | None = attrname
        self.name: str = func.__name__

    def __get__(self, instance: Any, owner: type[Any] | None = None) -> Any:
        if instance is None:
            return self
        _check_available(instance, f"{self.attrname} accessed")
        if self.attrname is not None and self.attrname in instance.__dict__:
            return instance.__dict__[self.attrname]
        return super().__get__(instance, owner)

    def __set__(self, instance: Any, value: Any) -> None:
        if self.attrname is not None:
            instance.__dict__[self.attrname] = value

    def __delete__(self, instance: Any) -> None:
        if self.attrname is not None:
            instance.__dict__.pop(self.attrname, None)


def _is_opted_out_in_bases(
    cls: type[Any], name: str, accessor: str | None = None
) -> bool:
    """Checks base classes in MRO to see if `name` was opted out."""
    for base in cls.__mro__[1:]:
        if name not in base.__dict__:
            continue
        base_attr = base.__dict__[name]

        if isinstance(base_attr, property):
            fn = getattr(base_attr, accessor or "fget", None)
            if fn is not None and getattr(fn, _ALLOW_UNAVAILABLE_ATTR, False):
                return True
        elif isinstance(base_attr, functools.cached_property):
            if getattr(base_attr.func, _ALLOW_UNAVAILABLE_ATTR, False):
                return True
        elif getattr(base_attr, _ALLOW_UNAVAILABLE_ATTR, False):
            return True

    return False


def _should_wrap(
    cls: type[Any], name: str, fn: Any, accessor: str | None = None
) -> bool:
    return (
        fn is not None
        and not getattr(fn, "__isabstractmethod__", False)
        and not getattr(fn, _ALLOW_UNAVAILABLE_ATTR, False)
        and not _is_opted_out_in_bases(cls, name, accessor)
    )


def _wrap_class_methods(cls: type[Any]) -> None:
    """Wraps public instance methods and properties on `cls` with `ensure_available`."""
    for name, attr in list(cls.__dict__.items()):
        if name.startswith("_"):
            continue

        if isinstance(attr, property):
            wrapped_fget: Callable[[Any], Any] | None = (
                ensure_available(attr.fget)
                if attr.fget is not None
                and _should_wrap(cls, name, attr.fget, "fget")
                else attr.fget
            )
            wrapped_fset: Callable[[Any, Any], None] | None = (
                ensure_available(attr.fset)
                if attr.fset is not None
                and _should_wrap(cls, name, attr.fset, "fset")
                else attr.fset
            )
            wrapped_fdel: Callable[[Any], None] | None = (
                ensure_available(attr.fdel)
                if attr.fdel is not None
                and _should_wrap(cls, name, attr.fdel, "fdel")
                else attr.fdel
            )
            if (
                wrapped_fget is not attr.fget
                or wrapped_fset is not attr.fset
                or wrapped_fdel is not attr.fdel
            ):
                setattr(
                    cls,
                    name,
                    type(attr)(
                        wrapped_fget,
                        wrapped_fset,
                        wrapped_fdel,
                        attr.__doc__,
                    ),
                )
        elif isinstance(attr, functools.cached_property):
            if not isinstance(attr, _GuardedCachedProperty) and _should_wrap(
                cls, name, attr.func
            ):
                # `cached_property` is a non-data descriptor, so wrapping only
                # `attr.func` with `ensure_available` would be bypassed once
                # cached in `instance.__dict__`. `_GuardedCachedProperty`
                # checks `_check_available` in `__get__` on both first-time
                # and cached reads.
                setattr(cls, name, _GuardedCachedProperty(attr.func, name))
        elif inspect.isfunction(attr) and _should_wrap(cls, name, attr):
            setattr(cls, name, ensure_available(attr))


class Transport(abc.ABC):
    """Abstract base class for Honeydew transport.

    Every Honeydew transport should inherit from this class and thus is required
    to implement the methods defined in this class.

    All public sync/async instance methods and properties on subclasses are
    automatically guarded with `ensure_available` so calling them while
    `is_available` is `False` raises `errors.NotEnabledError`. Decorate
    specific methods or properties with `@allow_when_unavailable` when they must
    remain callable while unavailable.
    """

    _available: bool = True

    def __init_subclass__(cls, **kwargs: Any) -> None:
        super().__init_subclass__(**kwargs)
        _wrap_class_methods(cls)

    @property
    @allow_when_unavailable
    def is_available(self) -> bool:
        """Returns whether this transport is currently expected to be available."""
        return self._available

    @allow_when_unavailable
    def set_available(self, available: bool) -> None:
        """Sets whether this transport is currently expected to be available at runtime.

        This method only updates Honeydew's runtime availability state; it does
        not enable or disable the underlying transport on the target device.
        Callers must actually disable the transport on the target (for example,
        by running `usb-cli ...` over serial to switch USB configurations) when
        calling `set_available(False)`, and actually re-enable the transport on
        the target (for example, using `usb-cli ...`) before calling
        `set_available(True)`.

        Calling public methods or properties on an unavailable transport raises
        `errors.NotEnabledError` unless opted out with `@allow_when_unavailable`.

        Args:
            available: True if the transport is expected to be available, False
                otherwise.

        Raises:
            TypeError: If `available` is not a `bool`.
            NotSupportedError: If this transport does not allow changing runtime
                availability (for example, `Serial`).
        """
        if not isinstance(available, bool):
            raise TypeError(
                f"Expected bool for available, got {type(available).__name__}: {available!r}"
            )
        self._available = available

    @abc.abstractmethod
    def verify_supported(self) -> None:
        """Verifies that transport implementation is supported by the Fuchsia device.

        This method should be called in every transport implementation's `__init__()` so that if a
        transport is used on a Fuchsia device that does not support it, it will raise
        NotSupportedError.

        Raises:
            NotSupportedError: If transport is not supported.
        """


_wrap_class_methods(Transport)
