---
summary: "Published corpus milestones, Chess Database API delivery and prioritized future work."
read_when: "Reviewing milestone status or deciding which work is still open."
status: current
---

# Project roadmap

| Milestone | Status | Evidence |
| --- | --- | --- |
| Initial research and streaming CGB3 storage | Delivered in PRs #1 and #2 | [Storage architecture](ARCHITECTURE.md) and [historical feasibility report](research/feasibility-report.md) |
| Production CPI v2 and first Opening Explorer HTTP routes | Delivered in PRs #3 and #5 | [Position index ADR](adr/0003-production-cpi-index.md) and [HTTP contract](API_REFERENCE.md) |
| Reproducible builds and Docker serving | Delivered in PR #6 | [Corpus builds](CORPUS_BUILD.md) and [deployment](DOCKER_DEPLOYMENT.md) |
| Masters OTB R3, Gigabase qualification and first naming migration | PRs #7 and #8 merged. R3 published on 2026-11-16. | [Dataset releases](DATASET_RELEASES.md), [licensing decision](LICENSING.md), and [R3 measurements](../benchmarks/gigabase/FINAL_REPORT.md) |
| Elite Online R1 | PR #10 merged. R1 published from seven selected Lichess archive periods. | [Dataset releases](DATASET_RELEASES.md) and [release verification](../benchmarks/elite-online/REBUILD_VERIFICATION_R1.json) |
| Chess Database API and optional search enrichment | [Merged PR #11](https://github.com/Nerver-zip/chess-database-api/pull/11) | [Search API](SEARCH_API.md), [naming migration](NAMING_MIGRATION.md), and [production search evidence](research/search-index-experiments.md) |
| v0.2.0 and D40/D30 search companions | Published from reviewed revision `7caff431` | [Software release](https://github.com/Nerver-zip/chess-database-api/releases/tag/v0.2.0), [Masters companion](https://github.com/Nerver-zip/chess-database-api/releases/tag/search-masters-otb-r3-d40-v1), [Elite companion](https://github.com/Nerver-zip/chess-database-api/releases/tag/search-elite-online-r1-d30-v1) |

PR #11 retains the CPI, CGB3 and stable game contracts. It adds game, player and event discovery, positional search, exact filtered Explorer statistics, and immutable search companions. Masters search exposure remains an operator opt-in under the [current deployment policy](LICENSING.md#6-current-policy-for-the-masters-otb-dataset-and-public-deployment).

## Prioritized future work

The following order reflects the current Evalis integration priorities, not a commitment to implement every proposal immediately. See each issue for its bounded scope and acceptance criteria.

1. **[ #17 — Bounded multi-value OR filters ](https://github.com/Nerver-zip/chess-database-api/issues/17)** — improve game and position research without client-side unions.
2. **[ #18 — Typo-tolerant player/event discovery ](https://github.com/Nerver-zip/chess-database-api/issues/18)** — improve discovery using existing catalogs.
3. **[ #19 — Essential result-set summaries ](https://github.com/Nerver-zip/chess-database-api/issues/19)** — add bounded, on-demand aggregates using the existing search predicate.
4. **[ #16 — Client-owned opening-family filters ](https://github.com/Nerver-zip/chess-database-api/issues/16)** — document/use multi-ECO and position search; opening taxonomy stays in consumers such as Evalis.
5. **[ #26 — Bounded contemporary Elite Online release evaluation ](https://github.com/Nerver-zip/chess-database-api/issues/26)** — consider one replacement release within an explicit storage/build budget, reusing the current pipeline.

### Deferred proposals

- [#20 — Annual historical summaries](https://github.com/Nerver-zip/chess-database-api/issues/20): reconsider after #19 and a concrete historical trend use case.
- [#23 — Representative study candidates](https://github.com/Nerver-zip/chess-database-api/issues/23): reconsider only when a study-recommendation workflow needs server-side candidate selection beyond current search and Collections.

### Explicitly out of current scope

The following proposals were closed as not planned for the current Evalis integration:

- #14 — full-game position search companions; keep standard release profiles bounded (Masters D40, Elite D30).
- #15 — exact move-order search; current transposition-aware position search is the desired default.
- #21 — pawn-structure and material-pattern indexes.
- #22 — engine/tactical evidence projections; analysis and tactical classification belong in Evalis and its dedicated classifier pipeline.
- #24 — complete-search bulk PGN export; bounded selection, on-demand PGN retrieval and existing corpus PGN products are sufficient.
- #25 — recurring/reproducible recent-game release architecture; superseded by the narrower one-time evaluation in #26.

## Architectural guardrails

- Keep canonical games complete and retrievable as PGN, but retain bounded standard position coverage: Masters D40 and Elite D30. Do not deepen standard profiles without explicit evidence and budget approval.
- Reuse CGB3, CPI, SQLite metadata and position postings. Avoid new per-position/per-ply projections, precomputed filter cross-products and external search infrastructure.
- Keep engine evaluation, tactical classification, personalized study and pedagogical recommendations in consumer projects such as Evalis.
- Any new feature must preserve stable IDs, immutable snapshot/version and cursor semantics, collection separation, source attribution, independent capabilities and bounded resource use.
- Measure incremental artifact size, build time/peak disk/RSS, serving memory and representative query latency under mixed traffic before accepting new persistent storage or work paths.

Historical benchmarks remain in their original form. Current product behavior is documented in the [documentation index](README.md).
