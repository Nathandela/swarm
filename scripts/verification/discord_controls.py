#!/usr/bin/env python3
"""Time the compiled private Discord fixtures against loopback peers. No real accounts."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys
import tempfile
import time

TESTS = {
    "integrated": "registration::tests::session::pressure::integrated_stalled_manager_witness",
    "saturation": "callbacks::tests::blocked_http_lanes_do_not_starve_reads_heartbeat_or_revocation",
}


def sample(binary, name, root):
    test = "discord::controls::" + TESTS[name]
    args = [binary, test, "--exact", "--nocapture", "--test-threads=1"]
    if name == "integrated":
        args.append("--ignored")
    env = {"PATH": "/usr/bin:/bin", "LANG": "C", "HOME": str(root), "TMPDIR": str(root)}
    log = root / "last.log"
    with log.open("wb") as stream:
        proc = subprocess.Popen(args, env=env, cwd=root, stdin=subprocess.DEVNULL,
                                stdout=stream, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 30
        try:
            while True:
                pid, status, usage = os.wait4(proc.pid, os.WNOHANG)
                if pid:
                    proc.returncode = os.waitstatus_to_exitcode(status)
                    break
                if time.monotonic() >= deadline:
                    raise TimeoutError(test)
                time.sleep(0.01)
        finally:
            if proc.returncode is None:
                proc.kill()
                proc.wait()
    lines = log.read_text().splitlines()
    prefix = "DISCORD_SAMPLE "
    reports = [json.loads(line.split(prefix, 1)[1]) for line in lines if prefix in line]
    if proc.returncode or len(reports) != 1 or not any("1 passed; 0 failed" in line for line in lines):
        raise RuntimeError(f"{test} failed\n" + "\n".join(lines[-20:]))
    record = reports[0]
    record["rss_bytes"] = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
    record["cpu_seconds"] = usage.ru_utime + usage.ru_stime
    return record


def distribution(values):
    rows = sorted(values)
    return {"n": len(rows), "p50": statistics.median(rows),
            "p95": rows[math.ceil(len(rows) * 0.95) - 1], "worst": rows[-1]}


def summarize(rows):
    timing = {verb: distribution(r["latency_us"][verb] for r in rows)
              for verb in rows[0]["latency_us"]}
    return {"latency_us": timing, "max_rss_bytes": max(r["rss_bytes"] for r in rows),
            "max_cpu_seconds": max(r["cpu_seconds"] for r in rows)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test_binary", type=Path)
    parser.add_argument("output", type=Path, help="new evidence directory")
    parser.add_argument("--trials", type=int, default=100)
    args = parser.parse_args()
    if not 1 <= args.trials <= 1000 or sys.platform not in ("darwin", "linux"):
        parser.error("Use 1–1000 trials on macOS or Linux")
    binary = args.test_binary.resolve(strict=True)
    args.output.mkdir(mode=0o700)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    results = {name: [] for name in TESTS}
    parent = "/private/tmp" if sys.platform == "darwin" else "/tmp"
    with tempfile.TemporaryDirectory(prefix="dc.", dir=parent) as scratch, \
            (args.output / "samples.jsonl").open("x") as log:
        for trial in range(args.trials):
            for name in TESTS:
                record = sample(binary, name, Path(scratch))
                results[name].append(record)
                print(json.dumps({"trial": trial + 1, "test": name, **record}), file=log, flush=True)
    if hashlib.sha256(binary.read_bytes()).hexdigest() != digest:
        raise RuntimeError("The test binary changed during the run")
    report = {name: summarize(rows) for name, rows in results.items()}
    report.update(trials=args.trials, binary_sha256=digest, os=platform.system(), arch=platform.machine())
    integrated = results["integrated"]
    rejected = sum(r["injected_503"] for r in integrated)
    missed = sum(r["callback_misses"] for r in integrated)
    report["integrated"].update(
        reads=sum(r["confirmed_reads"] for r in integrated), injected_503=rejected,
        unexpected_misses=missed - rejected, peak_fds=max(r["fd_sample"] for r in integrated),
        min_hold_us=min(r["held_us"] for r in integrated))
    report["saturation"].update(
        rejected=sum(r["overflow_rejections"] for r in results["saturation"]),
        slowest_of_six_hangups_us=distribution(r["slowest_hangup_us"] for r in results["saturation"]))
    encoded = json.dumps(report, indent=2, sort_keys=True) + "\n"
    (args.output / "report.json").write_text(encoded)
    print(encoded, end="")
    if missed != rejected or report["integrated"]["reads"] != args.trials * 5 or any(
        stats["p95"] >= 2_000_000 or stats["worst"] >= 3_000_000
        for name in TESTS for stats in report[name]["latency_us"].values()
    ):
        raise SystemExit("Discord responsiveness gate failed")


if __name__ == "__main__":
    main()
