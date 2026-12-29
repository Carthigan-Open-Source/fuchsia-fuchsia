# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import unittest
from collections.abc import Sequence
from dataclasses import dataclass, field
from typing import Any

from dataclasses_json_lite import config, dataclass_json


class DataclassesJsonLite(unittest.TestCase):
    def test_simple_field(self) -> None:
        @dataclass_json()
        @dataclass
        class MyClass:
            number: int
            numbers: list[int]
            maybe_number: int | None = None
            maybe_number2: int | None = None

        self.assertEqual(
            MyClass(
                number=12,
                numbers=[1, 2, 3],
                maybe_number=None,
                maybe_number2=None,
            ),
            # pyrefly: ignore[missing-attribute]
            MyClass.from_dict(dict(number=12, numbers=[1, 2, 3])),
        )
        self.assertEqual(
            MyClass(
                number=12, numbers=[1, 2, 3], maybe_number=13, maybe_number2=14
            ),
            # pyrefly: ignore[missing-attribute]
            MyClass.from_dict(
                dict(
                    number=12,
                    numbers=[1, 2, 3],
                    maybe_number=13,
                    maybe_number2=14,
                )
            ),
        )

    def test_rename(self) -> None:
        @dataclass_json()
        @dataclass
        class MyClass:
            number: int = field(metadata=config(field_name="n"))
            numbers: list[int] = field(metadata=config(field_name="ns"))
            numbers2: Sequence[int] = field(metadata=config(field_name="ns2"))

        self.assertEqual(
            MyClass(number=12, numbers=[1, 2, 3], numbers2=[2, 3]),
            # pyrefly: ignore[missing-attribute]
            MyClass.from_dict(dict(n=12, ns=[1, 2, 3], ns2=[2, 3])),
        )

    def test_sub_class(self) -> None:
        @dataclass_json()
        @dataclass
        class UserClass:
            name: str
            age: int

        @dataclass_json()
        @dataclass
        class MyClass:
            member: UserClass
            members: list[list[UserClass]]

        self.assertEqual(
            MyClass(
                member=UserClass(name="A", age=1),
                members=[[UserClass(name="B", age=2)]],
            ),
            # pyrefly: ignore[missing-attribute]
            MyClass.from_dict(
                dict(
                    member=dict(name="A", age=1),
                    members=[[dict(name="B", age=2)]],
                )
            ),
        )

    def test_decoder(self) -> None:
        @dataclass_json()
        @dataclass
        class UserClass:
            name: str
            age: int

        def decoder(json_data: list[Any]) -> UserClass:
            return UserClass(*json_data)

        @dataclass_json()
        @dataclass
        class MyClass:
            member: UserClass = field(metadata=config(decoder=decoder))
            other: UserClass = field(
                metadata=config(decoder=decoder, field_name="O")
            )

        self.assertEqual(
            MyClass(
                member=UserClass(name="A", age=1),
                other=UserClass(name="B", age=2),
            ),
            # pyrefly: ignore[missing-attribute]
            MyClass.from_dict(dict(member=["A", 1], O=["B", 2])),
        )

    def test_unknown_field(self) -> None:
        @dataclass_json()
        @dataclass
        class MyClass:
            age: int = field(metadata=config(field_name="AA"))

        with self.assertRaises(ValueError) as ctx:
            # pyrefly: ignore[missing-attribute]
            MyClass.from_dict(dict(age=1))
        self.assertIn("age", str(ctx.exception))

        with self.assertRaises(ValueError) as ctx:
            # pyrefly: ignore[missing-attribute]
            MyClass.from_dict(dict(banana=1))
            self.assertIn("banana", str(ctx.exception))

    def test_missing_field(self) -> None:
        @dataclass_json()
        @dataclass
        class MyClass:
            age: int
            town: str = "Paris"

        with self.assertRaises(TypeError) as ctx:
            # pyrefly: ignore[missing-attribute]
            MyClass.from_dict(dict())
        self.assertIn(
            "missing 1 required positional argument: 'age'", str(ctx.exception)
        )

    def test_composition(self) -> None:
        @dataclass_json()
        @dataclass
        class MyComposedClass:
            list_sub: list[MyComposedClass]
            opt_sub: MyComposedClass | None = None

        self.assertEqual(
            # pyrefly: ignore[missing-attribute]
            MyComposedClass.from_dict(
                dict(opt_sub=dict(list_sub=[]), list_sub=[dict(list_sub=[])])
            ),
            MyComposedClass(
                opt_sub=MyComposedClass(
                    list_sub=[],
                ),
                list_sub=[MyComposedClass(list_sub=[])],
            ),
        )


if __name__ == "__main__":
    unittest.main()
