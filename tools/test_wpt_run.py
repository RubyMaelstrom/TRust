"""Regression tests for trust-headless outcome classification."""

import signal
import unittest

import wpt_run


class MissingReportTests(unittest.TestCase):
    def test_clean_exit_with_javascript_diagnostics(self):
        log = "page panicked\n[js-outcome] panicked=false modules_skipped=0 fetches=0\n"
        for code in range(4):
            with self.subTest(code=code):
                self.assertEqual(wpt_run.missing_report_status(code, log), "NO_RESULT")

    def test_panics_and_signals(self):
        for code, log in [
            (0, "[js-outcome] panicked=true modules_skipped=0 fetches=1"),
            (0, "thread 'page' (100) panicked at src/page.rs:12:3:\n"),
            (0, "thread 'main' panicked at src/main.rs:3:42:"),
            (-signal.SIGABRT, ""),
            (101, ""),
        ]:
            with self.subTest(code=code, log=log):
                self.assertEqual(wpt_run.missing_report_status(code, log), "CRASH")

    def test_runner_terminated_the_process(self):
        self.assertEqual(wpt_run.missing_report_status(None, ""), "NO_RESULT_TIMEOUT")


if __name__ == "__main__":
    unittest.main()
