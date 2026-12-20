"""Regression tests for trust-headless outcome classification."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import io
import json
import os
from pathlib import Path
import signal
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import wpt_run


class ReportHandlerTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.results = Path(directory.name)
        handler = {}
        exec(wpt_run.REPORT_PY % {"results": directory.name}, handler)
        self.handle = handler["main"]

    def submit(self, report):
        request = SimpleNamespace(body=json.dumps(report).encode())
        return self.handle(request, None)[0]

    def test_concurrent_completions_for_one_url_publish_whole_reports(self):
        url = "http://web-platform.test/sample.html?variant=1"
        reports = [{"url": url, "tests": [n] * (n + 1)} for n in range(4)]
        ready = threading.Barrier(len(reports), timeout=10)
        replace = os.replace

        def publish(source, target):
            ready.wait()  # Complete every write before any rename.
            replace(source, target)

        with patch.object(os, "replace", publish), ThreadPoolExecutor(len(reports)) as pool:
            self.assertEqual(list(pool.map(self.submit, reports)), [200] * len(reports))
        result = self.results / (wpt_run.key_for(url) + ".json")
        self.assertEqual(list(self.results.iterdir()), [result])
        self.assertIn(json.loads(result.read_text()), reports)

    def test_failed_publication_preserves_previous_result_and_removes_temporary_file(self):
        report = {"url": "/sample.html", "tests": []}
        self.assertEqual(self.submit(report), 200)
        with patch.object(os, "replace", side_effect=OSError), self.assertRaises(OSError):
            self.submit(dict(report, tests=[42]))
        result, = self.results.iterdir()
        self.assertEqual(json.loads(result.read_text()), report)


class ViewportTests(unittest.TestCase):
    def test_parse_css_viewport(self):
        self.assertEqual(wpt_run.parse_viewport("800x600"), (800, 600))
        self.assertEqual(wpt_run.parse_viewport("1100X720"), (1100, 720))

    def test_reject_malformed_or_zero_dimensions(self):
        for value in ("", "0x600", "800x0", "800x-1", "1.5x20", "800x600px", "800x", "1x2x3"):
            with self.subTest(value=value), self.assertRaises(argparse.ArgumentTypeError):
                wpt_run.parse_viewport(value)


class HarnessUrlTests(unittest.TestCase):
    def test_registrable_host_includes_subdomains_and_keeps_variants(self):
        for host in ("localhost", "web-platform.localhost"):
            for prefix, flags in [("", []), ("www.", ["www"])]:
                test = {"url": "/a?one=2#part", "flags": flags}
                with self.subTest(host=host, flags=flags):
                    self.assertEqual(wpt_run.harness_url(test, f"http://{host}:8000"),
                                     f"http://{prefix}{host}:8000/a?one=2#part")


class ConsoleReportTests(unittest.TestCase):
    def test_console_accepts_only_complete_matching_reports(self):
        prefix = b"trust-js: console: info: __TRUST_WPT_REPORT__"
        report = {"url": "http://localhost:123/a?q=1", "harness": {"status": 0}, "tests": []}
        data = json.dumps(report).encode()
        log = io.BytesIO(b"unrelated\n" + prefix + b"invalid\n" +
                         prefix + data.replace(b"?q=1", b"?q=2") + b"\n" + prefix + data[:12])
        self.assertIsNone(wpt_run.console_completion(log, "/a?q=1"))
        position = log.tell()
        log.seek(0, 2)
        log.write(data[12:] + b"\n")
        log.seek(position)
        self.assertEqual(wpt_run.console_completion(log, "/a?q=1"), report)
        self.assertIsNone(wpt_run.console_completion(log, "/a?q=1"))


class ResultStatusTests(unittest.TestCase):
    def test_clean_exit_with_javascript_diagnostics(self):
        log = "page panicked\n[js-outcome] panicked=false modules_skipped=0 fetches=0\n"
        for code in range(4):
            with self.subTest(code=code):
                self.assertEqual(wpt_run.result_status(code, log), "NO_RESULT")

    def test_panics_and_signals(self):
        for code, log in [
            (0, "[js-outcome] panicked=true modules_skipped=0 fetches=1"),
            (0, "thread 'page' (100) panicked at src/page.rs:12:3:\n"),
            (0, "thread 'main' panicked at src/main.rs:3:42:"),
            (-signal.SIGABRT, ""),
            (101, ""),
        ]:
            with self.subTest(code=code, log=log):
                self.assertEqual(wpt_run.result_status(code, log), "CRASH")

    def test_completed_harness_does_not_mask_a_page_thread_panic(self):
        panic = "thread 'trust-page-trust-js' (42) panicked at src/page.rs:1:2:\n"
        for code in (None, 0):
            with self.subTest(code=code):
                self.assertEqual(wpt_run.result_status(code, panic, {"status": 0}), "CRASH")
                self.assertEqual(wpt_run.result_status(code, panic), "CRASH")
                self.assertEqual(wpt_run.result_status(code, "", {"status": 0}), "OK")
                self.assertEqual(wpt_run.result_status(code, "", {}), "ERROR")
        self.assertEqual(wpt_run.result_status(-signal.SIGABRT, "", {"status": 0}), "CRASH")

    def test_runner_terminated_the_process(self):
        self.assertEqual(wpt_run.result_status(None, ""), "NO_RESULT_TIMEOUT")


if __name__ == "__main__":
    unittest.main()
