#!/usr/bin/env python3
"""Replay the HTML audit with a release browser and an isolated profile.

Pass --wpt PATH to also check every parser page that aborted in the audit.
Each run writes its own logs under target/html5-audit-checks by default.
"""

import argparse
import collections
import csv
import functools
import http.server
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import threading

ROOT = pathlib.Path(__file__).resolve().parents[1]
AUDIT = ROOT / "docs" / "html5-audit"
FIXTURES = AUDIT / "fixtures"


class Handler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def guess_type(self, path):
        if str(path).endswith(".html"):
            return "text/html; charset=utf-8" if self.path.endswith("?utf8") else "text/html"
        return super().guess_type(path)


def check(condition, message):
    if not condition:
        raise ValueError(message)


def validate(name, text):
    if name == "behavior":
        lines = text.splitlines()
        failures = [line for line in lines if not line.endswith(" OK")]
        check(not failures and len(set(lines)) == len(lines) == 100,
              f"{len(lines)} checks, {len(failures)} differences {failures[:3]}")
    elif name == "interfaces":
        for realm, count, slots in [("window", 161, 1610), ("worker", 23, 210)]:
            summary = (f"{realm} · secure context true · interfaces checked {count} · absent 0"
                       f" · named slots checked {slots} · absent 0")
            check(summary in text, f"unexpected {realm} interface counts")
        check("Elements checked 113 · mismatches 0" in text, "element interface mismatch")
    elif name == "semantics":
        for item in ['button "Save changes"', 'button "Send"', 'columnheader "Account"',
                     'progressbar "Uploading"', 'meter "Charge"', 'dialog "Options"']:
            check(item in text.splitlines(), f"missing {item}")
        check("Hidden from AT" not in text and "Inactive" not in text, "excluded button is present")
    elif name == "layout":
        # Use the relationships under test, independent of the machine's fonts.
        sizes = {key: (int(w), int(h), int(y)) for key, w, h, y in
                 re.findall(r"^(\w+) (\d+) (\d+) (-?\d+)$", text, re.MULTILINE)}
        for key in ["plain", "split", "bar", "gauge", "base", "note", "formula", "vector"]:
            check(key in sizes and min(sizes[key][:2]) > 0, f"empty {key} box")
        check(sizes["split"][1] > sizes["plain"][1], "missing wbr opportunity")
        check(sizes["note"][2] < sizes["base"][2], "ruby reading below or beside its base")
        check("Object fallback" not in text, "PNG object fallback is visible")
        for item in ["values 0.5,0.5,1", "secret none visible 0", "closed none visible 0",
                     "find block hidden 1"]:
            check(item in text.splitlines(), f"missing {item}")
    else:
        value, _ = json.JSONDecoder().raw_decode(text[text.index("{"):])
        if name == "scripts":
            check(value == dict(classic=True, module=True, mixedCase=True, paddedModule=False,
                                importMap="loaded", paddedMap="rejected", rulesError=True,
                                toggles=[["closed", "open"]], resolver="function"), str(value))
        elif name == "write":
            check(value == {"during": ["i", "Inserted", False], "after": "i"}, str(value))
        elif name == "map":
            check("Visible legend" in text and
                  value == dict(pixels=160, areas=2, log=["west", "east"]), str(value))
        elif name == "navigables":
            check(all(value.get(key) is True for key in ("inheritedBase", "changedDoc", "changedHistory"))
                  and value.get("svgGetter") == "function"
                  and value.get("objectDocument") == "Loaded child"
                  and value.get("objectWindow") == "object", str(value))
        elif name == "storage":
            # Task ordering between stores is independent.
            check(value["values"] == ["L", "S"] and value["writer"] == []
                  and len(value["recipient"]) == 4, str(value))
            for store, item in [("local", "L"), ("session", "S")]:
                events = [e for e in value["recipient"] if e[0] == store]
                check(events == [[store, None, item], [store, item, None]], str(events))
        elif name == "messaging":
            check(value["window"] == value["worker"] == "InvalidCharacterError"
                  and all(value[key] == [True] * 3 for key in ("direct", "port", "received")),
                  str(value))
        else:
            raise ValueError(f"missing expectations for {name}")


