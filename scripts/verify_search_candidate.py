#!/usr/bin/env python3
"""Exercise candidate routes, matched focused timings, and software-only rollback."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
import socket
import struct
import threading
import time
from urllib.parse import urlsplit

from bench_http import compute_percentiles
from bench_legacy_api import COLLECTIONS, LONG_LINE, START, request
from bench_search_api import ClosingConnection, get, measure, with_query

CAPABILITIES = ("multi_value_filters", "player_suggestions", "event_suggestions", "game_summary")
ECO = [f"{group}{number:02}" for group in "ABCDE" for number in range(100)]
FAMILY = ECO[120:200]
POSITION = "e4,c5,Nf3"


def read(connect, path, allowed=(200,)):
    with connect() as client:
        status, etag, body, elapsed = request(client, path)
    if status not in allowed:
        raise RuntimeError(f"{status} {path}: {body[:300]!r}")
    return status, etag, body, elapsed


def scalar_contract(connect, collection, version, saved_cursor=None):
    games = f"/v1/collections/{collection}/games"
    scalar = with_query(games, eco="B90", limit=2)
    page = get(connect, scalar)
    cursor = saved_cursor or page["next_cursor"]
    assert cursor and page["next_cursor"] == cursor
    next_path = f"{scalar}&cursor={cursor}"
    assert set(item["id"] for item in page["games"]).isdisjoint(
        item["id"] for item in get(connect, next_path)["games"])
    pgn = f"{games}/{page['games'][0]['id']}"
    assert read(connect, pgn)[2].startswith(b"[Event ")
    paths = {
        "legacy": with_query("/v1/explorer/position", collection=collection, moves=POSITION),
        "pgn": pgn,
        "scalar_page": scalar,
        "scalar_next": next_path,
        "player_exact": with_query(f"/v1/collections/{collection}/players", name=page["games"][0]["white"]),
    }
    signatures = {}
    for label, path in paths.items():
        status, etag, body, _ = read(connect, path)
        signatures[label] = {"status": status, "etag": etag, "sha256": hashlib.sha256(body).hexdigest()}
    return {"version": version, "cursor": cursor, "responses": signatures}


def smoke(connect, collection, version):
    root = f"/v1/collections/{collection}"
    games = f"{root}/games"
    summaries = f"{games}/summary"
    legacy = "/v1/explorer/position"
    filtered = f"{legacy}/filtered"
    eco = ",".join(FAMILY)
    position = dict(moves=POSITION, continuation="d6", eco_any=eco, result_any="1-0,0-1")
    # Check large-family browse and pagination separately from costly aggregates.
    family_path = with_query(games, eco_any=eco, limit=3, exact_count="true")
    family = get(connect, family_path)
    next_path = with_query(
        games, eco_any=",".join(reversed(FAMILY)) + ",b20,B99", limit=3,
        exact_count="true", cursor=family["next_cursor"],
    )
    next_page = get(connect, next_path)
    assert next_page["total_games"] == family["total_games"] > 0
    assert set(g["id"] for g in family["games"]).isdisjoint(g["id"] for g in next_page["games"])
    assert all(g["eco"] in FAMILY for g in family["games"] + next_page["games"])
    universe = get(connect, with_query(games, eco_any=",".join(ECO), exact_count="true", limit=1))
    all_games = get(connect, with_query(games, exact_count="true", limit=1))
    assert 0 < universe["total_games"] <= all_games["total_games"]

    # Choose a published game identity to keep the exact position summary selective.
    seed = get(connect, with_query(games, moves=POSITION, continuation="d6", limit=60))["games"]
    example = next(game for game in seed if game["eco"] in FAMILY and game["result"] in ("1-0", "0-1")
                   and game["event_id"])
    scopes = [dict(player_ids_any=example["white_player_id"], version=version)]
    if example["event_id"]:
        scopes.append(dict(event_ids_any=example["event_id"], version=version))
    exact = summary = None
    for scope in scopes:
        exact = get(connect, with_query(games, **position, **scope, exact_count="true", limit=3))
        summary = get(connect, with_query(summaries, **position, **scope))
        assert exact["total_games"] == summary["total_games"]
        assert summary["total_games"] == sum(summary["outcomes"][key] for key in ("white_wins", "draws", "black_wins", "unknown"))
        if exact["total_games"]:
            break
    assert exact["total_games"] > 0

    decisive = get(connect, with_query(filtered, collection=collection, moves=POSITION, result_any="1-0,0-1"))
    assert decisive["total_games"] > 0 and decisive["draws"] == 0
    assert decisive["white_wins"] + decisive["black_wins"] == decisive["total_games"]
    assert decisive["total_games"] == sum(move["total_games"] for move in decisive["moves"])
    assert get(connect, with_query(filtered, collection=collection, moves=POSITION, result_any="*"))["total_games"] == 0
    assert get(connect, with_query(root + "/players", mode="approximate", query=example["white"], limit=20))["players"]
    assert get(connect, with_query(root + "/events", mode="approximate", query=example["event"], limit=20))["events"]
    status, _, body, _ = read(connect, with_query(games, **dict(scopes[0], version="stale")), (409,))
    assert json.loads(body)["error"]["code"] == "stale_cursor"
    status, _, body, bounded_us = read(connect, with_query(summaries, fen=START), (408, 422))
    bounded_error = json.loads(body)["error"]["code"]
    assert bounded_error == {408: "search_timeout", 422: "search_work_limit"}[status]
    recovery = get(connect, with_query(summaries, **position, **scope))
    assert recovery == summary
    return {"family_exact_games": family["total_games"], "all_eco_games": universe["total_games"],
            "unrestricted_games": all_games["total_games"], "position_summary_games": summary["total_games"],
            "decisive_explorer_games": decisive["total_games"], "broad_position_status": status,
            "broad_position_code": bounded_error, "broad_position_us": bounded_us}


def focused(connect, collection, repetitions):
    games = f"/v1/collections/{collection}/games"
    summaries = f"{games}/summary"
    filtered = "/v1/explorer/position/filtered"
    seed = get(connect, with_query(games, eco="B90", limit=1))["games"][0]
    paths = {
        "summary_selective": with_query(summaries, player=seed["white"], eco="B90"),
        "summary_broad": summaries,
    }
    for n in (1, 10, 20, 40, 80, 100, 500):
        codes = ["B90"] if n == 1 else ECO[200 - n:200] if n < 500 else ECO
        eco = ",".join(codes)
        paths[f"eco_{n}_selective"] = with_query(games, eco_any=eco, player=seed["white"],
                                                limit=5, sort="date_desc", exact_count="true")
        paths[f"eco_{n}_broad"] = with_query(games, eco_any=eco, limit=5, sort="date_desc", exact_count="true")
    for n in (80, 500):
        codes = FAMILY if n == 80 else ECO
        paths[f"eco_{n}_ordinal"] = with_query(games, eco_any=",".join(codes), limit=5, exact_count="true")
    for label, position in (
        ("start", {"fen": START}),
        ("after_e4", {"moves": "e4"}),
        ("common", {"moves": POSITION}),
        ("mid", {"moves": ",".join(LONG_LINE[:8])}),
        ("rare", {"moves": ",".join(LONG_LINE[:20])}),
    ):
        paths[f"result_any_{label}"] = with_query(filtered, collection=collection, **position, result_any="1-0,0-1")
    timings = measure(connect, paths, repetitions, 1)
    for name, path in paths.items():
        status, _, body, _ = read(connect, path, (200, 400, 408, 422))
        results = timings["cases"][name]
        results.update(path=path, probe_status=status, raw_body_sha256=hashlib.sha256(body).hexdigest())
        if status == 200 and "total_games" in json.loads(body):
            results["total_games"] = json.loads(body)["total_games"]
    return timings


def mixed(connect, rounds):
    """Run both collections and the three admission lanes concurrently."""
    paths = {}
    for collection in COLLECTIONS:
        root = f"/v1/collections/{collection}"
        sample = get(connect, with_query(f"{root}/games", eco="B90", limit=1))["games"][0]
        paths[collection] = {
            "legacy_pgn": f"{root}/games/{sample['id']}",
            "legacy_position": with_query("/v1/explorer/position", collection=collection, moves=POSITION),
            "discovery": with_query(f"{root}/players", mode="approximate", query=sample["white"]),
            "scalar": with_query(f"{root}/games", eco="B90", limit=5),
            "summary_selective": with_query(f"{root}/games/summary", player=sample["white"]),
            "summary_broad": f"{root}/games/summary",
            "explorer": with_query("/v1/explorer/position/filtered", collection=collection,
                                   moves=POSITION, result_any="1-0,0-1"),
        }
    workloads = [
        (c, names) for c in COLLECTIONS
        for names in (
            ("legacy_pgn", "legacy_position", "discovery", "scalar"),
            ("summary_selective", "explorer"),
            ("summary_broad",),
        )
    ]
    start_barrier = threading.Barrier(len(workloads))
    def worker(workload):
        collection, names = workload
        rows = []
        with connect() as client:
            start_barrier.wait(timeout=10)
            for _ in range(rounds):
                for name in names:
                    status, _, body, elapsed = request(client, paths[collection][name])
                    if status != 200:
                        assert status in (408, 422, 429), (collection, name, status)
                        code = {408: "search_timeout", 422: "search_work_limit", 429: "search_busy"}[status]
                        assert json.loads(body)["error"]["code"] == code
                    rows.append((f"{collection}/{name}", status, elapsed))
        return rows
    start = time.monotonic()
    with ThreadPoolExecutor(max_workers=len(workloads)) as executor:
        rows = [row for group in executor.map(worker, workloads) for row in group]
    elapsed = time.monotonic() - start
    groups = {}
    for label in sorted({label for label, _, _ in rows}):
        samples = [(status, us) for name, status, us in rows if label == name]
        groups[label] = {"statuses": Counter(str(status) for status, _ in samples),
                         **compute_percentiles([us for status, us in samples if status == 200])}
        if "/legacy" in label:
            assert all(status == 200 for status, _ in samples)
        if label.endswith(("/discovery", "/scalar")):
            assert any(status == 200 for status, _ in samples)
    return {"requests": len(rows), "seconds": elapsed, "throughput": len(rows) / elapsed, "groups": groups}


def cancellation(connect, target):
    broad = "/v1/collections/masters-otb/games/summary"
    selective = with_query(broad, eco="B99", result="0-1", from_year=2024)
    # Wait for the existing admission timeout to establish that the broad request
    # is holding the aggregate slot before disconnecting its HTTP/1.1 client.
    with socket.create_connection((target.hostname, target.port), timeout=5) as cancelled:
        cancelled.sendall(f"GET {broad} HTTP/1.1\r\nHost: {target.netloc}\r\n\r\n".encode())
        time.sleep(0.04)
        status, _, body, held_us = read(connect, selective, (429,))
        assert json.loads(body)["error"]["code"] == "search_busy"
        cancelled.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    start = time.monotonic()
    status, _, body, latency = read(connect, selective, (200,))
    assert "total_games" in json.loads(body)
    return {"busy_after_start_us": held_us, "recovery_status": status, "recovery_us": latency,
            "elapsed_after_disconnect_seconds": time.monotonic() - start}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--mode", choices=("baseline", "candidate", "rollback", "focused", "mixed"), required=True)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--collection", choices=COLLECTIONS)
    parser.add_argument("--repetitions", default=5, type=int)
    args = parser.parse_args()
    target = urlsplit(args.url)
    if target.scheme != "http" or not target.hostname:
        parser.error("--url must be an HTTP origin")
    if args.mode == "focused" and not args.collection:
        parser.error("--mode focused requires --collection")
    if args.mode == "rollback" and not args.baseline:
        parser.error("--mode rollback requires --baseline")
    if args.repetitions < 1:
        parser.error("--repetitions must be positive")

    def connect():
        return ClosingConnection(target.hostname, target.port, timeout=5)

    if args.mode == "mixed":
        result = dict(traffic=mixed(connect, args.repetitions), cancellation=cancellation(connect, target))
    elif args.mode == "focused":
        result = focused(connect, args.collection, args.repetitions)
    else:
        snapshots = get(connect, "/v1/collections")["collections"]
        assert {row["collection"] for row in snapshots} == set(COLLECTIONS)
        assert set(get(connect, "/ready")["collections_loaded"]) == set(COLLECTIONS)
        baseline = json.loads(args.baseline.read_text()) if args.baseline else {}
        result = {"health": get(connect, "/health"), "collections": {}}
        for row in snapshots:
            collection = row["collection"]
            version = row["dataset_version"]
            previous = baseline.get("collections", {}).get(collection, {}).get("scalar", {})
            scalar = scalar_contract(connect, collection, version, previous.get("cursor"))
            if previous:
                assert scalar == previous, (collection, scalar, previous)
            enabled = {cap: row["capabilities"].get(cap, False) for cap in CAPABILITIES}
            if args.mode == "candidate":
                assert all(enabled.values()), (collection, enabled)
                extra = smoke(connect, collection, version)
            else:
                assert not any(enabled.values()), (collection, enabled)
                path = f"/v1/collections/{collection}/games/summary"
                status, _, _, _ = read(connect, path, (400, 404, 405))
                extra = {"unavailable_v030_summary_status": status}
            result["collections"][collection] = {"scalar": scalar, "new_capabilities": enabled,
                                                  "total_games": row["total_games"], "checks": extra}
    args.output.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")


if __name__ == "__main__":
    main()
