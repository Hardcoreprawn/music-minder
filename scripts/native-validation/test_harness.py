import importlib.util
import contextlib
import io
import json
import os
import sqlite3
from pathlib import Path
import tempfile
import unittest
from unittest import mock
import wave
import xml.etree.ElementTree as ET

spec = importlib.util.spec_from_file_location("native_harness", Path(__file__).with_name("run.py"))
harness = importlib.util.module_from_spec(spec)
spec.loader.exec_module(harness)


class HarnessTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="music-minder-native-")
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)

    def test_fixtures_are_deterministic_stereo_audio_at_three_rates(self):
        paths = harness.fixtures(self.directory / "library")
        original = [path.read_bytes() for path in paths]
        harness.fixtures(self.directory / "library")
        self.assertEqual(original, [path.read_bytes() for path in paths])
        for path, rate in zip(paths, (44100, 48000, 96000)):
            with wave.open(str(path)) as audio:
                self.assertEqual((audio.getnchannels(), audio.getsampwidth(),
                                  audio.getframerate(), audio.getnframes()), (2, 2, rate, rate))
                self.assertNotEqual(set(audio.readframes(rate)), {0})

    def test_unsupported_report_is_not_success_and_junit_is_skipped(self):
        checks = {"window": harness.result("passed", "real window"),
                  "accessibility": harness.result("unsupported", "no AX permission")}
        harness.save(self.directory, checks)
        payload = json.loads((self.directory / "report.json").read_text())
        self.assertEqual(payload["overall"], "unsupported")
        suite = ET.parse(self.directory / "junit.xml").getroot()
        self.assertEqual(suite.attrib["skipped"], "1")
        self.assertIsNotNone(suite.find("./testcase/skipped"))
        checks["build"] = harness.result("failed", "compiler failure")
        self.assertEqual(harness.overall(checks), "failed")

    def test_logs_redact_credentials_and_terminal_escapes(self):
        raw = "\x1b[31merror\x1b[0m Bearer abc api_key=xyz password:123 https://me:pw@example.org/a"
        clean = harness.sanitize(raw)
        for secret in ("\x1b", "abc", "xyz", "123", "me:pw"):
            self.assertNotIn(secret, clean)
        self.assertIn("error", clean)

    def test_isolation_has_fresh_database_and_no_inherited_api_credentials(self):
        with mock.patch.dict(os.environ, {"ACOUSTID_API_KEY": "not-for-child"}):
            env = harness.isolated_env(self.directory / "state")
        self.assertNotIn("ACOUSTID_API_KEY", env)
        self.assertEqual(env["MUSIC_MINDER_DB"], str(self.directory / "state" / "library.db"))
        self.assertTrue(Path(env["XDG_CONFIG_HOME"]).is_dir())

    def test_capture_requires_real_png(self):
        path = self.directory / "window.png"
        path.write_text("pretend screenshot")
        self.assertFalse(harness.valid_png(path))

    def test_fixture_scan_uses_the_real_track_artist_schema(self):
        state = self.directory / "state"
        state.mkdir()
        files = harness.fixtures(state / "library")
        migration = (harness.ROOT / "crates" / "soundstore" / "migrations" /
                     "20250101000000_initial_schema.sql")
        with contextlib.closing(sqlite3.connect(state / "library.db")) as db:
            db.executescript(migration.read_text())
            db.execute("INSERT INTO artists (id, name) VALUES (1, 'Native Validation')")
            for path, rate in zip(files, (44100, 48000, 96000)):
                db.execute("INSERT INTO tracks (path, title, artist_id) VALUES (?, ?, 1)",
                           (str(path), f"Synthetic {rate} Hz"))
            db.commit()
        report = self.directory / "report"
        report.mkdir()
        checks = {}
        with mock.patch.object(harness, "execute", return_value=(0, "")), \
                mock.patch.object(harness.subprocess, "Popen",
                                  side_effect=OSError("GUI intentionally not launched")) as launch:
            harness.app_checks(Path("music-minder"), {}, report, state, checks)
        self.assertEqual(checks["fixture-scan"]["status"], "passed")
        launch.assert_called_once()

    def test_command_failure_and_timeout_preserve_sanitized_log(self):
        log = self.directory / "command.log"
        code, _ = harness.execute([harness.sys.executable, "-c",
                                   "print('token=xyz'); raise SystemExit(3)"], log)
        self.assertEqual(code, 3)
        self.assertNotIn("xyz", log.read_text())
        code, _ = harness.execute([harness.sys.executable, "-c",
                                   "import time; time.sleep(2)"], log, timeout=0.05)
        self.assertEqual(code, 124)
        self.assertIn("TIMEOUT", log.read_text())

    def test_native_capture_cannot_pass_without_png_even_with_bom_report(self):
        (self.directory / "native-probe.json").write_text(
            json.dumps({"screenshot": {"status": "passed", "reason": "capture exit zero"}}),
            encoding="utf-8-sig")
        with mock.patch.object(harness.platform, "system", return_value="Windows"), \
                mock.patch.object(harness, "execute", return_value=(0, "")):
            checks = harness.native_probe(42, self.directory, {})
        self.assertEqual(checks["screenshot"]["status"], "failed")

    def test_missing_native_tool_is_unsupported_but_helper_error_is_failed(self):
        with mock.patch.object(harness.platform, "system", return_value="Windows"):
            with mock.patch.object(harness, "execute", return_value=(127, "tool missing")):
                self.assertEqual(harness.overall(harness.native_probe(42, self.directory, {})),
                                 "unsupported")
            with mock.patch.object(harness, "execute", return_value=(1, "helper error")):
                self.assertEqual(harness.overall(harness.native_probe(42, self.directory, {})), "failed")

    def test_finalizer_reports_setup_failure_when_harness_never_ran(self):
        summary = self.directory / "actions-summary.md"
        with mock.patch.dict(os.environ, {"NATIVE_REPORT": str(self.directory),
                                          "JOB_STATUS": "failure",
                                          "GITHUB_STEP_SUMMARY": str(summary)}), \
                mock.patch.object(harness.sys, "argv", ["run.py", "--finalize"]), \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(harness.main(), 0)
        payload = json.loads((self.directory / "report.json").read_text())
        self.assertEqual(payload["overall"], "failed")
        self.assertEqual(payload["checks"]["window"]["status"], "unsupported")
        self.assertIn("FAILED", summary.read_text())

    def test_finalizer_preserves_unsupported_after_intentional_nonzero_exit(self):
        harness.save(self.directory, {"accessibility": harness.result("unsupported", "No provider")},
                     completed=True)
        with mock.patch.dict(os.environ, {"NATIVE_REPORT": str(self.directory),
                                          "JOB_STATUS": "failure",
                                          "GITHUB_STEP_SUMMARY": ""}), \
                mock.patch.object(harness.sys, "argv", ["run.py", "--finalize"]), \
                contextlib.redirect_stdout(io.StringIO()):
            harness.main()
        self.assertEqual(json.loads((self.directory / "report.json").read_text())["overall"], "unsupported")

    def test_interrupted_report_write_preserves_last_valid_report(self):
        harness.save(self.directory, {"build": harness.result("unsupported", "In progress")})
        with mock.patch.object(Path, "write_text", side_effect=OSError("Interrupted write")):
            with self.assertRaises(OSError):
                harness.save(self.directory, {"build": harness.result("passed", "Done")})
        self.assertEqual(json.loads((self.directory / "report.json").read_text())["overall"], "unsupported")


if __name__ == "__main__":
    unittest.main()