def fixtures(binary, output, env):
    handler = functools.partial(Handler, directory=str(FIXTURES))
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        origin = f"http://127.0.0.1:{server.server_port}"
        cases = [("file", name) for name in ("behavior", "scripts", "write", "layout", "map", "semantics")]
        cases += [("http", name) for name in
                  ("interfaces", "behavior", "scripts", "write", "navigables", "storage", "messaging")]
        cases += [("utf8", name) for name in ("scripts", "write")]
        failed = 0
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for kind, name in cases:
                page = str(FIXTURES / f"{name}.html") if kind == "file" else f"{origin}/{name}.html"
                if kind == "utf8":
                    page += "?utf8"
                flags = {"map": ["--click", "40,40", "--click", "120,40", "--links"],
                         "semantics": ["--format", "semantic"]}.get(name, [])
                label = f"{kind}-{name}"
                try:
                    command = [binary, "--settle", "2", "--timeout", "15", "--js-diagnostics",
                               "--max-chars", "unlimited", *flags, page]
                    with (output / f"{label}.out").open("wb") as out, (output / f"{label}.log").open("wb") as err:
                        result = subprocess.run(command, stdout=out, stderr=err, timeout=60, env=env)
                    check(result.returncode == 0, f"process exit {result.returncode}")
                    log = (output / f"{label}.log").read_text(encoding="utf-8", errors="replace")
                    check("[js-outcome] panicked=true" not in log, "page thread panicked")
                    validate(name, (output / f"{label}.out").read_text(encoding="utf-8"))
                    print("PASS", label, flush=True)
                except (ValueError, KeyError, IndexError, TypeError, subprocess.TimeoutExpired) as error:
                    print("FAIL", label, error, flush=True)
                    failed += 1
        finally:
            server.shutdown()
            thread.join()
        return failed


def check_parser_results(expected, records):
    """Check the URL set as well as statuses. An early stop can leave clean partial output."""
    counts = collections.Counter(record["url"] for record in records)
    check(counts == collections.Counter(expected.keys()), "missing, duplicate or unexpected parser URL")
    total = 0
    for record in records:
        url = record["url"]
        tests = record["subtests"]
        check(record["status"] == "OK" and record["exit_code"] in (None, 0),
              f"{url} {record['status']} exit {record['exit_code']}")
        check(len(tests) >= expected[url] and all(t["status"] == "PASS" for t in tests),
              f"{url} failed or incomplete assertions")
        total += len(tests)
    return total


def parser_pages(wpt, binary, output, env):
    with (AUDIT / "results.csv").open(newline="", encoding="utf-8") as data:
        expected = {row["url"]: int(row["passed"]) for row in csv.DictReader(data)
                    if row["baseline"] == "ABORT"}
    check(len(expected) == 37 and sum(expected.values()) == 1275, "unexpected parser baseline")
    path = output / "parser"
    subprocess.run([sys.executable, ROOT / "tools" / "wpt_run.py",
                    "--wpt", wpt, "--binary", binary, "--jobs", "3", "--timeout-multiplier", "4",
                    "--output", path, *expected], env=env, check=True)
    with (path / "results.jsonl").open(encoding="utf-8") as results:
        total = check_parser_results(expected, [json.loads(line) for line in results])
    print(f"PASS {len(expected)} parser URLs, {total} assertions")


def main():
    target = pathlib.Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=pathlib.Path, default=target / "release" / "trust-headless")
    parser.add_argument("--wpt", type=pathlib.Path, help="also run the 37 original parser crash cases")
    parser.add_argument("--output", type=pathlib.Path, default=target / "html5-audit-checks")
    args = parser.parse_args()
    if not args.binary.is_file():
        parser.error(f"missing release browser {args.binary}")
    args.output.mkdir(parents=True, exist_ok=True)
    output = pathlib.Path(tempfile.mkdtemp(prefix="run-", dir=args.output.resolve()))
    print(f"Results in {output}", flush=True)
    with tempfile.TemporaryDirectory(prefix="trust-audit-") as private:
        env = os.environ.copy()
        for key in ("XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR"):
            directory = pathlib.Path(private) / key
            directory.mkdir(mode=0o700)
            env[key] = str(directory)
        for key in ("TRUST_PRELUDE_FILE", "TRUST_WORKER_PRELUDE_FILE", "TRUST_HEADLESS_PNG"):
            env.pop(key, None)
        failed = fixtures(args.binary.resolve(), output, env)
        if args.wpt:
            try:
                parser_pages(args.wpt.resolve(), args.binary.resolve(), output, env)
            except (ValueError, KeyError, subprocess.CalledProcessError) as error:
                print("FAIL parser", error, file=sys.stderr)
                failed += 1
    return int(failed > 0)


if __name__ == "__main__":
    sys.exit(main())
