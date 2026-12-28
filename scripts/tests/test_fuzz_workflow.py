"""The scheduled fuzz workflow covers every fuzz target, asserted on the parsed YAML."""

import tomllib
import unittest

from scripts.tests.release import ROOT
from scripts.tests.release.test_workflows import load, runs, uses


class Fuzz(unittest.TestCase):
    def setUp(self):
        self.wf = load("fuzz.yml")
        [self.job] = self.wf["jobs"].values()

    def test_runs_on_a_schedule_and_never_on_pull_requests(self):
        self.assertEqual(set(self.wf["on"]), {"schedule", "workflow_dispatch"})
        self.assertTrue(self.wf["on"]["schedule"])

    def test_is_read_only(self):
        self.assertEqual(self.wf["permissions"], {"contents": "read"})
        self.assertNotIn("permissions", self.job)

    def test_fuzzes_every_target_seeded_with_its_saved_inputs(self):
        manifest = tomllib.loads((ROOT / "fuzz" / "Cargo.toml").read_text())
        targets = [target["name"] for target in manifest["bin"]]
        self.assertCountEqual(self.job["strategy"]["matrix"]["target"], targets)
        for target in targets:
            self.assertTrue(any((ROOT / "fuzz" / "regressions" / target).iterdir()), target)
        [fuzz] = [step for step in self.job["steps"] if "cargo fuzz run" in runs(step)]
        self.assertIn("fuzz/regressions/$TARGET", fuzz["run"])
        self.assertIn("-max_total_time=", fuzz["run"])

    def test_uses_the_toolchain_it_installs(self):
        [toolchain] = [s for s in self.job["steps"] if uses(s).startswith("dtolnay/rust-toolchain@")]
        self.assertEqual(self.wf["env"]["RUSTUP_TOOLCHAIN"], toolchain["with"]["toolchain"])

    def test_keeps_the_crashing_input_of_a_failed_run(self):
        [upload] = [s for s in self.job["steps"] if uses(s).startswith("actions/upload-artifact@")]
        self.assertEqual(upload["if"], "failure()")
        self.assertEqual(upload["with"]["path"], "fuzz/artifacts/")


if __name__ == "__main__":
    unittest.main()
