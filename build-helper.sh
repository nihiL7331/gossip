#!/bin/sh
set -eu

repo_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
output=${1:-"$repo_dir/target/debug/tuimeta-helper"}
mkdir -p -- "$(dirname -- "$output")"
output_dir=$(CDPATH= cd -- "$(dirname -- "$output")" && pwd)
output="$output_dir/$(basename -- "$output")"
build_dir=$(mktemp -d "$output_dir/.tuimeta-helper.XXXXXXXX")
trap 'rm -rf -- "$build_dir"' EXIT
trap 'exit 1' HUP INT TERM

git init -q "$build_dir/source"
git -C "$build_dir/source" fetch -q --depth=1 https://github.com/erictran308/tuimeta.git \
    3dd64ad9dce43bcd6401eb451c75ed35b2c0b8b7
git -C "$build_dir/source" checkout -q --detach FETCH_HEAD
git -C "$build_dir/source" apply "$repo_dir/patches/messenger-bubble-colors.patch"
git -C "$build_dir/source" apply "$repo_dir/patches/messenger-stickers.patch"
git -C "$build_dir/source" apply "$repo_dir/patches/messenger-nicknames.patch"
git -C "$build_dir/source" apply "$repo_dir/patches/instagram-nicknames.patch"
git -C "$build_dir/source" apply "$repo_dir/patches/instagram-stories.patch"
git -C "$build_dir/source" apply "$repo_dir/patches/read-receipts.patch"
git -C "$build_dir/source" apply "$repo_dir/patches/message-search.patch"
git -C "$build_dir/source" apply "$repo_dir/patches/messenger-startup-state.patch"

# Meta removed the encrypted device identity lookup used by Tuimeta's original pin.
# Apply the upstream fix to that pin so the rest of the helper keeps its existing APIs.
mautrix_dir="$build_dir/mautrix-meta"
mautrix_base=582f537fa60cc3354cb8c6818592668e9221550f
registration_fix=0896a5760af30731437db78f6a06052015216275
git init -q "$mautrix_dir"
git -C "$mautrix_dir" fetch -q --depth=2 https://github.com/mautrix/meta.git \
    "$mautrix_base" "$registration_fix"
git -C "$mautrix_dir" checkout -q --detach "$mautrix_base"
git -C "$mautrix_dir" diff "$registration_fix^" "$registration_fix" > "$build_dir/registration.patch"
git -C "$mautrix_dir" apply "$build_dir/registration.patch"
git -C "$mautrix_dir" apply "$repo_dir/patches/mautrix-sync-state.patch"

cd "$build_dir/source/helper"
go mod edit -replace "go.mau.fi/mautrix-meta=$mautrix_dir"
CGO_ENABLED=0 go build -mod=readonly -trimpath -o "$build_dir/tuimeta-helper" .
mv -fT -- "$build_dir/tuimeta-helper" "$output"
