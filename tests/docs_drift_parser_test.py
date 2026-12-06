#!/usr/bin/env python3
"""Regression cases for reference options that used to bypass the drift guard."""
import unittest

from docs_drift_integration import documented_options


REFERENCE = """Every row also accepts `--state`, `--tmux`, `--theme` and `--help` (`-h`).
| `pctl feedback` | `--list` |
"""


class ReferenceOptions(unittest.TestCase):
    def test_global_options_are_read_from_the_reference(self):
        mutated = REFERENCE.replace("--theme", "--review-bogus")
        rows, _, _ = documented_options(mutated, {"feedback"})
        self.assertEqual(rows["feedback"], {
            "--list", "--state", "--tmux", "--review-bogus", "--help", "-h"})
        rows, _, _ = documented_options(REFERENCE.split("\n", 1)[1], {"feedback"})
        self.assertEqual(rows["feedback"], {"--list"})

    def test_routing_prefixes_do_not_hide_command_options(self):
        for prefix in ("--machine <label>", "--host <target>",
                       "--state STATE --machine <label> --tmux TMUX",
                       '--machine="host with spaces"'):
            with self.subTest(prefix=prefix):
                _, examples, _ = documented_options(
                    REFERENCE + f"`pctl {prefix} feedback --list --review-bogus`\n", {"feedback"})
                self.assertEqual(examples.get("feedback"), {"--list", "--review-bogus"})

    def test_local_invalid_option_control(self):
        _, examples, _ = documented_options(
            REFERENCE + "`pctl feedback --list --review-bogus`\n", {"feedback"})
        self.assertEqual(examples["feedback"] - {"--list"}, {"--review-bogus"})

    def test_an_example_that_names_no_command_is_reported_not_skipped(self):
        for prefix in ("--machine <label> --review-bogus", "--machin <label>", "--review-bogus"):
            with self.subTest(prefix=prefix):
                example = f"pctl {prefix} feedback --list"
                _, examples, unresolved = documented_options(REFERENCE + f"`{example}`\n", {"feedback"})
                self.assertEqual((examples, unresolved), ({"feedback": set()}, [example]))
        _, examples, unresolved = documented_options(
            REFERENCE + "`pctl --machine <label> feedback --list`\n`pctl feedbak --list`\n", {"feedback"})
        self.assertEqual((examples, unresolved), ({"feedback": {"--list"}}, ["pctl feedbak --list"]))


if __name__ == "__main__":
    unittest.main()
