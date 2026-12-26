#!/bin/sh
# Publishes the packages in `npm/dist`. `staged-rs` comes last, because it needs the others.
#
# A second attempt skips the packages that are already on npm, but only when they are the same.
# Otherwise `staged-rs` would point to a binary of another build, and nobody could change that.
set -eu

cd "$(dirname "$0")/dist"
archives="$(mktemp -d)"
trap 'rm -rf "$archives"' EXIT

version_of() {
	jq --raw-output '"\(.name)@\(.version)"' "$1/package.json"
}

# Prints nothing when npm does not show this version.
integrity_of() {
	npm view "$1" dist.integrity 2>/dev/null || true
}

publish() {
	id="$(version_of "$1")"
	archive="$archives/$(npm pack "./$1" --silent --pack-destination "$archives")"
	ours="sha512-$(openssl dgst -sha512 -binary "$archive" | openssl base64 -A)"
	theirs="$(integrity_of "$id")"
	if [ -z "$theirs" ]; then
		npm publish "$archive" --access public
	elif [ "$theirs" = "$ours" ]; then
		echo "$id is already on npm"
	else
		echo "$id is on npm with other content" >&2
		exit 1
	fi
}

for package in staged-rs-*; do
	publish "$package"
done

# npm shows a new version only after some minutes. Before that, `staged-rs` would install without its
# binary and without an error, and a lock file could leave the binary out for good.
attempts=120
for package in staged-rs-*; do
	id="$(version_of "$package")"
	while [ -z "$(integrity_of "$id")" ]; do
		attempts=$((attempts - 1))
		if [ "$attempts" = 0 ]; then
			echo "npm still does not show $id. Run this job again later to publish staged-rs." >&2
			exit 1
		fi
		sleep 10
	done
	echo "npm shows $id"
done

publish staged-rs
