# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import enum
import typing
import unittest
from dataclasses import dataclass
from typing import Any, Optional, Union

from dataparse import DataParseError, dataparse

"""The following classes are for test purposes.

They describe a weather API reporting weather status and forecasts
for a specific city.
"""


@dataparse
@dataclass(frozen=True, order=True)
class City:
    name: str


@dataparse
@dataclass
class TemperatureDataPoint:
    temperature_celsius: float
    hour: int


@dataparse
@dataclass
class Weather:
    temperature_celsius: float
    chance_of_rain: float
    description: str
    city: City
    temperature_by_hour: list[TemperatureDataPoint] | None = None
    weather_station_ids: set[int] | None = None
    suggested_cities: set[City] | None = None


@enum.unique
class StatusEnum(enum.Enum):
    OK = "OK"
    Failure = "FAILURE"


@dataparse
@dataclass
class ContainsEnum:
    status: StatusEnum


_UserId = typing.NewType("_UserId", int)


@dataparse
@dataclass
class RecursiveNode:
    name: str
    child: RecursiveNode | None = None


class TestDataParse(unittest.TestCase):
    def test_from_dict(self) -> None:
        """Test basic from_dict.

        This test instantiates a Weather object from a dictionary and asserts that
        the fields were correctly set.
        """

        # pyrefly: ignore[missing-attribute]
        weather: Weather = Weather.from_dict(  # type: ignore[attr-defined]
            {
                "temperature_celsius": 12.0,
                "chance_of_rain": 33.0,
                "description": "scattered showers",
                "city": {"name": "San Francisco"},
            }
        )
        self.assertAlmostEqual(weather.temperature_celsius, 12)
        self.assertAlmostEqual(weather.chance_of_rain, 33)
        self.assertEqual(weather.description, "scattered showers")
        self.assertEqual(weather.city.name, "San Francisco")

    def test_to_dict(self) -> None:
        """Test basic to_dict.

        This test instantiates a Weather object and asserts that it can be
        converted to a dictionary.
        """

        weather = Weather(
            temperature_celsius=14,
            chance_of_rain=5,
            description="sunny",
            city=City(name="San Diego"),
        )
        # pyrefly: ignore[missing-attribute]
        d: dict[str, Any] = weather.to_dict()  # type: ignore[attr-defined]
        self.assertDictEqual(
            d,
            {
                "temperature_celsius": 14,
                "chance_of_rain": 5,
                "description": "sunny",
                "city": {"name": "San Diego"},
            },
        )

    def test_with_collections(self) -> None:
        """Test advanced collection to/from dict.

        This test instantiates a Weather object from a dictionary containing
        all of the different types supported by dataparse, including sets, lists,
        and sets/lists of @dataparse objects. It then converts to and from dicts
        to ensure that the data remains consistent and correct.
        """

        weather_dict = {
            "temperature_celsius": 12.0,
            "chance_of_rain": 33.25,
            "description": "scattered showers",
            "city": {"name": "San Francisco"},
            "temperature_by_hour": [
                {
                    "temperature_celsius": 11,
                    "hour": 13,
                },
                {
                    "temperature_celsius": 11.5,
                    "hour": 15,
                },
                {
                    "temperature_celsius": 12,
                    "hour": 16,
                },
                {
                    "temperature_celsius": 12.25,
                    "hour": 17,
                },
                {
                    "temperature_celsius": 13,
                    "hour": 18,
                },
                {
                    "temperature_celsius": 12,
                    "hour": 19,
                },
            ],
            "weather_station_ids": [1000, 1050, 2000],
            "suggested_cities": [{"name": "Oakland"}, {"name": "San Jose"}],
        }
        # pyrefly: ignore[missing-attribute]
        weather: Weather = Weather.from_dict(weather_dict)  # type: ignore[attr-defined]
        hourly = weather.temperature_by_hour or []
        self.assertEqual(len(hourly), 6)
        self.assertIsInstance(hourly[0], TemperatureDataPoint)
        self.assertIsInstance(weather.suggested_cities, set)
        for v in weather.suggested_cities or set():
            self.assertIsInstance(v, City)
        self.assertSetEqual(
            weather.weather_station_ids or set(), {1000, 2000, 1050}
        )
        self.assertSetEqual(
            weather.suggested_cities or set(),
            {City("Oakland"), City("San Jose")},
        )
        # pyrefly: ignore[missing-attribute]
        serialized = weather.to_dict()  # type: ignore[attr-defined]
        self.assertDictEqual(weather_dict, serialized)

    def test_unsortable_set(self) -> None:
        """Test dataparse with a set of unsortable values.

        Dataparse stores sets as lists in the output for better JSON
        serialization, and it attempts to sort the list before output.
        This test ensures that dataparse does not fail when the set's
        contents cannot be sorted.
        """

        @dataparse
        @dataclass(frozen=True)
        class Name:
            name: str

        @dataparse
        @dataclass
        class WithSet:
            set_of_ids: set[Name]

        val = WithSet(set_of_ids={Name("A"), Name("B")})
        # pyrefly: ignore[missing-attribute]
        val_dict = val.to_dict()  # type: ignore[attr-defined]
        # pyrefly: ignore[missing-attribute]
        new_val: WithSet = WithSet.from_dict(val_dict)  # type: ignore[attr-defined]
        self.assertSetEqual(
            {v.name for v in val.set_of_ids},
            {v.name for v in new_val.set_of_ids},
        )

    def test_renames(self) -> None:
        """Test that field renames are respected by to_dict and from_dict."""

        @dataparse
        @dataclass
        class KV:
            the_key: str
            the_value: str

            @classmethod
            def dataparse_renames(cls) -> dict[str, str]:
                return {"the_key": "The Key", "the_value": "The Value"}

        input_dict = {"The Key": "foo", "The Value": "bar"}
        # pyrefly: ignore[missing-attribute]
        kv: KV = KV.from_dict(input_dict)  # type: ignore[attr-defined]
        self.assertEqual(kv.the_key, "foo")
        self.assertEqual(kv.the_value, "bar")

        # pyrefly: ignore[missing-attribute]
        out: dict[str, Any] = kv.to_dict()  # type: ignore[attr-defined]
        self.assertDictEqual(input_dict, out)

    def test_nulls(self) -> None:
        """Test null handling for dataparse.

        None (JSON: null) values in the input are passed verbatim as
        values in from_dict, but they are omitted in to_dict.
        """

        @dataparse
        @dataclass
        class HasNull:
            value: int | None = None

        # pyrefly: ignore[missing-attribute]
        has_null: HasNull = HasNull.from_dict({"value": None})  # type: ignore[attr-defined]
        self.assertEqual(has_null, HasNull())
        # pyrefly: ignore[missing-attribute]
        out_dict: dict[str, Any] = has_null.to_dict()  # type: ignore[attr-defined]
        # Omit nulls in output.
        self.assertNotIn("value", out_dict)
        self.assertEqual(out_dict, {})

    def test_typing_optional_and_nested_containers(self) -> None:
        """Test typing.Optional, Enum lists, and typed/untyped dicts."""

        @dataparse
        @dataclass
        class OptionalModel:
            city: Optional[City] = None
            status: Optional[StatusEnum] = None
            cities: Optional[list[City]] = None
            city_set: Optional[set[City]] = None
            city_map: Optional[dict[str, City]] = None
            statuses: list[StatusEnum] | None = None
            raw_flags: dict[str, Any] | None = None

        payload = {
            "city": {"name": "Austin"},
            "status": "OK",
            "cities": [{"name": "Boston"}],
            "city_set": [{"name": "Denver"}],
            "city_map": {"hq": {"name": "ExampleCity"}},
            "statuses": ["OK", "FAILURE"],
            "raw_flags": {"limit": None, "exact": True},
        }
        # pyrefly: ignore[missing-attribute]
        parsed: OptionalModel = OptionalModel.from_dict(payload)  # type: ignore[attr-defined]
        self.assertEqual(parsed.city, City("Austin"))
        self.assertEqual(parsed.status, StatusEnum.OK)
        self.assertEqual(parsed.cities, [City("Boston")])
        self.assertEqual(parsed.city_set, {City("Denver")})
        self.assertEqual(parsed.city_map, {"hq": City("ExampleCity")})
        self.assertEqual(parsed.statuses, [StatusEnum.OK, StatusEnum.Failure])
        self.assertEqual(parsed.raw_flags, {"limit": None, "exact": True})
        # pyrefly: ignore[missing-attribute]
        serialized: dict[str, Any] = parsed.to_dict()  # type: ignore[attr-defined]
        self.assertDictEqual(serialized, payload)

        # pyrefly: ignore[missing-attribute]
        empty: OptionalModel = OptionalModel.from_dict({})  # type: ignore[attr-defined]
        # pyrefly: ignore[missing-attribute]
        empty_dict: dict[str, Any] = empty.to_dict()  # type: ignore[attr-defined]
        self.assertEqual(empty_dict, {})

    def test_inheritance_and_recursive_model(self) -> None:
        """Test @dataparse inheritance and self-referential schemas."""

        @dataparse
        @dataclass
        class BaseRecord:
            id: int

        @dataparse
        @dataclass
        class ChildRecord(BaseRecord):
            label: str

        # pyrefly: ignore[missing-attribute]
        child: ChildRecord = ChildRecord.from_dict({"id": 7, "label": "seven"})  # type: ignore[attr-defined]
        self.assertEqual(child, ChildRecord(id=7, label="seven"))
        # pyrefly: ignore[missing-attribute]
        child_dict: dict[str, Any] = child.to_dict()  # type: ignore[attr-defined]
        self.assertDictEqual(child_dict, {"id": 7, "label": "seven"})

        # pyrefly: ignore[missing-attribute]
        tree: RecursiveNode = RecursiveNode.from_dict(  # type: ignore[attr-defined]
            {"name": "root", "child": {"name": "leaf"}}
        )
        self.assertEqual(
            tree, RecursiveNode(name="root", child=RecursiveNode(name="leaf"))
        )
        # pyrefly: ignore[missing-attribute]
        tree_dict: dict[str, Any] = tree.to_dict()  # type: ignore[attr-defined]
        self.assertDictEqual(
            tree_dict, {"name": "root", "child": {"name": "leaf"}}
        )


