#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
build_root="${1:-$repo_root/.local/drmtap}"
source_dir="$build_root/source"
revision=12600215d37ae66417a8dcef1e56c01ccf2933ac

mkdir -p "$source_dir"
if [[ ! -d "$source_dir/.git" ]]; then
  git -C "$source_dir" init --quiet
fi
if ! git -C "$source_dir" cat-file -e "$revision^{commit}" 2>/dev/null; then
  git -C "$source_dir" fetch --depth=1 --no-tags https://github.com/rustdesk-org/libdrmtap "$revision"
fi
git -C "$source_dir" checkout --detach --quiet "$revision"

if command -v meson >/dev/null; then
  meson_cmd=(meson)
else
  meson_cmd=(uvx --from meson==1.10.1 meson)
fi
if [[ ! -f "$build_root/build/build.ninja" ]]; then
  # lld rejects the upstream version-script probe because its test program
  # does not define the exported symbols. GNU ld accepts the probe.
  if [[ -z "${CC_LD:-}" ]] && command -v ld.bfd >/dev/null; then
    export CC_LD=bfd
  fi
  "${meson_cmd[@]}" setup "$build_root/build" "$source_dir" --buildtype=release -Dhelper=disabled
fi
"${meson_cmd[@]}" compile -C "$build_root/build"
