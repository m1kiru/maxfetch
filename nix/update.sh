#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

asset=$(gh release view --repo m1kiru/maxfetch --json tagName,assets --jq '
  .tagName as $tag | .assets[]
  | select(.name == "maxfetch-\($tag)-x86_64-unknown-linux-gnu.tar.gz" and .state == "uploaded")
  | [$tag, .digest] | @tsv')
read -r tag digest <<< "$asset"
if [[ ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ || ! $digest =~ ^sha256:[0-9a-f]{64}$ ]]; then
  echo 'Не найден стабильный релиз для Linux x86_64 с SHA-256' >&2
  exit 1
fi
hash=$(nix hash convert --hash-algo sha256 --to sri "${digest#sha256:}")
printf '{\n  "version": "%s",\n  "hash": "%s"\n}\n' "${tag#v}" "$hash" > release.json
