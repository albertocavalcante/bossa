#!/usr/bin/env bash
set -euo pipefail

cd "$1"
for platform in darwin-arm64 darwin-amd64 linux-aarch64 linux-amd64; do
	archive="bossa-${platform}.tar.gz"
	if [[ ! -f "$archive" || ! -f "$archive.sha256" ]]; then
		echo "Missing archive or checksum: $archive" >&2
		exit 1
	fi
	expected=$(sha256sum "$archive")
	actual=$(cat "$archive.sha256")
	if [[ "$actual" != "$expected" ]]; then
		echo "Checksum mismatch: $archive" >&2
		exit 1
	fi
done
