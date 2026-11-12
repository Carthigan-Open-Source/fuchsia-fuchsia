# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests verifying Honeydew package layout and ABC architecture rules."""

import abc
import ast
import dataclasses
import importlib
import inspect
import pkgutil
import textwrap
import unittest
from collections import defaultdict
from typing import Any

from honeydew import (
    affordances,
    auxiliary_devices,
    device_classes,
    transports,
)
from honeydew.affordances import affordance as affordance_module
from honeydew.auxiliary_devices.usb_power_hub import usb_power_hub
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports import transport as transport_module
from honeydew.utils import properties

# Domain ABCs that have only 1 concrete implementation in honeydew because
# additional concrete implementations live in vendor/google (ghoneydew).
# Cross-repo >= 2 enforcement is verified in ghoneydew's init_test.py.
#
# How to update honeydew and ghoneydew together:
# - Adding a 2nd implementation in ghoneydew for a 1-impl honeydew class (1 -> 2):
#   1. In honeydew (fxr/): split `<name>.py` into the `<Name>` ABC in `<name>.py`
#      and `<Name>Using<Impl>` in `<name>_using_<impl>.py`, and add
#      `<name>.<Name>` to `_CROSS_REPO_ABCS` below.
#   2. In ghoneydew (tqr/): add the 2nd implementation `<Name>Using<Impl2>`
#      inheriting from `honeydew`'s `<name>.<Name>`.
# - Removing the ghoneydew implementation so only 1 remains in honeydew (2 -> 1):
#   1. In ghoneydew (tqr/): delete the ghoneydew implementation first.
#   2. In honeydew (fxr/): consolidate `<Name>Using<Impl>` back into `<name>.py`
#      as concrete `class <Name>` and remove `<name>.<Name>` from
#      `_CROSS_REPO_ABCS` below.
_CROSS_REPO_ABCS: set[type[abc.ABC]] = {
    usb_power_hub.UsbPowerHub,
}


