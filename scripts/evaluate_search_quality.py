#!/usr/bin/env python3
"""Select and evaluate a pinned sample of production player and event suggestions."""

import argparse
from collections import defaultdict
from contextlib import closing
from http.client import HTTPConnection
import json
from pathlib import Path
import random
import sqlite3
import time
import unicodedata
from urllib.parse import urlencode, urlsplit

SEED = 306022
KINDS = ("players", "events")
EDITS = ("insertion", "deletion", "substitution", "transpose", "first_character", "final_character")
MANUAL = {
    "masters-otb": {
        "players": [
            ("Bacrot, Étienne", "Bacrot, Etienne", {}),
            ("Domínguez Pérez, Leinier", "Dominguez Perez, Leinier", {}),
            ("Van Wely, Loek", " Ｖan   Wely Loek ", {}),
            ("Van Wely, Loek", "Zan Wely", {}),
        ],
        "events": [
            ("PRO League Group Stage", "PRO Leauge Group Stage", {}),
            ("PRO League Group Stage", "PRO Leauge Group Stage", {"scope_year": True}),
            ("IX. Árpád Csaba Memorial | Blitz", "IX. Arpad Csaba Memorial | Blitz", {}),
            ("World Blitz 2019", "Xorld Blitz 2019", {}),
        ],
    },
    "elite-online": {
        "players": [
            ("AntoineBriet", "ＡntoineBriet", {}),
            ("Tomek_ol", "Tomek_ollo", {}),
            ("Davigator", "avigator", {}),
        ],
        "events": [
            ("Rated Blitz game", "Rated Bil tz game", {}),
            ("Rated Blitz game", "Xated Blitz game", {"scope_year": True}),
            ("Rated Blitz tournament https://lichess.org/tournament/winter15",
             "Rated Blitz tournament https://lichess.org/tournament/witner15", {}),
        ],
    },
}


def typo(name, edit, rng):
    positions = [index for index, c in enumerate(name) if c.isascii() and c.isalpha()]
    if edit == "first_character":
        position = 0
    elif edit == "final_character":
        position = len(name) - 1
    elif edit == "transpose":
        candidates = [i for i in positions if i + 1 in positions and name[i].lower() != name[i+1].lower()]
        position = rng.choice(candidates)
        return name[:position] + name[position + 1] + name[position] + name[position + 2:]
    else:
        position = rng.choice(positions)
    if edit == "insertion":
        return name[:position] + "z" + name[position:]
    if edit == "deletion":
        return name[:position] + name[position + 1:]
    replacement = "z" if name[position].lower() != "z" else "x"
    return name[:position] + replacement + name[position + 1:]


def select_cases(root, collection, minimum_unambiguous=0):
    rng = random.Random(SEED)
    supplemental_rng = random.Random(SEED + 1)
    snapshot = (root / "current").resolve(strict=True)
    metadata = snapshot / "search/metadata.sqlite"
    cases = []
    with closing(sqlite3.connect(f"{metadata.as_uri()}?immutable=1", uri=True)) as connection:
        for kind in KINDS:
            id_column = "player_id" if kind == "players" else "event_id"
            year_column = "NULL" if kind == "players" else "year"
            columns = f"{id_column}, display_name, {year_column}"
            order = f"game_count DESC, {id_column}"
            rows = connection.execute(
                f"SELECT {columns} FROM {kind} ORDER BY {order} LIMIT ?",
                (1024 if minimum_unambiguous else 256,),
            ).fetchall()

            def case(row, label, query, scope_year=False):
                identity, name, year = row
                # NFKC, case and whitespace normalization match the persisted name keys.
                key = " ".join(unicodedata.normalize("NFKC", name).lower().split())
                filters = {"year": year} if scope_year and year is not None else {}
                if kind == "players":
                    same = connection.execute(
                        "SELECT DISTINCT player_id FROM player_names WHERE normalized_name = ? ORDER BY player_id",
                        (key,),
                    ).fetchall()
                elif filters:
                    same = connection.execute(
                        "SELECT event_id FROM events WHERE normalized_name = ? AND year = ? ORDER BY event_id",
                        (key, year),
                    ).fetchall()
                else:
                    same = connection.execute(
                        "SELECT event_id FROM events WHERE normalized_name = ? ORDER BY event_id", (key,)
                    ).fetchall()
                alternative_count = sum(other != identity for other, in same)
                return {
                    "kind": kind, "case": label, "query": query, "name": name,
                    "identity": str(identity), "scope": filters, "same_name_alternatives": alternative_count,
                    "stratum": "ambiguous" if alternative_count else "unambiguous",
                }

            def eligible(row):
                name = row[1]
                return 5 <= len(name) <= 110 and any(
                    a.isascii() and b.isascii() and a.isalpha() and b.isalpha() and a.lower() != b.lower()
                    for a, b in zip(name, name[1:]))

            sampled = rng.sample([row for row in rows[:256] if eligible(row)], 18)
            start = len(cases)
            for index, row in enumerate(sampled):
                edit = EDITS[index % len(EDITS)]
                cases.append(case(row, edit, typo(row[1], edit, rng)))
            for name, query, options in MANUAL[collection][kind]:
                row = connection.execute(
                    f"SELECT {columns} FROM {kind} WHERE display_name = ? ORDER BY {order} LIMIT 1",
                    (name,),
                ).fetchone()
                if row is None:
                    raise RuntimeError(f"Manual case missing from {snapshot.name}: {name}")
                cases.append(case(row, "manual", query, **options))
            unambiguous = sum(row["stratum"] == "unambiguous" for row in cases[start:])
            sampled_ids = {row["identity"] for row in cases[start:]}
            added = 0
            for row in filter(eligible, rows):
                if unambiguous >= minimum_unambiguous:
                    break
                if str(row[0]) in sampled_ids:
                    continue
                edit = EDITS[added % len(EDITS)]
                extra = case(row, edit, typo(row[1], edit, supplemental_rng))
                if extra["stratum"] == "unambiguous":
                    cases.append(dict(extra, supplemental=True))
                    unambiguous += 1
                    added += 1
            for query in ("qzvxjkbpfgwmtuhncyd", "🜨🜩🜪🜫🜬🜭"):
                cases.append({"kind": kind, "case": "negative_control", "query": query, "stratum": "no_match"})
    return {"collection": collection, "snapshot": snapshot.name, "seed": SEED,
            "minimum_unambiguous": minimum_unambiguous, "cases": cases}


