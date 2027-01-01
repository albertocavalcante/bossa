#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

for platform in darwin-arm64 darwin-amd64 linux-aarch64 linux-amd64; do
	archive="bossa-${platform}.tar.gz"
	printf '%s\n' "$platform" >"$work/$archive"
	(cd "$work" && sha256sum "$archive" >"$archive.sha256")
done

bash "$script_dir/check-nightly-assets.sh" "$work"
rm "$work/bossa-darwin-amd64.tar.gz"
if bash "$script_dir/check-nightly-assets.sh" "$work"; then
	echo 'Missing archive accepted' >&2
	exit 1
fi
printf '%s\n' darwin-amd64 >"$work/bossa-darwin-amd64.tar.gz"
rm "$work/bossa-darwin-arm64.tar.gz.sha256"
if bash "$script_dir/check-nightly-assets.sh" "$work"; then
	echo 'Missing checksum accepted' >&2
	exit 1
fi
(cd "$work" && sha256sum bossa-darwin-arm64.tar.gz >bossa-darwin-arm64.tar.gz.sha256)
printf '%s\n' bad >"$work/bossa-linux-aarch64.tar.gz.sha256"
if bash "$script_dir/check-nightly-assets.sh" "$work"; then
	echo 'Invalid checksum accepted' >&2
	exit 1
fi
(cd "$work" && sha256sum bossa-linux-aarch64.tar.gz >bossa-linux-aarch64.tar.gz.sha256)
printf '%s\n' corrupted >>"$work/bossa-linux-amd64.tar.gz"
if bash "$script_dir/check-nightly-assets.sh" "$work"; then
	echo 'Corrupted archive accepted' >&2
	exit 1
fi
printf '%s\n' 'Valid assets accepted; missing and corrupt files rejected'
