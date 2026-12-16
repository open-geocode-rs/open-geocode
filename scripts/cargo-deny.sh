#!/usr/bin/env bash
set -euo pipefail

version=0.20.2
package="cargo-deny-$version-x86_64-unknown-linux-musl"
digest=9f12ed4c49936e09b48bf862b595cde2fe64fcbd9d74dfacac6131ca824c8d5f
tools=$(mktemp -d)
gh release download "$version" --repo EmbarkStudios/cargo-deny \
  --pattern "$package.tar.gz" --output "$tools/archive.tar.gz"
unset GH_TOKEN
echo "$digest  $tools/archive.tar.gz" | sha256sum --check
tar -xzf "$tools/archive.tar.gz" -C "$tools" "$package/cargo-deny"
"$tools/$package/cargo-deny" --all-features check "$@"
