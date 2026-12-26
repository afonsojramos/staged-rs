#!/bin/sh
# Publishes the packages in `npm/dist`. `staged-rs` comes last, because it needs the others.
#
# A second attempt skips the packages that are already on npm, but only when they are the same.
# Otherwise `staged-rs` would point to a binary of another build, and nobody could change that.
set -eu

cd "$(dirname "$0")/dist"
archives="$(mktemp -d)"
trap 'rm -rf "$archives"' EXIT

for package in staged-rs-* staged-rs; do
	id="$(jq --raw-output '"\(.name)@\(.version)"' "$package/package.json")"
	archive="$archives/$(npm pack "./$package" --silent --pack-destination "$archives")"
	ours="sha512-$(openssl dgst -sha512 -binary "$archive" | openssl base64 -A)"
	theirs="$(npm view "$id" dist.integrity 2>/dev/null || true)"
	if [ -z "$theirs" ]; then
		npm publish "$archive" --access public
	elif [ "$theirs" = "$ours" ]; then
		echo "$id is already on npm"
	else
		echo "$id is on npm with other content" >&2
		exit 1
	fi
done
