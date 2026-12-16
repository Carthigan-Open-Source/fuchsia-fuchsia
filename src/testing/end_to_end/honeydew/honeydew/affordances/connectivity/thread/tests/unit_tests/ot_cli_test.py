# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for OpenThread CLI parsers."""

from __future__ import annotations

import ipaddress
import unittest

from honeydew.affordances.connectivity.thread import errors, types
from honeydew.affordances.connectivity.thread.utils import ot_cli


class OtCliParserTests(unittest.TestCase):
    """Unit tests for transport-agnostic OpenThread CLI parsers."""

    def test_parse_response_strips_prompt_and_done(self) -> None:
        raw = "> state\r\nleader\r\nDone\r\n"
        self.assertEqual(ot_cli.parse_response("state", raw), ["leader"])
        self.assertEqual(
            ot_cli.parse_role("state", raw), types.ThreadRole.LEADER
        )
        self.assertEqual(
            ot_cli.parse_response(
                "state", ">\r\n> \r\nleader\r\n>\r\nDone\r\n"
            ),
            ["leader"],
        )
        self.assertEqual(
            ot_cli.parse_response("state", "> leader\r\nDone\r\n"),
            ["leader"],
        )

    def test_parse_response_raises_on_error(self) -> None:
        raw = "Error 7: InvalidArgs\r\n"
        with self.assertRaises(errors.ThreadCommandError) as ctx:
            ot_cli.parse_response("dataset channel 99", raw)
        self.assertIn("Error 7: InvalidArgs", str(ctx.exception))

    def test_parse_border_routing_state(self) -> None:
        self.assertEqual(
            ot_cli.parse_border_routing_state(
                "br state", "running\r\nDone\r\n"
            ),
            types.BorderRoutingState.RUNNING,
        )
        self.assertEqual(
            ot_cli.parse_border_routing_state(
                "br state", "> br state\r\nstopped\r\nDone\r\n"
            ),
            types.BorderRoutingState.STOPPED,
        )
        with self.assertRaises(errors.HoneydewThreadError):
            ot_cli.parse_border_routing_state("br state", "Done\r\n")
        with self.assertRaises(errors.HoneydewThreadError):
            ot_cli.parse_border_routing_state(
                "br state", "bogus_state\r\nDone\r\n"
            )

    def test_parse_br_prefixes(self) -> None:
        raw = (
            "Local: fdfc:1ff5:1512:5622::/64\r\n"
            "Favored: fd11:22:33:44::/64 prf:low\r\n"
            "Done\r\n"
        )
        self.assertEqual(
            ot_cli.parse_br_prefixes("br omrprefix", raw),
            types.BorderRoutingPrefixes(
                local=ipaddress.IPv6Network("fdfc:1ff5:1512:5622::/64"),
                favored=ipaddress.IPv6Network("fd11:22:33:44::/64"),
            ),
        )
        self.assertEqual(
            ot_cli.parse_br_prefixes(
                "br omrprefix",
                "Local: none\r\nFavored: ::/0 prf:low\r\nDone\r\n",
            ),
            types.BorderRoutingPrefixes(local=None, favored=None),
        )
        with self.assertRaises(errors.HoneydewThreadError):
            ot_cli.parse_br_prefixes(
                "br omrprefix", "Local: not/a/cidr\r\nDone\r\n"
            )
        with self.assertRaises(errors.HoneydewThreadError):
            ot_cli.parse_br_prefixes(
                "br omrprefix", "fdfc:1ff5:1512:5622::/64\r\nDone\r\n"
            )


if __name__ == "__main__":
    unittest.main()
