"""Guard against false passes when a fixture or a WPT process stops early."""

import unittest

import check_html5_audit as audit


class FixtureTests(unittest.TestCase):
    def test_behavior_requires_all_checks_once(self):
        lines = [f"test{i} OK" for i in range(100)]
        audit.validate("behavior", "\n".join(lines))
        for altered in (lines[:-1], lines[:-1] + [lines[0]], lines[:-1] + ["test99 expected x got y"]):
            with self.assertRaises(ValueError):
                audit.validate("behavior", "\n".join(altered))

    def test_storage_order_is_checked_within_each_store(self):
        text = ('{"values":["L","S"],"writer":[],"recipient":'
                '[["session",null,"S"],["session","S",null],["local",null,"L"],["local","L",null]]}')
        audit.validate("storage", text)
        with self.assertRaises(ValueError):
            audit.validate("storage", text.replace('["local","L",null]', '["local",null,"L"]'))


class ParserTests(unittest.TestCase):
    def test_require_complete_reports_and_clean_processes(self):
        expected = {"/case": 1}
        page = dict(url="/case", status="OK", exit_code=0, subtests=[{"status": "PASS"}])
        self.assertEqual(1, audit.check_parser_results(expected, [page]))
        # WPT can terminate a still-running browser after receiving its complete report.
        self.assertEqual(1, audit.check_parser_results(expected, [dict(page, exit_code=None)]))
        for records in ([], [page, page], [dict(page, url="/other")], [dict(page, exit_code=-6)],
                        [dict(page, status="CRASH")], [dict(page, status="TIMEOUT")],
                        [dict(page, subtests=[])], [dict(page, subtests=[{"status": "FAIL"}])]):
            with self.subTest(records=records), self.assertRaises(ValueError):
                audit.check_parser_results(expected, records)


if __name__ == "__main__":
    unittest.main()
