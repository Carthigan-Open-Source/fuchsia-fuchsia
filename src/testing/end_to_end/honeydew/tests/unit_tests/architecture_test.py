# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests verifying Honeydew package layout and ABC architecture rules."""

import abc
import ast
import dataclasses
import importlib
import inspect
import pathlib
import pkgutil
import textwrap
import types
import unittest
import zipfile
import zipimport
from collections import defaultdict
from collections.abc import Iterator, Mapping, Sequence
from typing import Any

import honeydew
from honeydew import (
    affordances,
    auxiliary_devices,
    device_classes,
    errors,
    transports,
)
from honeydew.affordances import affordance as affordance_module
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports import transport as transport_module
from honeydew.utils import control_flows, properties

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
_CROSS_REPO_ABCS: set[type[abc.ABC]] = set()

# Honeydew library modules mapped to the exact `mobly.*` targets they may
# import. Honeydew library code must remain test-framework agnostic:
# - Prefer native Python `assert`, standard Python exceptions, or Honeydew
#   errors instead of `mobly.asserts` or `mobly.signals`.
# - Never import or pass Mobly testbed configs, controller objects, or
#   `user_params` into Honeydew library code (keep those in `mobly_controller`
#   or test cases).
# - Reserve `_MOBLY_IMPORT_ALLOWLIST` strictly for unavoidable integration
#   points (such as propagating `mobly.signals.TestSignal` in core retry
#   helpers so test aborts/timeouts are not swallowed, or adapting a
#   Mobly-coupled third-party snippet client like `snippet_uiautomator`).
_MOBLY_IMPORT_ALLOWLIST = types.MappingProxyType(
    {
        "honeydew.affordances.ui_navigation.ui_navigation": frozenset(
            {
                "mobly.controllers.android_device",
                "mobly.controllers.android_device_lib.adb",
                "mobly.utils",
            }
        ),
        "honeydew.utils.common": frozenset({"mobly.signals"}),
        "honeydew.utils.control_flows": frozenset({"mobly.signals"}),
    }
)


def _module_name_for_parts(rel_parts: Sequence[str]) -> str | None:
    trimmed = (
        rel_parts[:-1]
        if rel_parts and rel_parts[-1] == "__init__"
        else rel_parts
    )
    if "tests" in trimmed:
        return None
    return ".".join(("honeydew", *trimmed))


def _load_honeydew_module_sources() -> Mapping[str, str]:
    loader = getattr(honeydew, "__loader__", None)
    if isinstance(loader, zipimport.zipimporter):
        prefix = f"{loader.prefix}honeydew/"
        with zipfile.ZipFile(loader.archive) as zf:
            return {
                module_name: zf.read(name).decode("utf-8")
                for name in zf.namelist()
                if name.startswith(prefix)
                and name.endswith(".py")
                and (
                    module_name := _module_name_for_parts(
                        name.removeprefix(prefix).removesuffix(".py").split("/")
                    )
                )
                is not None
            }

    return {
        module_name: py_file.read_text(encoding="utf-8")
        for root_str in honeydew.__path__
        for py_file in pathlib.Path(root_str).rglob("*.py")
        if (
            module_name := _module_name_for_parts(
                py_file.relative_to(root_str).with_suffix("").parts
            )
        )
        is not None
    }


def _iter_mobly_imports(source: str) -> Iterator[tuple[int, str]]:
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.Import):
            for alias in node.names:
                if alias.name == "mobly" or alias.name.startswith("mobly."):
                    yield (node.lineno, alias.name)
        elif (
            isinstance(node, ast.ImportFrom)
            and node.level == 0
            and node.module is not None
            and (node.module == "mobly" or node.module.startswith("mobly."))
        ):
            for alias in node.names:
                yield (node.lineno, f"{node.module}.{alias.name}")


