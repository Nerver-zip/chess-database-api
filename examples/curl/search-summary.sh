#!/usr/bin/env bash
# Explore an ECO family and summarize the same filtered population.
set -euo pipefail

api=${1:-http://127.0.0.1:8080}
collection=${2:-elite-online}
games="$api/v1/collections/$collection/games"
eco=${ECO_CODES:-B90,B91,B92}
line=${OPENING_MOVES:-e4,c5,Nf3}

curl --silent --show-error --fail-with-body "$api/v1/collections"
printf '\n'
curl --silent --show-error --fail-with-body --get "$games" \
  --data-urlencode "eco_any=$eco" --data-urlencode "moves=$line" \
  --data-urlencode 'limit=5' --data-urlencode 'exact_count=true'
printf '\n'
curl --silent --show-error --fail-with-body --get "$games/summary" \
  --data-urlencode "eco_any=$eco" --data-urlencode "moves=$line"
printf '\n'
