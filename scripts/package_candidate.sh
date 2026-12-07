#!/usr/bin/env bash
# Build an unofficial Linux AMD64 candidate from an exact Git revision.
set -euo pipefail

if [[ $# -ne 2 ]]; then
    echo "Usage: $0 FULL_SOURCE_SHA NEW_OUTPUT_DIRECTORY" >&2
    exit 2
fi

cd "$(git rev-parse --show-toplevel)"
revision=$(git rev-parse --verify "$1^{commit}")
if [[ $revision != "$1" ]]; then
    echo "Pass the full source commit SHA." >&2
    exit 2
fi

output=$(realpath -m "$2")
mkdir "$output"
staging=$(mktemp -d)
container=
cleanup() {
    if [[ -n $container ]]; then
        docker rm "$container" >/dev/null
    fi
    rm -r "$staging"
}
trap cleanup EXIT

git archive "$revision" Cargo.toml Cargo.lock Dockerfile .dockerignore crates \
    LICENSE-MIT LICENSE-APACHE releases/v0.3.0-NOTES.md | tar -xf - -C "$staging"
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' "$staging/Cargo.toml")
builder=$(awk '/^FROM .* AS builder$/ {print $2}' "$staging/Dockerfile")
short=${revision:0:12}
stem="chess-database-api-v$version-candidate-$short-linux-amd64"
tag="chess-database-api:v$version-candidate-$short"
cli="chess-database-v$version-candidate-$short-linux-amd64"
image="$stem.docker.tar.gz"
manifest="$stem.manifest.json"

docker build --platform linux/amd64 --label "org.opencontainers.image.revision=$revision" \
    --tag "$tag" "$staging"
container=$(docker create --platform linux/amd64 "$tag")
docker cp "$container:/usr/local/bin/chess-database" "$output/$cli"
chmod 0755 "$output/$cli"
for file in LICENSE-MIT LICENSE-APACHE; do
    cp "$staging/$file" "$output/"
done
cp "$staging/releases/v0.3.0-NOTES.md" "$output/$stem-NOTES.md"
docker image save "$tag" | gzip -n > "$output/$image"
image_id=$(docker image inspect --format '{{.Id}}' "$tag")
toolchain=$(docker run --rm --platform linux/amd64 "$builder" rustc -Vv)

python3 - "$output" "$revision" "$version" "$cli" "$image" "$manifest" "$stem-NOTES.md" "$tag" "$image_id" "$builder" "$toolchain" <<'PY'
import hashlib
import json
from pathlib import Path
import sys

out, revision, version, cli, image, manifest, notes, tag, image_id, builder, toolchain = sys.argv[1:]
output = Path(out)

def artifact(name):
    path = output / name
    with path.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    return {"name": name, "sha256": digest, "size_bytes": path.stat().st_size}

metadata = {
    "schema_version": 1,
    "distribution": "unofficial_release_candidate",
    "software_version": version,
    "source_revision": revision,
    "rust_toolchain": toolchain.splitlines(),
    "builder_image": builder,
    "platform": "linux/amd64",
    "cli": {
        **artifact(cli),
        "platform_requirements": "Linux x86-64 and the Debian Bookworm-compatible dynamic runtime",
    },
    "docker_image": {
        **artifact(image),
        "archive_format": "gzip-compressed docker image save",
        "image_id": image_id,
        "loaded_image": tag,
        "platform_requirements": "Linux AMD64 Docker Engine. Compose v2.24.4+ for the named-volume override.",
    },
    "license": "MIT OR Apache-2.0",
    "licenses": [artifact(name) for name in ("LICENSE-MIT", "LICENSE-APACHE")],
    "release_notes": artifact(notes),
    "compatibility": {
        "canonical_datasets": ["dataset-masters-otb-r3", "dataset-elite-online-r1"],
        "search_companions": ["search-masters-otb-r3-d40-v1", "search-elite-online-r1-d30-v1"],
        "search_index_format_version": 1,
        "catalog_schema_version": 1,
        "masters_discovery_default": "disabled",
        "http_namespace": "/v1/",
    },
}
(output / manifest).write_text(json.dumps(metadata, indent=2, sort_keys=True) + "\n")
names = (cli, image, notes, "LICENSE-MIT", "LICENSE-APACHE", manifest)
(output / "SHA256SUMS").write_text("".join(f"{artifact(name)['sha256']}  {name}\n" for name in names))
PY
(cd "$output" && sha256sum -c SHA256SUMS)