def _find_mobly_imports(source: str) -> Sequence[tuple[int, str]]:
    return tuple(sorted(_iter_mobly_imports(source)))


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

    def test_all_packaged_modules_are_walkable(self) -> None:
        """Verifies pkgutil.walk_packages visits every packaged non-test module."""
        module_sources = _load_honeydew_module_sources()
        self.assertTrue(module_sources, "No Honeydew module sources found.")
        walked_modules = {
            "honeydew",
            *(
                module_name
                for _, module_name, _ in pkgutil.walk_packages(
                    honeydew.__path__, "honeydew."
                )
                if "tests" not in module_name.split(".")
            ),
        }
        missing_from_walk = tuple(sorted(set(module_sources) - walked_modules))
        self.assertSequenceEqual(
            missing_from_walk,
            (),
            "Packaged Honeydew modules were skipped by pkgutil.walk_packages "
            "(likely missing an __init__.py entry in "
            "src/testing/end_to_end/honeydew/BUILD.bazel, or BUILD.gn not "
            "synced with `fx bazel2gn -d src/testing/end_to_end/honeydew`): "
            f"{missing_from_walk}.",
        )

    def test_honeydew_exception_base_invariants(self) -> None:
        """Verifies global Honeydew exception hierarchy and forbidden bases."""
        # Shared category and cross-cutting bases in honeydew/errors.py.
        self.assertTrue(issubclass(errors.TransportError, errors.HoneydewError))
        self.assertTrue(
            issubclass(errors.TransportConnectionError, errors.TransportError)
        )
        self.assertTrue(
            issubclass(errors.AffordanceError, errors.HoneydewError)
        )
        self.assertTrue(
            issubclass(errors.AuxiliaryDeviceError, errors.HoneydewError)
        )
        self.assertTrue(
            issubclass(errors.HoneydewTimeoutError, errors.HoneydewError)
        )

        # Internal control-flow markers are the only public Honeydew exceptions
        # permitted outside HoneydewError.
        control_flow_markers = frozenset(
            {
                control_flows.RetriableError,
                control_flows.RetryAbortingError,
            }
        )

        # Check every exception class, not only HoneydewError subclasses, so a
        # new error that inherits Exception or built-in TimeoutError directly
        # is caught.
        error_classes: set[type[BaseException]] = set()
        for _, module_name, _ in pkgutil.walk_packages(
            honeydew.__path__, "honeydew."
        ):
            parts = module_name.split(".")
            if "tests" in parts or "fidl_servers" in parts:
                continue
            module = importlib.import_module(module_name)
            for _, obj in inspect.getmembers(module, inspect.isclass):
                if obj.__module__ == module_name and issubclass(
                    obj, BaseException
                ):
                    error_classes.add(obj)
        self.assertIn(errors.HoneydewTimeoutError, error_classes)

        for cls in sorted(error_classes, key=lambda c: c.__qualname__):
            name = f"{cls.__module__}.{cls.__qualname__}"
            with self.subTest(error=name):
                # Built-in `TimeoutError` and `ConnectionError` are `OSError`
                # subclasses, so an `except OSError:` block around a Honeydew
                # call would catch and could swallow these errors.
                self.assertFalse(
                    issubclass(cls, OSError),
                    f"'{name}' must not inherit from OSError (e.g. via the "
                    "built-in TimeoutError or ConnectionError).",
                )
                # `HostCmdError` is reserved for `host_shell.run()` and must be
                # translated into a domain error rather than subclassed.
                if cls is not errors.HostCmdError:
                    self.assertFalse(
                        issubclass(cls, errors.HostCmdError),
                        f"'{name}' must not inherit from HostCmdError; catch "
                        "HostCmdError from host_shell.run() and raise a domain "
                        "error with `from err` instead.",
                    )
                if cls.__name__.endswith("TimeoutError"):
                    self.assertTrue(
                        issubclass(cls, errors.HoneydewTimeoutError),
                        f"'{name}' must inherit from HoneydewTimeoutError.",
                    )
                if (
                    not cls.__name__.startswith("_")
                    and cls not in control_flow_markers
                ):
                    self.assertTrue(
                        issubclass(cls, errors.HoneydewError),
                        f"'{name}' must inherit from HoneydewError.",
                    )

    def test_domain_exceptions_follow_guidelines(self) -> None:
        """Verifies transport, affordance, and auxiliary device exception layout and hierarchy."""
        categories = (
            (
                "transport",
                transports,
                "honeydew.transports.",
                errors.TransportError,
            ),
            (
                "affordance",
                affordances,
                "honeydew.affordances.",
                errors.AffordanceError,
            ),
            (
                "auxiliary device",
                auxiliary_devices,
                "honeydew.auxiliary_devices.",
                errors.AuxiliaryDeviceError,
            ),
        )
        for category_label, pkg, prefix, category_base in categories:
            errors_by_domain: dict[str, set[type[BaseException]]] = defaultdict(
                set
            )
            impl_suffixes_by_domain: dict[str, set[str]] = defaultdict(set)
            transport_has_check_connection: dict[str, bool] = defaultdict(bool)

            for _, module_name, _ in pkgutil.walk_packages(
                pkg.__path__, prefix
            ):
                parts = module_name.split(".")
                if "tests" in parts or "fidl_servers" in parts:
                    continue
                module = importlib.import_module(module_name)
                for _, obj in inspect.getmembers(module, inspect.isclass):
                    if obj.__module__ != module_name:
                        continue
                    if (
                        category_label == "transport"
                        and len(parts) >= 4
                        and issubclass(obj, transport_module.Transport)
                        and obj is not transport_module.Transport
                        and hasattr(obj, "check_connection")
                    ):
                        transport_has_check_connection[
                            f"honeydew.transports.{parts[2]}"
                        ] = True
                    if not issubclass(obj, BaseException):
                        if (
                            not inspect.isabstract(obj)
                            and not obj.__name__.startswith("_")
                            and "Using" in obj.__name__
                        ):
                            impl_suffix = obj.__name__.split("Using", 1)[1]
                            if impl_suffix:
                                impl_suffixes_by_domain[
                                    module_name.rsplit(".", 1)[0]
                                ].add(impl_suffix)
                        continue
                    if obj.__name__.startswith("_"):
                        # Private internal helper exceptions belong in their
                        # implementation module (never in public `errors.py`)
                        # and must still inherit `HoneydewError` or an internal
                        # control-flow marker.
                        self.assertFalse(
                            module_name.endswith(".errors"),
                            f"Private internal {category_label} exception "
                            f"'{module_name}.{obj.__qualname__}' must be "
                            "defined in its implementation module, not in "
                            "public 'errors.py'.",
                        )
                        self.assertTrue(
                            issubclass(
                                obj,
                                (
                                    errors.HoneydewError,
                                    control_flows.RetriableError,
                                    control_flows.RetryAbortingError,
                                ),
                            ),
                            f"Private internal {category_label} exception "
                            f"'{module_name}.{obj.__qualname__}' must inherit "
                            "from HoneydewError (or RetriableError / "
                            "RetryAbortingError).",
                        )
                        continue

                    # Public domain exceptions must live in `<domain>/errors.py`
                    # (never inside implementation/config files or `utils/errors.py`).
                    self.assertTrue(
                        module_name.endswith(".errors")
                        and not module_name.endswith(".utils.errors"),
                        f"Public {category_label} exception "
                        f"'{module_name}.{obj.__qualname__}' must be defined in "
                        "'<domain>/errors.py' (not inside implementation, config, "
                        "or 'utils/errors.py' modules).",
                    )
                    domain_pkg = module_name.rsplit(".", 1)[0]
                    errors_by_domain[domain_pkg].add(obj)

            self.assertTrue(
                errors_by_domain,
                f"Expected at least one {category_label} errors.py module.",
            )

            for domain_pkg, error_classes in sorted(errors_by_domain.items()):
                with self.subTest(category=category_label, domain=domain_pkg):
                    # The base is the domain's only error with no other error of
                    # the same domain among its ancestors.
                    bases = [
                        cls
                        for cls in error_classes
                        if not any(
                            other is not cls and issubclass(cls, other)
                            for other in error_classes
                        )
                    ]
                    names = sorted(cls.__qualname__ for cls in bases)
                    self.assertEqual(
                        len(bases),
                        1,
                        f"{category_label.capitalize()} '{domain_pkg}' must "
                        "define exactly one base error that all its errors "
                        f"inherit; found roots {names}.",
                    )
                    base_cls = bases[0]
                    self.assertEqual(
                        base_cls.__bases__,
                        (category_base,),
                        f"Base error '{base_cls.__qualname__}' of "
                        f"{category_label} '{domain_pkg}' must inherit only "
                        f"from {category_base.__qualname__}; got "
                        f"{[b.__qualname__ for b in base_cls.__bases__]}.",
                    )
                    self.assertTrue(
                        base_cls.__name__.endswith("Error")
                        and not base_cls.__name__.startswith("Honeydew")
                        and not base_cls.__name__.endswith("AffordanceError"),
                        f"Base error '{base_cls.__qualname__}' of "
                        f"{category_label} '{domain_pkg}' must be named "
                        "'<Name>Error' without 'Honeydew' or 'Affordance' "
                        "affixes.",
                    )

                    base_prefix = base_cls.__name__.removesuffix("Error")
                    forbidden_impl_names = {
                        f"{base_prefix}{suffix}Error"
                        for suffix in impl_suffixes_by_domain[domain_pkg]
                    }
                    for cls in error_classes:
                        self.assertNotIn(
                            cls.__name__,
                            forbidden_impl_names,
                            f"'{cls.__module__}.{cls.__qualname__}' is a "
                            "per-implementation exception class; raise "
                            f"'{base_cls.__name__}' directly (with backend "
                            "details in the message) instead of defining "
                            "per-implementation subclasses.",
                        )

                    if category_label == "transport":
                        conn_errors = [
                            cls
                            for cls in error_classes
                            if cls.__name__.endswith("ConnectionError")
                        ]
                        for conn_cls in conn_errors:
                            self.assertTrue(
                                issubclass(
                                    conn_cls, errors.TransportConnectionError
                                ),
                                f"'{conn_cls.__qualname__}' must inherit from "
                                "TransportConnectionError.",
                            )
                        has_check_conn = transport_has_check_connection[
                            domain_pkg
                        ]
                        if has_check_conn:
                            self.assertTrue(
                                conn_errors,
                                f"Transport '{domain_pkg}' implements "
                                "check_connection() and must define a "
                                "<Transport>ConnectionError inheriting from "
                                f"(TransportConnectionError, {base_cls.__name__}).",
                            )
                        else:
                            self.assertFalse(
                                conn_errors,
                                f"Transport '{domain_pkg}' does not implement "
                                "check_connection() and must not define unused "
                                f"connection error(s): {[c.__name__ for c in conn_errors]}.",
                            )

    def test_no_mobly_imports(self) -> None:
        """Verifies Honeydew library modules do not import mobly directly."""
        module_sources = _load_honeydew_module_sources()
        self.assertTrue(module_sources, "No Honeydew module sources found.")
        imports_by_module = {
            module_name: _find_mobly_imports(source)
            for module_name, source in sorted(module_sources.items())
        }
        violations = tuple(
            (module_name, lineno, target)
            for module_name, imports in imports_by_module.items()
            for lineno, target in imports
            if target
            not in _MOBLY_IMPORT_ALLOWLIST.get(module_name, frozenset())
        )
        self.assertSequenceEqual(
            violations,
            (),
            "Honeydew library modules must not depend on mobly: "
            f"{violations}. Use native Python `assert`, standard Python "
            "exceptions, or Honeydew errors instead. If a mobly import is "
            "genuinely unavoidable (see the criteria on "
            "`_MOBLY_IMPORT_ALLOWLIST`), add the `(module, target)` entry to "
            "`_MOBLY_IMPORT_ALLOWLIST` in "
            "src/testing/end_to_end/honeydew/tests/unit_tests/architecture_test.py.",
        )

        stale_allowlist = tuple(
            sorted(
                (module_name, target)
                for module_name, allowed_targets in _MOBLY_IMPORT_ALLOWLIST.items()
                for target in (
                    allowed_targets
                    - {
                        imported_target
                        for _, imported_target in imports_by_module.get(
                            module_name, ()
                        )
                    }
                )
            )
        )
        self.assertSequenceEqual(
            stale_allowlist,
            (),
            "Entries in _MOBLY_IMPORT_ALLOWLIST are no longer imported and "
            f"should be removed: {stale_allowlist}.",
        )

    def test_find_mobly_imports(self) -> None:
        """Verifies _find_mobly_imports extracts mobly targets and ignores literals."""
        sample = textwrap.dedent(
            '''\
            r"""
            import mobly
            """
            # from mobly import signals
            EXAMPLE = """
            from mobly import signals
            """
            import mobly_utils
            from . import mobly
            from .mobly import signals
            import mobly
            import os, mobly.utils as mobly_utils
            from mobly.controllers import android_device as mobly_android_device


            def connect() -> None:
                from mobly import signals, asserts
            '''
        )
        self.assertSequenceEqual(
            _find_mobly_imports(sample),
            (
                (11, "mobly"),
                (12, "mobly.utils"),
                (13, "mobly.controllers.android_device"),
                (17, "mobly.asserts"),
                (17, "mobly.signals"),
            ),
        )


if __name__ == "__main__":
    unittest.main()
