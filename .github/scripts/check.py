"""Offline repository checks. Run from the workspace root with Python 3."""
import json
import re
import subprocess
import sys
import unittest
from pathlib import Path

from comments import comments


def output(*args):
    return subprocess.check_output(args, text=True)


def valid_title(title):
    scope, _, change = title.partition(": ")
    return (
        len(title) <= 65
        and title == title.strip()
        and re.fullmatch(r"\w[\w.-]*(?:/\w[\w.-]*)*", scope) is not None
        and scope.lower() not in {"feat", "fix", "chore", "refactor", "perf", "style"}
        and bool(change.strip())
        and change == change.strip()
    )


class Contracts(unittest.TestCase):
    def test_nested_rust_comments(self):
        block = '/* outer\n/* inner /* deeper */ */ changed */'
        source = f'r#"/* literal */"#\n{block}\n// next'
        self.assertEqual(list(comments(Path("lib.rs"), source)), [(2, block), (4, "// next")])
        self.assertEqual(
            list(comments(Path("lib.c"), "/* a /*/ // next")),
            [(1, "/* a /*/"), (1, "// next")],
        )

    def test_titles(self):
        for title in ("audio/alsa: wait for capture", "deps: update alsa", "ui: " + "x" * 61):
            self.assertTrue(valid_title(title), title)
        for title in ("feat: add", "chore: bump", "fix(ui): title", "ui: ", "ui: " + "x" * 62):
            self.assertFalse(valid_title(title), title)

    def test_dependencies(self):
        metadata = json.loads(
            output("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1")
        )
        portable = {
            "librewave-protocol": {"serde"},
            "librewave-device": {"librewave-protocol"},
            "librewave-core": {"librewave-protocol", "serde", "serde_json"},
            "librewave-ipc": {"librewave-core", "serde", "serde_json"},
            "librewave-engine": {"librewave-core", "rubato", "serde", "serde_json"},
        }
        drivers = {"alsa", "alsa-sys", "pipewire", "pipewire-sys", "rusb", "libusb1-sys"}
        for package in metadata["packages"]:
            name = package["name"]
            for dep in package["dependencies"]:
                with self.subTest(package=name, dependency=dep["name"]):
                    if name in portable:
                        self.assertIn(dep["name"], portable[name])
                        self.assertIsNone(dep["target"])
                    if name != "librewave-platform-linux":
                        self.assertNotIn(dep["name"], drivers)
                    if name in {"librewavectl", "librewave", "librewave-ui"}:
                        self.assertNotIn(
                            dep["name"], {"librewaved", "librewave-device", "librewave-engine"}
                        )

    def test_pipewire_tests_require_opt_in(self):
        # Listing uses the compiled test registry without starting a graph.
        args = (
            "cargo", "test", "--locked", "-p", "librewave-platform-linux", "--lib",
            "audio_host::pipewire_graph::tests::integration::", "--", "--list",
        )

        def names(*flags):
            return {line for line in output(*args, *flags).splitlines() if line.endswith(": test")}

        registered = names()
        self.assertTrue(registered)
        self.assertEqual(registered, names("--ignored"))

    def test_led_evidence(self):
        directory = Path("crates/librewave-ui/tests/fixtures")
        fixtures = list(directory.glob("wave3-api5-4-*-led-*.json"))
        self.assertTrue(fixtures)
        for path in fixtures:
            with self.subTest(path=path):
                data = json.loads(path.read_text())
                self.assertEqual(data["model"], "Wave:3")
                self.assertEqual(data["api"], {"major": 5, "minor": 4})
                evidence = data["provenance"]
                self.assertRegex(evidence["source_revision"], r"^[0-9a-f]{40}$")
                self.assertTrue(evidence["collection"].strip())
                self.assertTrue(evidence["limitations"].strip())
                self.assertTrue(Path(evidence["documentation"]).is_file())


if __name__ == "__main__":
    if len(sys.argv) == 2:
        subjects = output("git", "log", "--no-merges", "--format=%s", sys.argv[1], "--")
        for subject in subjects.splitlines():
            if not valid_title(subject):
                sys.exit(f"Use a specific 'area: change' title of at most 65 characters. Got {subject!r}")
    unittest.main(argv=sys.argv[:1])
