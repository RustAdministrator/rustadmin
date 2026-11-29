#!/usr/bin/env bash

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
DEFAULT_FLUTTER_PATCH="${REPO_DIR}/.github/patches/flutter_3.24.4_dropdown_menu_enableFilter.diff"

resolve_flutter_tools() {
  local flutter_bin
  if ! flutter_bin="$(command -v flutter)"; then
    echo "error: Flutter was not found. Put flutter in PATH." >&2
    exit 1
  fi

  FLUTTER_BIN="${flutter_bin}"
  FLUTTER_ROOT="$(cd "$(dirname "$(dirname "${FLUTTER_BIN}")")" && pwd)"
  export FLUTTER_BIN FLUTTER_ROOT
}

configure_ios_pub_cache() {
  local default_cache="$1"
  if [[ -z "${PUB_CACHE:-}" ]]; then
    export PUB_CACHE="${default_cache}"
  fi
  mkdir -p "${PUB_CACHE}"
  echo "Using PUB_CACHE=${PUB_CACHE}"
}

apply_flutter_patch_if_requested() {
  [[ "${APPLY_FLUTTER_PATCH:-0}" == "1" ]] || return 0

  local patch_file="${FLUTTER_DROPDOWN_PATCH:-${DEFAULT_FLUTTER_PATCH}}"
  if [[ ! -f "${patch_file}" ]]; then
    echo "error: Flutter patch not found: ${patch_file}" >&2
    exit 1
  fi

  if git -C "${FLUTTER_ROOT}" apply --check "${patch_file}" >/dev/null 2>&1; then
    git -C "${FLUTTER_ROOT}" apply "${patch_file}"
  else
    echo "warning: Flutter patch was not applied; it may already be applied or incompatible with this Flutter version." >&2
  fi
}

find_frb_codegen() {
  if [[ -n "${FRB_CODEGEN:-}" ]]; then
    [[ -x "${FRB_CODEGEN}" ]] && printf '%s\n' "${FRB_CODEGEN}" && return 0
    echo "error: FRB_CODEGEN is not executable: ${FRB_CODEGEN}" >&2
    return 1
  fi

  if command -v flutter_rust_bridge_codegen >/dev/null 2>&1; then
    command -v flutter_rust_bridge_codegen
    return 0
  fi

  local cargo_home="${CARGO_HOME:-${HOME}/.cargo}"
  local cargo_codegen="${cargo_home}/bin/flutter_rust_bridge_codegen"
  if [[ -x "${cargo_codegen}" ]]; then
    printf '%s\n' "${cargo_codegen}"
    return 0
  fi

  return 1
}

generate_ios_bridge() {
  local bridge_freezed="lib/generated_bridge.freezed.dart"
  local ios_header="${SCRIPT_DIR}/ios/Runner/bridge_generated.h"

  local frb_codegen
  if ! frb_codegen="$(find_frb_codegen)"; then
    echo "error: iOS builds require fresh Rust, Dart, and C bridge bindings." >&2
    echo "       Set FRB_CODEGEN or install flutter_rust_bridge_codegen before packaging." >&2
    return 1
  fi

  # These ignored outputs may exist but disagree after a merge or failed codegen.
  # Regenerate them together before compiling Rust, for both device and simulator.
  echo "Generating iOS Rust, Dart, and C bridge bindings"
  "${frb_codegen}" \
    --rust-input "${REPO_DIR}/src/flutter_ffi.rs" \
    --dart-output "${SCRIPT_DIR}/lib/generated_bridge.dart" \
    --c-output "${ios_header}" \
    --class-name Rustadmin \
    --no-build-runner || return $?

  # Limit Freezed to the bridge because the pinned analyzer can fail when
  # scanning the whole app with newer Dart SDKs.
  echo "Generating Freezed bindings for flutter_rust_bridge"
  (
    cd "${SCRIPT_DIR}" || exit $?
    dart run build_runner build \
      --delete-conflicting-outputs \
      --build-filter="${bridge_freezed}" || exit $?
    if [[ ! -s "${bridge_freezed}" ]]; then
      echo "error: Freezed generation did not create a non-empty '${bridge_freezed}'." >&2
      exit 1
    fi
    dart format --line-length 80 "${bridge_freezed}"
  ) || return $?
}

prepare_ios_flutter_build() {
  resolve_flutter_tools
  configure_ios_pub_cache "$1"
  apply_flutter_patch_if_requested
  (cd "${SCRIPT_DIR}" && "${FLUTTER_BIN}" pub get) || return 1
  generate_ios_bridge || return 1
}
