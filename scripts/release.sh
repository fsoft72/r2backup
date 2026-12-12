#!/usr/bin/env bash
# Releases a new version: updates Cargo.toml, commits, tags and pushes.
# The pushed tag starts the release workflow on GitHub.
#
# usage: ./scripts/release.sh X.Y.Z

set -euo pipefail

readonly BRANCH="master"
readonly REMOTE="origin"
readonly VERSION_FORMAT='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'

# Prints an error and stops.
die() {
	echo "release: $*" >&2
	exit 1
}

# Prints the version of the [package] section of Cargo.toml.
current_version() {
	awk -F'"' '/^\[/ { package = ($0 == "[package]") }
		package && /^version[ \t]*=/ { print $2; exit }' Cargo.toml
}

# Rewrites the version of the [package] section of Cargo.toml.
set_version() {
	local tmp
	tmp="$(mktemp)"
	awk -v version="$1" '/^\[/ { package = ($0 == "[package]") }
		package && /^version[ \t]*=/ { $0 = "version = \"" version "\"" }
		{ print }' Cargo.toml >"$tmp"
	cat "$tmp" >Cargo.toml
	rm "$tmp"
}

# Puts the version files back when the release stops before the commit.
restore_files() {
	git checkout -q -- Cargo.toml Cargo.lock
}

[ $# -eq 1 ] || die "usage: $0 X.Y.Z"
readonly VERSION="$1"
[[ $VERSION =~ $VERSION_FORMAT ]] || die "version must look like 1.2.3, got '$VERSION'"

cd "$(dirname "$0")/.."

[ "$(git branch --show-current)" = "$BRANCH" ] || die "releases are made from $BRANCH"
[ -z "$(git status --porcelain)" ] || die "the working tree has uncommitted changes"

CURRENT="$(current_version)"
readonly CURRENT
[ -n "$CURRENT" ] || die "no version found in Cargo.toml"
[ "$VERSION" != "$CURRENT" ] &&
	[ "$(printf '%s\n%s\n' "$CURRENT" "$VERSION" | sort -V | tail -n 1)" = "$VERSION" ] ||
	die "version $VERSION is not greater than the current $CURRENT"

git fetch -q --tags "$REMOTE" "$BRANCH"
git merge-base --is-ancestor "$REMOTE/$BRANCH" HEAD || die "$BRANCH is behind $REMOTE: pull first"
[ -z "$(git tag --list "$VERSION")" ] || die "tag $VERSION already exists"

trap restore_files EXIT
set_version "$VERSION"
# Only the entry of this crate changes in Cargo.lock.
cargo update --quiet --workspace --offline
cargo test --quiet || die "tests failed, nothing released"

git commit -qm "chore: release $VERSION" Cargo.toml Cargo.lock
trap - EXIT
git tag -a "$VERSION" -m "$VERSION"
git push -q --atomic "$REMOTE" "$BRANCH" "$VERSION" ||
	die "push failed; retry with: git push --atomic $REMOTE $BRANCH $VERSION"

echo "released $VERSION: the workflow on GitHub builds and publishes it"