def percentiles(values):
    ordered = sorted(values)
    return {f"p{p}_us": ordered[(len(ordered) * p + 99) // 100 - 1] for p in (50, 95, 99)}


def evaluate(sample, url, repetitions):
    target = urlsplit(url)
    collection = sample["collection"]
    version = sample["snapshot"]
    counts = defaultdict(list)
    results = []
    with closing(HTTPConnection(target.hostname, target.port, timeout=5)) as connection:
        for case in sample["cases"]:
            kind = case["kind"]
            query = urlencode(dict(mode="approximate", query=case["query"], limit=10, **case.get("scope", {})))
            path = f"/v1/collections/{collection}/{kind}?{query}"
            rows = []
            # The first response warms the exact same path. Keep its latency separately.
            for _ in range(repetitions + 1):
                start = time.perf_counter_ns()
                connection.request("GET", path)
                response = connection.getresponse()
                payload = json.loads(response.read())
                elapsed = (time.perf_counter_ns() - start) // 1000
                if response.status != 200:
                    raise RuntimeError(f"{response.status}: {path} {payload}")
                if payload["dataset_version"] != version:
                    raise RuntimeError("Benchmark sample and served snapshot differ")
                returned = [str(row["id"]) for row in payload[kind]]
                rows.append((returned, payload["candidate_truncated"], elapsed))
            returned, truncated, cold = rows[0]
            if any(ranks != returned or limit != truncated for ranks, limit, _ in rows):
                raise RuntimeError(f"Unstable suggestion response: {path}")
            rank = (returned.index(case["identity"]) + 1) if case.get("identity") in returned else None
            result = dict(case, rank=rank, returned=returned, candidate_truncated=truncated,
                          first_us=cold, warm_us=[elapsed for _, _, elapsed in rows[1:]])
            counts[f"{kind}/{case['stratum']}"].append(result)
            results.append(result)
    metrics = {}
    for group, rows in counts.items():
        detail = {"cases": len(rows), "truncated": sum(row["candidate_truncated"] for row in rows),
                  **percentiles([elapsed for row in rows for elapsed in row["warm_us"]])}
        if group.endswith("/no_match"):
            detail["empty"] = sum(not row["returned"] for row in rows)
        else:
            for n in (1, 5, 10):
                detail[f"top_{n}"] = sum(row["rank"] is not None and row["rank"] <= n for row in rows)
            detail["missing"] = sum(row["rank"] is None for row in rows)
        metrics[group] = detail
    return dict(sample, cases=results, warm_repetitions=repetitions, groups=metrics)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--dataset", type=Path)
    source.add_argument("--sample", type=Path)
    parser.add_argument("--collection", choices=tuple(MANUAL))
    parser.add_argument("--url")
    parser.add_argument("--repetitions", default=5, type=int)
    parser.add_argument("--minimum-unambiguous", default=0, type=int)
    args = parser.parse_args()
    if args.repetitions < 1 or args.minimum_unambiguous < 0 or bool(args.dataset) != bool(args.collection):
        parser.error("Use --dataset with --collection and a positive repetition count")
    if args.url and (urlsplit(args.url).scheme != "http" or not urlsplit(args.url).hostname):
        parser.error("--url must be an HTTP origin")
    sample = (select_cases(args.dataset, args.collection, args.minimum_unambiguous)
              if args.dataset else json.loads(args.sample.read_text()))
    result = evaluate(sample, args.url, args.repetitions) if args.url else sample
    args.output.write_text(json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True) + "\n")


if __name__ == "__main__":
    main()
