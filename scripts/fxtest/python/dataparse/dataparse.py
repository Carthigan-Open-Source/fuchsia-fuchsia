# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Decorator for dataclass interoperability with dicts.

Typical Usage:
from dataparse import dataparse
from dataclasses import dataclass

@dataparse
@dataclass
class WeatherInfo:
    temperature_celsius: float
    rain_percent: float
    weather_description: str

weather = WeatherInfo.from_dict({
  'temperature_celsius': 12.3,
  'rain_percent': 23.3,
  'weather_description': 'Scattered Showers',
  'barometric_pressure': 29.9,
})

print(weather.to_dict())
"""

import dataclasses
import enum
import types
import typing
from collections.abc import Callable, Mapping, Set
from typing import Any, TypeVar


class DataParseError(Exception):
    """Raised when there was an issue matching data against a schema defined by a dataclass."""


T = TypeVar("T")

_BASIC_TYPES = frozenset({str, int, float, bool})


def _identity(val: Any) -> Any:
    return val


def _parse_str(val: Any) -> str:
    if not isinstance(val, str):
        raise DataParseError(f"Expected str, got {type(val).__name__}")
    return val


def _parse_bool(val: Any) -> bool:
    if not isinstance(val, bool):
        raise DataParseError(f"Expected bool, got {type(val).__name__}")
    return val


def _parse_int(val: Any) -> int:
    if not isinstance(val, int) or isinstance(val, bool):
        raise DataParseError(f"Expected int, got {type(val).__name__}")
    return val


def _parse_float(val: Any) -> float:
    if not isinstance(val, (int, float)) or isinstance(val, bool):
        raise DataParseError(f"Expected float, got {type(val).__name__}")
    return val


def _parse_none(val: Any) -> None:
    if val is not None:
        raise DataParseError(f"Expected None, got {type(val).__name__}")
    return None


def _empty_renames(_cls: Any) -> dict[str, str]:
    return {}


def _serialize_value(val: Any) -> Any:
    if type(val) in _BASIC_TYPES or val is None:
        return val
    if hasattr(val, "to_dict"):
        return val.to_dict()
    if isinstance(val, enum.Enum):
        return val.value
    if isinstance(val, set):
        # Store sets as lists for JSON serialization, sorting when elements
        # support ordering (before converting elements to dicts).
        try:
            ordered = sorted(val)
        except TypeError:
            ordered = list(val)
        return [_serialize_value(x) for x in ordered]
    if isinstance(val, list):
        return [_serialize_value(x) for x in val]
    if isinstance(val, dict):
        return {k: _serialize_value(v) for k, v in val.items()}
    return val


@dataclasses.dataclass(frozen=True, slots=True)
class _CompiledField:
    attr_name: str
    serialized_name: str
    deserializer: Callable[[Any], Any]


def _compile_deserializer(field_type: Any) -> Callable[[Any], Any]:
    """Compile a reusable value deserializer for a dataclass field type."""
    while hasattr(field_type, "__supertype__"):
        field_type = field_type.__supertype__

    origin = typing.get_origin(field_type)
    if origin in (types.UnionType, typing.Union):
        args = typing.get_args(field_type)
        if len(args) != 2 or type(None) not in args:
            raise DataParseError(
                "Invalid Union type for dataparse. We support only Optional unions with a single type: "
                + str(args)
            )
        inner_type = args[0] if args[1] is type(None) else args[1]
        inner_deserializer = _compile_deserializer(inner_type)
        return lambda val: None if val is None else inner_deserializer(val)

    if hasattr(field_type, "from_dict"):
        from_dict_fn: Callable[[Any], Any] = field_type.from_dict
        return from_dict_fn

    if origin is list or field_type is list:
        args = typing.get_args(field_type)
        elem_deserializer = (
            _compile_deserializer(args[0]) if args else _identity
        )
        if elem_deserializer is _identity:

            def _parse_plain_list(raw_val: Any) -> list[Any]:
                if not isinstance(raw_val, (list, tuple, set, frozenset)):
                    raise DataParseError(
                        f"Expected a list or set, got {type(raw_val).__name__}"
                    )
                return list(raw_val)

            return _parse_plain_list

        def _parse_typed_list(raw_val: Any) -> list[Any]:
            if not isinstance(raw_val, (list, tuple, set, frozenset)):
                raise DataParseError(
                    f"Expected a list or set, got {type(raw_val).__name__}"
                )
            return [elem_deserializer(v) for v in raw_val]

        return _parse_typed_list

    if origin in (set, Set) or field_type is set:
        args = typing.get_args(field_type)
        elem_deserializer = (
            _compile_deserializer(args[0]) if args else _identity
        )

        def _parse_set(raw_val: Any) -> set[Any]:
            if not isinstance(raw_val, (list, tuple, set, frozenset)):
                raise DataParseError(
                    f"Expected a list or set, got {type(raw_val).__name__}"
                )
            try:
                if elem_deserializer is _identity:
                    return set(raw_val)
                return {elem_deserializer(v) for v in raw_val}
            except TypeError as e:
                raise DataParseError(
                    f"Invalid element for set field: {e}"
                ) from e

        return _parse_set

    if origin in (dict, Mapping) or field_type is dict:
        args = typing.get_args(field_type)
        key_deserializer = (
            _compile_deserializer(args[0]) if len(args) == 2 else _identity
        )
        val_deserializer = (
            _compile_deserializer(args[1]) if len(args) == 2 else _identity
        )
        if key_deserializer is _identity and val_deserializer is _identity:

            def _parse_plain_dict(raw_val: Any) -> dict[Any, Any]:
                if not isinstance(raw_val, Mapping):
                    raise DataParseError(
                        f"Expected a mapping, got {type(raw_val).__name__}"
                    )
                return raw_val if isinstance(raw_val, dict) else dict(raw_val)

            return _parse_plain_dict

        def _parse_typed_dict(raw_val: Any) -> dict[Any, Any]:
            if not isinstance(raw_val, Mapping):
                raise DataParseError(
                    f"Expected a mapping, got {type(raw_val).__name__}"
                )
            return {
                key_deserializer(k): val_deserializer(v)
                for k, v in raw_val.items()
            }

        return _parse_typed_dict

    if isinstance(field_type, type) and issubclass(field_type, enum.Enum):
        enum_map = {
            member.value: member for member in field_type.__members__.values()
        }

        def _parse_enum(raw_val: Any) -> Any:
            try:
                return enum_map[raw_val]
            except (KeyError, TypeError) as e:
                raise DataParseError(
                    f"Enum {field_type} is missing field {raw_val}"
                ) from e

        return _parse_enum

    if field_type is str:
        return _parse_str
    if field_type is bool:
        return _parse_bool
    if field_type is int:
        return _parse_int
    if field_type is float:
        return _parse_float
    if field_type in (None, type(None)):
        return _parse_none

    return _identity


def dataparse(cls: T) -> T:
    """Decorator for dataclass to support converting to and from dictionaries.

    dataclasses.dataclass allows for typed fields to be set by an
    incoming dictionary. Unfortunately, passing a field that is not
    known to the dataclass in the input results in an ArgumentError.
    The @dataparse decorator adds `to_dict` and `from_dict` methods
    (if not already set) to the class to support partial matching
    of input. It additionally provides basic type safety checks,
    and supports recursive definitions.

    Supported field types:
    - int, float, str, bool.
    - Classes decorated with @dataparse.
    - Enums.
    - Lists, sets, and dicts of supported types.
    - Optional unions (`T | None`, `None | T`, or `typing.Optional[T]`).

    Generated Methods:
        dataparse_renames (classmethod): Returns a mapping from
            local variable name to serialized name. For example: {'foo':
            'Foo Value'} will use dictionary key 'Foo Value' to populate
            the field 'foo'.
        to_dict: Returns the serialized value of the object. If set
            on the class, this decorator will not override.
        from_dict (classmethod): Constructs an instance of the class
            based on an incoming dictionary. If set on the class, this
            decorator will not override.

    Args:
        cls: A class to be wrapped.

    Returns:
        A class with additional methods added for interoperability with dicts.

    Raises:
        DataParseError: It is not valid to wrap the given class,
        likely because it was not already @dataclass.
    """
    if not isinstance(cls, type) or not dataclasses.is_dataclass(cls):
        raise DataParseError(
            "@dataparse may only be used on a @dataclass. Make sure your class is wrapped with dataclasses.dataclass first."
        )

    target_cls: type[Any] = cls
    class_fields = dataclasses.fields(target_cls)

    if not hasattr(target_cls, "dataparse_renames"):
        setattr(target_cls, "dataparse_renames", classmethod(_empty_renames))
    renames: dict[str, str] = getattr(target_cls, "dataparse_renames")()
    field_pairs = tuple(
        (f.name, renames.get(f.name, f.name)) for f in class_fields
    )

    def to_dict(self: Any) -> dict[str, Any]:
        out_dict: dict[str, Any] = {}
        for attr_name, serialized_name in field_pairs:
            val = getattr(self, attr_name)
            if val is None:
                continue
            serialized = _serialize_value(val)
            if serialized is not None:
                # Omit null fields.
                out_dict[serialized_name] = serialized
        return out_dict

    if "to_dict" not in target_cls.__dict__:
        setattr(target_cls, "to_dict", to_dict)

    compiled_fields: tuple[_CompiledField, ...] | None = None

    def _get_compiled_fields() -> tuple[_CompiledField, ...]:
        nonlocal compiled_fields
        if compiled_fields is None:
            localns: dict[str, Any] = {
                base.__name__: base for base in reversed(target_cls.__mro__)
            }
            hints: dict[str, Any]
            try:
                hints = typing.get_type_hints(target_cls, localns=localns)
            except Exception:
                hints = {}
            compiled_fields = tuple(
                _CompiledField(
                    attr_name=f.name,
                    serialized_name=renames.get(f.name, f.name),
                    deserializer=_compile_deserializer(
                        hints.get(f.name, f.type)
                    ),
                )
                for f in class_fields
            )
        return compiled_fields

    def from_dict(_cls: Any, input: Mapping[str, Any]) -> Any:
        if not isinstance(input, Mapping):
            raise DataParseError(
                f"Expected a mapping for {target_cls.__name__}.from_dict, got {type(input).__name__}"
            )
        fields_schema = _get_compiled_fields()
        build_args: dict[str, Any] = {}
        for cf in fields_schema:
            if cf.serialized_name in input:
                build_args[cf.attr_name] = cf.deserializer(
                    input[cf.serialized_name]
                )

        try:
            return target_cls(**build_args)
        except TypeError as e:
            raise DataParseError(
                f"Failed to instantiate {target_cls.__name__} from dict: {e}"
            ) from e

    if "from_dict" not in target_cls.__dict__:
        setattr(target_cls, "from_dict", classmethod(from_dict))

    return cls