class ArchitectureTests(unittest.TestCase):
    """Unit tests verifying Honeydew package layout and ABC architecture rules."""

    def test_no_single_implementation_abcs(self) -> None:
        """Verifies ABCs have 2+ implementations and concrete implementations match their ABC contract."""
        discovered_classes: set[type[Any]] = set()
        for pkg, prefix in (
            (affordances, "honeydew.affordances."),
            (auxiliary_devices, "honeydew.auxiliary_devices."),
            (transports, "honeydew.transports."),
        ):
            for _, module_name, ispkg in pkgutil.walk_packages(
                pkg.__path__, prefix
            ):
                parts = module_name.split(".")
                if "tests" in parts or "fidl_servers" in parts:
                    continue
                module = importlib.import_module(module_name)
                for _, obj in inspect.getmembers(module, inspect.isclass):
                    if (
                        obj.__module__ == module_name
                        and obj
                        not in (
                            affordance_module.Affordance,
                            transport_module.Transport,
                        )
                        and not getattr(obj, "_is_protocol", False)
                        and not dataclasses.is_dataclass(obj)
                        and not issubclass(obj, BaseException)
                    ):
                        self.assertFalse(
                            ispkg,
                            f"Affordance/transport class "
                            f"'{obj.__module__}.{obj.__qualname__}' is "
                            "defined directly in '__init__.py'. Move it into "
                            "a dedicated '<name>.py' module with a thin "
                            "'__init__.py' for consistent module layout and "
                            "import paths.",
                        )
                        discovered_classes.add(obj)

        abstract_classes = {
            cls for cls in discovered_classes if inspect.isabstract(cls)
        }
        concrete_classes = {
            cls for cls in discovered_classes if not inspect.isabstract(cls)
        }

        for abc_cls in abstract_classes:
            concrete_subclasses = [
                sub for sub in concrete_classes if issubclass(sub, abc_cls)
            ]
            if abc_cls in _CROSS_REPO_ABCS:
                self.assertGreaterEqual(
                    len(concrete_subclasses),
                    1,
                    f"Cross-repo ABC '{abc_cls.__module__}.{abc_cls.__qualname__}' "
                    "must have at least 1 concrete implementation in honeydew.",
                )
            else:
                self.assertGreaterEqual(
                    len(concrete_subclasses),
                    2,
                    f"Abstract class '{abc_cls.__module__}.{abc_cls.__qualname__}' "
                    f"has {len(concrete_subclasses)} concrete implementation(s) in "
                    f"honeydew ({[c.__qualname__ for c in concrete_subclasses]}). "
                    "Only define an ABC when 2+ concrete implementations exist "
                    "(or add it to _CROSS_REPO_ABCS if another implementation "
                    "lives in ghoneydew); for a single implementation, define "
                    "the concrete class directly in '<name>.py'.",
                )
            is_root_domain_abc = not any(
                issubclass(abc_cls, other) and abc_cls is not other
                for other in abstract_classes
            )
            if is_root_domain_abc:
                mod_leaf = abc_cls.__module__.rsplit(".", 1)[-1]
                self.assertFalse(
                    abc_cls.__name__.endswith("Abc")
                    or mod_leaf.endswith("_abc"),
                    f"Domain ABC '{abc_cls.__module__}.{abc_cls.__qualname__}' "
                    "must be named '<Name>' in '<name>.py' (not '<Name>Abc' in "
                    "'<name>_abc.py').",
                )
                self.assertEqual(
                    mod_leaf.replace("_", ""),
                    abc_cls.__name__.lower(),
                    f"Domain ABC '{abc_cls.__module__}.{abc_cls.__qualname__}' "
                    "must be defined in '<name>.py' matching its class name.",
                )
            for sub_cls in concrete_subclasses:
                for attr_name in dir(sub_cls):
                    if attr_name.startswith("_"):
                        continue
                    self.assertTrue(
                        hasattr(abc_cls, attr_name),
                        f"Concrete implementation '{sub_cls.__qualname__}' "
                        f"defines public attribute/method '{attr_name}' which "
                        f"is not declared on its ABC '{abc_cls.__qualname__}'. "
                        "All public methods and properties of a multi-implementation "
                        "affordance or transport must be part of its ABC contract.",
                    )
                    sub_attr = getattr(sub_cls, attr_name)
                    abc_attr = getattr(abc_cls, attr_name)
                    if callable(sub_attr) and callable(abc_attr):
                        sub_params = [
                            (p.name, p.kind, p.default)
                            for p in inspect.signature(
                                sub_attr
                            ).parameters.values()
                        ]
                        abc_params = [
                            (p.name, p.kind, p.default)
                            for p in inspect.signature(
                                abc_attr
                            ).parameters.values()
                        ]
                        self.assertEqual(
                            sub_params,
                            abc_params,
                            f"Method signature mismatch for "
                            f"'{sub_cls.__qualname__}.{attr_name}': "
                            f"expected parameters {abc_params} from ABC "
                            f"'{abc_cls.__qualname__}', got {sub_params}.",
                        )

    def test_affordance_and_transport_architecture(self) -> None:
        """Verifies single-impl properties return concrete classes and multi-impl properties return their ABC."""
        all_device_classes: list[type[fuchsia_device.FuchsiaDevice]] = [
            fuchsia_device.FuchsiaDevice
        ]
        for _, module_name, ispkg in pkgutil.walk_packages(
            device_classes.__path__, "honeydew.device_classes."
        ):
            if ispkg or "tests" in module_name.split("."):
                continue
            module = importlib.import_module(module_name)
            for _, obj in inspect.getmembers(module, inspect.isclass):
                if (
                    issubclass(obj, fuchsia_device.FuchsiaDevice)
                    and obj is not fuchsia_device.FuchsiaDevice
                    and obj.__module__.startswith("honeydew.device_classes.")
                ):
                    all_device_classes.append(obj)

        # Group concrete affordance, auxiliary device, and transport classes by
        # leaf package first so we know which packages have 1 vs. 2+ impls.
        # Note: Auxiliary devices do not yet share a common base class like
        # Affordance or Transport, so single-implementation auxiliary device
        # classes that do not inherit from an ABC are matched by package name or
        # standard implementation suffixes ("Using" / "Impl").
        package_impls: dict[str, set[type[Any]]] = defaultdict(set)
        for pkg, prefix, base_cls in (
            (
                affordances,
                "honeydew.affordances.",
                affordance_module.Affordance,
            ),
            (
                auxiliary_devices,
                "honeydew.auxiliary_devices.",
                abc.ABC,
            ),
            (
                transports,
                "honeydew.transports.",
                transport_module.Transport,
            ),
        ):
            for _, module_name, ispkg in pkgutil.walk_packages(
                pkg.__path__, prefix
            ):
                parts = module_name.split(".")
                if "tests" in parts or "fidl_servers" in parts:
                    continue
                module = importlib.import_module(module_name)
                if ispkg:
                    loader = getattr(module, "__loader__", None)
                    source = (
                        loader.get_source(module_name)
                        if loader is not None and hasattr(loader, "get_source")
                        else ""
                    ) or ""
                    init_tree = ast.parse(source)
                    non_docstring_stmts = [
                        stmt
                        for stmt in init_tree.body
                        if not (
                            isinstance(stmt, ast.Expr)
                            and isinstance(stmt.value, ast.Constant)
                            and isinstance(stmt.value.value, str)
                        )
                    ]
                    self.assertEqual(
                        non_docstring_stmts,
                        [],
                        f"Package '{module_name}' (__init__.py) must be empty "
                        "(license header / docstring only). Move classes, "
                        "imports, and re-exports into a dedicated '<name>.py' "
                        "module so all packages have a uniform import layout.",
                    )
                pkg_name = module_name.rsplit(".", 1)[0]
                pkg_leaf_flat = pkg_name.rsplit(".", 1)[-1].replace("_", "")
                for _, obj in inspect.getmembers(module, inspect.isclass):
                    if (
                        obj.__module__ == module_name
                        and not inspect.isabstract(obj)
                        and not dataclasses.is_dataclass(obj)
                        and not issubclass(obj, BaseException)
                        and (
                            issubclass(obj, base_cls)
                            or (
                                base_cls is abc.ABC
                                and (
                                    obj.__name__.lower() == pkg_leaf_flat
                                    or "Using" in obj.__name__
                                    or obj.__name__.endswith("Impl")
                                )
                            )
                        )
                    ):
                        package_impls[pkg_name].add(obj)

        property_impls: dict[str, set[type[Any]]] = defaultdict(set)
        property_annotations: list[
            tuple[type[fuchsia_device.FuchsiaDevice], str, type[Any]]
        ] = []

        for dev_cls in all_device_classes:
            for attr_name, attr_val in dev_cls.__dict__.items():
                if not isinstance(
                    attr_val, (properties.Affordance, properties.Transport)
                ):
                    continue

                source = textwrap.dedent(inspect.getsource(attr_val.func))
                tree = ast.parse(source)
                func_def = tree.body[0]
                self.assertIsInstance(
                    func_def, (ast.FunctionDef, ast.AsyncFunctionDef)
                )
                assert isinstance(
                    func_def, (ast.FunctionDef, ast.AsyncFunctionDef)
                )
                self.assertIsNotNone(
                    func_def.returns,
                    f"Property '{dev_cls.__qualname__}.{attr_name}' must have "
                    "a return type annotation.",
                )
                assert func_def.returns is not None
                return_type = eval(  # pylint: disable=eval-used
                    compile(
                        ast.Expression(func_def.returns),
                        filename="<annotation>",
                        mode="eval",
                    ),
                    attr_val.func.__globals__,
                )

                expected_base = (
                    affordance_module.Affordance
                    if isinstance(attr_val, properties.Affordance)
                    else transport_module.Transport
                )
                self.assertTrue(
                    isinstance(return_type, type)
                    and issubclass(return_type, expected_base),
                    f"Return type '{return_type}' of property "
                    f"'{dev_cls.__qualname__}.{attr_name}' must be a class "
                    f"inheriting from '{expected_base.__qualname__}' (not a "
                    "Union or TypeAlias).",
                )
                property_annotations.append((dev_cls, attr_name, return_type))
                if not inspect.isabstract(return_type):
                    property_impls[attr_name].add(return_type)

                # Inspect the AST of the property getter to find all concrete
                # classes instantiated and returned across branches.
                for node in ast.walk(tree):
                    if isinstance(node, ast.Return) and isinstance(
                        node.value, ast.Call
                    ):
                        call_func = node.value.func
                        resolved: Any = None
                        if isinstance(call_func, ast.Name):
                            resolved = attr_val.func.__globals__.get(
                                call_func.id
                            )
                        elif isinstance(
                            call_func, ast.Attribute
                        ) and isinstance(call_func.value, ast.Name):
                            mod_obj = attr_val.func.__globals__.get(
                                call_func.value.id
                            )
                            if mod_obj is not None:
                                resolved = getattr(
                                    mod_obj, call_func.attr, None
                                )
                        if (
                            isinstance(resolved, type)
                            and not inspect.isabstract(resolved)
                            and resolved.__module__.startswith(
                                (
                                    "honeydew.affordances.",
                                    "honeydew.transports.",
                                )
                            )
                        ):
                            property_impls[attr_name].add(resolved)
                            self.assertTrue(
                                issubclass(resolved, return_type),
                                f"Property '{dev_cls.__qualname__}.{attr_name}' "
                                f"returns '{resolved.__qualname__}', which is "
                                f"not a subclass of its return type annotation "
                                f"'{return_type.__qualname__}'.",
                            )

        for dev_cls, attr_name, return_type in property_annotations:
            pkg_name = return_type.__module__.rsplit(".", 1)[0]
            impls = property_impls[attr_name] | {
                cls
                for cls in package_impls.get(pkg_name, set())
                if issubclass(cls, return_type)
            }
            if len(impls) <= 1 and return_type not in _CROSS_REPO_ABCS:
                self.assertFalse(
                    inspect.isabstract(return_type),
                    f"Single-implementation property "
                    f"'{dev_cls.__qualname__}.{attr_name}' is annotated with "
                    f"abstract return type '{return_type.__qualname__}'. "
                    "When only 1 implementation exists, return the concrete "
                    "class directly so IDE Go-to-Definition jumps straight to "
                    "the implementation.",
                )

        generic_bases = {
            abc.ABC,
            affordance_module.Affordance,
            affordance_module.AsyncLazyReady,
            transport_module.Transport,
            object,
        }

        for pkg_name, impls in package_impls.items():
            if len({cls.__module__ for cls in impls}) == 1:
                for single_cls in impls:
                    if any(
                        issubclass(single_cls, cross_abc)
                        for cross_abc in _CROSS_REPO_ABCS
                    ):
                        continue
                    has_domain_abc = any(
                        inspect.isabstract(base) and base not in generic_bases
                        for base in single_cls.__mro__
                    )
                    self.assertFalse(
                        has_domain_abc,
                        f"Single-implementation class "
                        f"'{single_cls.__module__}.{single_cls.__qualname__}' in "
                        f"package '{pkg_name}' inherits from a domain ABC. "
                        "Consolidate single-implementation classes directly into "
                        "'<name>.py' as '<Name>' (or add the ABC to "
                        "_CROSS_REPO_ABCS if another implementation lives in "
                        "ghoneydew).",
                    )
                    mod_leaf = single_cls.__module__.rsplit(".", 1)[-1]
                    self.assertFalse(
                        "_using_" in mod_leaf
                        or mod_leaf.endswith("_impl")
                        or "Using" in single_cls.__name__
                        or single_cls.__name__.endswith("Impl"),
                        f"Single-implementation class "
                        f"'{single_cls.__module__}.{single_cls.__qualname__}' in "
                        f"package '{pkg_name}' uses a multi-implementation module "
                        "or class name. Consolidate it directly into '<name>.py' "
                        "as '<Name>'.",
                    )

        for group_label, impl_set in [
            *(
                (f"property '{name}'", impls)
                for name, impls in property_impls.items()
                if len(impls) >= 2
            ),
            *(
                (f"package '{pkg}'", impls)
                for pkg, impls in package_impls.items()
                if len({cls.__module__ for cls in impls}) >= 2
            ),
        ]:
            common_abcs = set.intersection(
                *(
                    {
                        base
                        for base in cls.__mro__
                        if inspect.isabstract(base)
                        and base not in generic_bases
                    }
                    for cls in impl_set
                )
            )
            self.assertTrue(
                common_abcs,
                f"Multiple concrete implementations {[c.__qualname__ for c in impl_set]} "
                f"found for {group_label}, but they do not share a common "
                "domain ABC. When 2+ implementations exist, define a '<Name>' "
                "ABC in '<name>.py' and place each concrete implementation in "
                "'<name>_using_<impl>.py' (or '<name>_impl.py') inheriting from "
                "'<Name>'.",
            )


if __name__ == "__main__":
    unittest.main()