class TestDataParseErrors(unittest.TestCase):
    def test_unknown_union(self) -> None:
        """Test for failure when we do not expect the union type.

        dataparse only supports optional (Union[Any, None]) unions.
        Ensure that using a different union type raises a DataParseError.
        """

        @dataparse
        @dataclass
        class BadUnion:
            val: Union[int, float]

        self.assertRaises(
            DataParseError,
            # pyrefly: ignore[missing-attribute]
            lambda: BadUnion.from_dict({"val": 30}),  # type: ignore[attr-defined]
        )

    def test_invalid_class(self) -> None:
        """Test that we cannot wrap a non-dataclass with dataparse."""

        def wrap_a_non_dataclass() -> None:
            @dataparse
            class Bad:
                pass

        self.assertRaises(DataParseError, wrap_a_non_dataclass)

    def test_missing_required_field(self) -> None:
        """Test that missing a required field raises DataParseError rather than TypeError."""
        self.assertRaises(
            DataParseError,
            # pyrefly: ignore[missing-attribute]
            lambda: City.from_dict({}),  # type: ignore[attr-defined]
        )

    def test_reversed_optional_union(self) -> None:
        """Test that Union[None, int] (or None | int) works correctly."""

        @dataparse
        @dataclass
        class ReversedOptional:
            val: Union[None, int] = None

        # pyrefly: ignore[missing-attribute]
        obj = ReversedOptional.from_dict({"val": 42})  # type: ignore[attr-defined]
        self.assertEqual(obj.val, 42)

    def test_non_mapping_and_invalid_container_inputs(self) -> None:
        """Test that non-mappings and invalid container inputs raise DataParseError."""

        @dataparse
        @dataclass
        class ContainerSchema:
            items: list[str] | None = None
            tags: set[str] | None = None
            meta: dict[str, str] | None = None

        for bad_root in (42, "str", ["name"], None):
            with self.subTest(bad_root=bad_root):
                with self.assertRaises(DataParseError):
                    # pyrefly: ignore[missing-attribute]
                    City.from_dict(bad_root)  # type: ignore[attr-defined]

        for bad_seq in ("abc", b"abc", {"a": 1}, 123):
            with self.subTest(field="items", bad_seq=bad_seq):
                with self.assertRaises(DataParseError):
                    # pyrefly: ignore[missing-attribute]
                    ContainerSchema.from_dict({"items": bad_seq})  # type: ignore[attr-defined]
            with self.subTest(field="tags", bad_seq=bad_seq):
                with self.assertRaises(DataParseError):
                    # pyrefly: ignore[missing-attribute]
                    ContainerSchema.from_dict({"tags": bad_seq})  # type: ignore[attr-defined]

        for bad_map in ("abc", [1, 2], 123):
            with self.subTest(bad_map=bad_map):
                with self.assertRaises(DataParseError):
                    # pyrefly: ignore[missing-attribute]
                    ContainerSchema.from_dict({"meta": bad_map})  # type: ignore[attr-defined]

        with self.assertRaises(DataParseError):
            # pyrefly: ignore[missing-attribute]
            ContainerSchema.from_dict({"tags": [["unhashable"]]})  # type: ignore[attr-defined]

    def test_null_on_required_and_scalar_type_mismatches(self) -> None:
        """Test explicit null on non-Optional fields and scalar/NewType mismatches."""

        @dataparse
        @dataclass
        class StrictScalars:
            uid: _UserId
            opt_uid: _UserId | None = None
            count: int = 0
            ratio: float = 0.0
            active: bool = False
            title: str = "ok"
            items: list[str] | None = None

        # Valid int on float and NewType fields succeeds.
        # pyrefly: ignore[missing-attribute]
        valid: StrictScalars = StrictScalars.from_dict({"uid": 0, "opt_uid": None, "ratio": 11})  # type: ignore[attr-defined]
        self.assertEqual(valid.uid, 0)
        self.assertIsNone(valid.opt_uid)
        self.assertEqual(valid.ratio, 11)

        invalid_payloads: tuple[dict[str, Any], ...] = (
            {"uid": None},
            {"uid": True},
            {"uid": "7"},
            {"opt_uid": "bad"},
            {"uid": 1, "count": None},
            {"uid": 1, "count": False},
            {"uid": 1, "count": 1.5},
            {"uid": 1, "ratio": None},
            {"uid": 1, "ratio": True},
            {"uid": 1, "ratio": "1.5"},
            {"uid": 1, "active": None},
            {"uid": 1, "active": 1},
            {"uid": 1, "title": None},
            {"uid": 1, "title": ["bad"]},
            {"uid": 1, "items": ["ok", None]},
        )
        for bad_payload in invalid_payloads:
            with self.subTest(bad_payload=bad_payload):
                with self.assertRaises(DataParseError):
                    # pyrefly: ignore[missing-attribute]
                    StrictScalars.from_dict(bad_payload)  # type: ignore[attr-defined]

        with self.assertRaises(DataParseError):
            # pyrefly: ignore[missing-attribute]
            Weather.from_dict({"temperature_celsius": 1.0, "chance_of_rain": 0.0, "description": "ok", "city": None})  # type: ignore[attr-defined]


