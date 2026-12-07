#!/usr/bin/env python3
"""Compare search candidates on one verified, immutable production snapshot."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import signal
import socket
import sqlite3
import statistics
import subprocess
import sys
import time

from bench_http import MemorySampler, read_process_rss_kb
from bench_search_api import ClosingConnection, get


def port_for_loopback():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def benchmark_arm(args, binary, label, trial, port):
    dataset_flag = "--masters-dataset" if args.collection == "masters-otb" else "--elite-dataset"
    output = args.output_dir / f"{label}-{trial}.json"
    log = output.with_suffix(".log")
    command = [
        Path(binary).resolve(strict=True), "serve", dataset_flag, args.dataset, "--port", str(port),
        "--masters-discovery", "true", "--masters-game-metadata", "true",
        "--search-concurrency", "2", "--search-deadline-ms", "2000",
    ]
    if args.server_cpus:
        command = ["taskset", "-c", args.server_cpus, *command]
    def connect():
        return ClosingConnection("127.0.0.1", port, timeout=2)
    def rss():
        return read_process_rss_kb(process.pid)
    start = time.monotonic()
    with log.open("w") as stream, subprocess.Popen(
        command, stdout=stream, stderr=subprocess.STDOUT,
        env=dict(os.environ, RUST_LOG="info,chess_database_index::search::suggestions=debug,chess_database_index::search::summary=debug"),
    ) as process:
        memory = MemorySampler(process.pid, 0.02)
        memory.start()
        try:
            while True:
                if process.poll() is not None:
                    raise RuntimeError(f"Server exited during startup. See {log}")
                if time.monotonic() - start > 300:
                    raise RuntimeError(f"Readiness timed out. See {log}")
                try:
                    get(connect, "/ready")
                    break
                except (OSError, RuntimeError):
                    time.sleep(0.1)
            startup_seconds = time.monotonic() - start
            startup_rss = rss()
            start = time.monotonic()
            subprocess.run([
                sys.executable, Path(__file__).with_name("bench_search_api.py"),
                "--url", f"http://127.0.0.1:{port}", "--collection", args.collection,
                "--repetitions", str(args.repetitions), "--workers", str(args.workers), "--output", output,
                "--interactive-repetitions", str(args.interactive_repetitions),
                *(["--interactive-only"] if args.interactive_only else []),
                *(["--enhancements"] if label == "candidate" and not args.existing_only else []),
            ], check=True)
            report = json.loads(output.read_text())
            report["server"] = {
                "startup_seconds": startup_seconds,
                "startup_rss_kib": startup_rss,
                "sampled_peak_rss_kib": memory.stop(),
                "workload_seconds": time.monotonic() - start,
                "affinity": sorted(os.sched_getaffinity(process.pid)),
                "binary_sha256": sha256(Path(binary)),
            }
            output.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
            return report
        finally:
            memory.stop()
            if process.poll() is None:
                process.send_signal(signal.SIGINT)
                try:
                    process.wait(15)
                except subprocess.TimeoutExpired:
                    process.terminate()
                    process.wait(15)


def compare(reports, measurement):
    baseline, candidate = reports["baseline"], reports["candidate"]
    if any(measurement not in report for arm in (baseline, candidate) for report in arm):
        return None
    paired_cases = {}
    for case in baseline[0][measurement]["cases"]:
        values = [
            statistics.median(report[measurement]["cases"][case]["p95_us"] for report in arm)
            for arm in (baseline, candidate)
        ]
        paired_cases[case] = {
            "baseline_p95_us": values[0],
            "candidate_p95_us": values[1],
            "change_pct": 100 * (values[1] / values[0] - 1) if min(values) else None,
        }
    return paired_cases


def catalog_baseline(metadata):
    queries = {
        "eco_set": "SELECT ordinal FROM games WHERE eco IN ('B90', 'B91', 'B92') ORDER BY ordinal LIMIT 25",
        "broad_category_set": "SELECT count(*) FROM games WHERE time_control_category IN ('blitz', 'rapid', 'classical', 'unknown')",
        "player_matchup_set": """SELECT ordinal FROM games WHERE
            (white_player_id IN (1, 2) AND black_player_id IN (3, 4)) OR
            (white_player_id IN (3, 4) AND black_player_id IN (1, 2)) ORDER BY ordinal LIMIT 25""",
        "player_name_seek": """SELECT normalized_name FROM player_names INDEXED BY player_names_exact
            WHERE normalized_name >= 'a' ORDER BY normalized_name LIMIT 1""",
        "event_name_seek": """SELECT normalized_name FROM events INDEXED BY events_name
            WHERE normalized_name >= 'a' ORDER BY normalized_name LIMIT 1""",
    }
    with sqlite3.connect(f"{metadata.as_uri()}?immutable=1", uri=True) as catalog:
        return {
            "schema_version": catalog.execute("PRAGMA user_version").fetchone()[0],
            "player_name_rows": catalog.execute("SELECT count(*) FROM player_names").fetchone()[0],
            "event_rows": catalog.execute("SELECT count(*) FROM events").fetchone()[0],
            "query_plans": {
                name: [row[3] for row in catalog.execute("EXPLAIN QUERY PLAN " + sql)]
                for name, sql in queries.items()
            },
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("baseline", "candidate", "dataset", "output-dir"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--collection", choices=("elite-online", "masters-otb"), required=True)
    parser.add_argument("--repetitions", type=int, default=20)
    parser.add_argument("--interactive-repetitions", type=int, default=200,
                        help="Minimum number of samples per existing interactive case")
    parser.add_argument("--workers", type=int, default=2)
    parser.add_argument("--pairs", type=int, default=3)
    parser.add_argument("--server-cpus")
    parser.add_argument("--interactive-only", action="store_true")
    parser.add_argument("--existing-only", action="store_true",
                        help="Run the same existing workloads in both arms for timing controls")
    args = parser.parse_args()
    if min(args.repetitions, args.interactive_repetitions, args.workers, args.pairs) < 1:
        parser.error("repetition counts, workers and pairs must be positive")
    args.output_dir.mkdir(parents=True, exist_ok=True)
    args.dataset = args.dataset.resolve(strict=True)
    snapshot = (args.dataset / "current").resolve(strict=True)
    metadata = snapshot / "search" / "metadata.sqlite"
    port = port_for_loopback()
    reports = {"baseline": [], "candidate": []}
    for trial in range(1, args.pairs + 1):
        order = ("baseline", "candidate") if trial % 2 else ("candidate", "baseline")
        for variant in order:
            print(f"{args.collection} pair {trial}/{args.pairs} {variant}", flush=True)
            report = benchmark_arm(args, getattr(args, variant), variant, trial, port)
            if report["dataset"]["dataset_version"] != snapshot.name:
                raise RuntimeError("Active snapshot changed during the benchmark")
            reports[variant].append(report)
        baseline = reports["baseline"][-1]
        candidate = reports["candidate"][-1]
        for name, path in baseline["workload"].items():
            if candidate["workload"].get(name) != path:
                raise RuntimeError(f"Compatibility probe URL changed for {name}")
        if baseline["regression_probes"] != candidate["regression_probes"]:
            raise RuntimeError("A legacy or scalar search response changed")
    comparison = {
        "snapshot": snapshot.name,
        "collection": args.collection,
        "catalog_bytes": metadata.stat().st_size,
        "catalog_sha256": sha256(metadata),
        "sqlite_catalog": catalog_baseline(metadata),
        "pairs": args.pairs,
        "repetitions": args.repetitions,
        "interactive_repetitions": max(args.interactive_repetitions, args.repetitions),
        "workers": args.workers,
        "interactive_only": args.interactive_only,
        "existing_only": args.existing_only,
        "client_affinity": sorted(os.sched_getaffinity(0)),
        "serial": compare(reports, "search"),
        "interactive_repeat": compare(reports, "interactive_repeat"),
        "compatibility_probes_match": True,
    }
    (args.output_dir / "comparison.json").write_text(json.dumps(comparison, indent=2, sort_keys=True) + "\n")


if __name__ == "__main__":
    main()
