"""Machine JSON must survive non-UTF-8 Windows pipe encodings."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from compiler_fixtures import MODEL, fixture


class CliEncodingTests(unittest.TestCase):
    def test_unicode_model_survives_ascii_stdout(self):
        document = fixture()
        model = "urn:test:中文"
        for row in document["results"]["bindings"]:
            if row["s"]["value"] == MODEL:
                row["s"]["value"] = model
        with tempfile.TemporaryDirectory() as directory:
            bindings = Path(directory) / "bindings.json"
            bindings.write_text(json.dumps(document), encoding="utf-8")
            env = os.environ.copy()
            env.update(
                {
                    "PYTHONPATH": str(Path(__file__).resolve().parents[1]),
                    "PYTHONUTF8": "0",
                    "PYTHONIOENCODING": "ascii",
                }
            )
            result = subprocess.run(
                [
                    sys.executable,
                    "-m",
                    "rena_sd",
                    "validate",
                    "--bindings",
                    str(bindings),
                    "--model",
                    model,
                ],
                env=env,
                capture_output=True,
                timeout=20,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stdout)
            self.assertEqual(json.loads(result.stdout)["model"], model)

    def test_export_xmile_offline_and_reject_retired_run_subcommand(self):
        document = fixture()
        with tempfile.TemporaryDirectory() as directory:
            bindings = Path(directory) / "bindings.json"
            xmile_out = Path(directory) / "model.xmile"
            bindings.write_text(json.dumps(document), encoding="utf-8")
            env = os.environ.copy()
            env["PYTHONPATH"] = str(Path(__file__).resolve().parents[1])
            exported = subprocess.run(
                [
                    sys.executable,
                    "-m",
                    "rena_sd",
                    "export",
                    "--bindings",
                    str(bindings),
                    "--model",
                    MODEL,
                    "--output",
                    str(xmile_out),
                    "--start",
                    "0",
                    "--stop",
                    "20",
                    "--dt",
                    "0.25",
                    "--saveper",
                    "1",
                ],
                env=env,
                capture_output=True,
                timeout=20,
                check=False,
            )
            self.assertEqual(exported.returncode, 0, exported.stdout)
            self.assertTrue(xmile_out.is_file())
            self.assertIn(b"<xmile", xmile_out.read_bytes())

            retired = subprocess.run(
                [sys.executable, "-m", "rena_sd", "run", "--model", MODEL],
                env=env,
                capture_output=True,
                timeout=20,
                check=False,
            )
            self.assertNotEqual(retired.returncode, 0)


if __name__ == "__main__":
    unittest.main()