class TestDataParseEnums(unittest.TestCase):
    def test_valid_enum_type(self) -> None:
        """Test that we can serialize and deserialize enum values."""

        value = ContainsEnum(status=StatusEnum.Failure)
        value2 = ContainsEnum(status=StatusEnum.OK)

        # pyrefly: ignore[missing-attribute]
        value_dict = value.to_dict()  # type: ignore[attr-defined]
        self.assertEqual(value_dict["status"], "FAILURE")
        # pyrefly: ignore[missing-attribute]
        value2_dict = value2.to_dict()  # type: ignore[attr-defined]
        self.assertEqual(value2_dict["status"], "OK")

        self.assertEqual(
            value,
            # pyrefly: ignore[missing-attribute]
            ContainsEnum.from_dict(value_dict),  # type: ignore[attr-defined]
        )
        self.assertEqual(
            value2,
            # pyrefly: ignore[missing-attribute]
            ContainsEnum.from_dict(value2_dict),  # type: ignore[attr-defined]
        )

    def test_invalid_enum_parsing(self) -> None:
        """Test that we throw an error when we encounter an unexpected enum value."""
        for invalid in ("NOT VALID", ["OK"], None):
            with self.subTest(invalid=invalid):
                with self.assertRaises(DataParseError):
                    # pyrefly: ignore[missing-attribute]
                    ContainsEnum.from_dict({"status": invalid})  # type: ignore[attr-defined]
