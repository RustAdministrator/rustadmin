#!/usr/bin/env bash
set -euo pipefail

TEST_REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "${TEST_REPO_DIR}/flutter/ios_flutter_common.sh"

test_dir="$(mktemp -d "${TMPDIR:-/tmp}/rustadmin-ios-bridge.XXXXXX")"
test_dir="$(cd "${test_dir}" && pwd)"
trap 'rm -rf "${test_dir}"' EXIT
REPO_DIR="${test_dir}"
SCRIPT_DIR="${test_dir}/flutter"
mkdir -p "${SCRIPT_DIR}/lib" "${SCRIPT_DIR}/ios/Runner"

calls=0
codegen_status=0
build_runner_status=0
write_freezed=1
dart_calls="${test_dir}/dart.calls"
: >"${dart_calls}"
mock_codegen() {
  [[ "$#" == 9 ]] || exit 1
  [[ "$1" == --rust-input && "$2" == "${REPO_DIR}/src/flutter_ffi.rs" ]] || exit 1
  [[ "$3" == --dart-output && "$4" == "${SCRIPT_DIR}/lib/generated_bridge.dart" ]] || exit 1
  [[ "$5" == --c-output && "$6" == "${SCRIPT_DIR}/ios/Runner/bridge_generated.h" ]] || exit 1
  [[ "$7" == --class-name && "$8" == Rustadmin ]] || exit 1
  [[ "$9" == --no-build-runner ]] || exit 1
  calls=$((calls + 1))
  if [[ "${codegen_status}" != 0 ]]; then
    return "${codegen_status}"
  fi
  printf '%s\n' generated >"${SCRIPT_DIR}/lib/generated_bridge.dart"
  printf '%s\n' generated >"${SCRIPT_DIR}/ios/Runner/bridge_generated.h"
}
find_frb_codegen() { printf '%s\n' mock_codegen; }

dart() {
  [[ "$PWD" == "${SCRIPT_DIR}" ]] || return 1
  if [[ "$*" == 'run build_runner build --delete-conflicting-outputs --build-filter=lib/generated_bridge.freezed.dart' ]]; then
    printf '%s\n' run >>"${dart_calls}"
    if [[ "${build_runner_status}" != 0 ]]; then
      return "${build_runner_status}"
    fi
    if [[ "${write_freezed}" == 1 ]]; then
      printf '%s\n' generated >"${SCRIPT_DIR}/lib/generated_bridge.freezed.dart"
    else
      : >"${SCRIPT_DIR}/lib/generated_bridge.freezed.dart"
    fi
    return 0
  fi
  if [[ "$*" == 'format --line-length 80 lib/generated_bridge.freezed.dart' ]]; then
    printf '%s\n' format >>"${dart_calls}"
    return 0
  fi
  return 1
}

# Fresh checkout and an existing (possibly stale or partial) header both generate.
generate_ios_bridge
[[ "${calls}" == 1 && "$(<"${dart_calls}")" == $'run\nformat' ]]
[[ -s "${SCRIPT_DIR}/lib/generated_bridge.freezed.dart" ]]
touch "${SCRIPT_DIR}/ios/Runner/bridge_generated.h"
generate_ios_bridge
[[ "${calls}" == 2 && "$(<"${dart_calls}")" == $'run\nformat\nrun\nformat' ]]

# A failed generator must never let the packaging wrapper compile stale outputs.
codegen_status=17
status=0
: >"${dart_calls}"
generate_ios_bridge || status=$?
[[ "${status}" == 17 && "${calls}" == 3 && ! -s "${dart_calls}" ]]

resolve_flutter_tools() { FLUTTER_BIN=mock_flutter; }
configure_ios_pub_cache() { :; }
apply_flutter_patch_if_requested() { :; }
mock_flutter() { [[ "$PWD" == "${SCRIPT_DIR}" && "$*" == 'pub get' ]]; }
if prepare_ios_flutter_build unused; then
  echo 'error: preparation ignored a codegen failure' >&2
  exit 1
fi
[[ "${calls}" == 4 ]]
codegen_status=0
prepare_ios_flutter_build unused
[[ "${calls}" == 5 && "$(<"${dart_calls}")" == $'run\nformat' ]]

# A failed Freezed pass must stop before formatting and preserve its status.
build_runner_status=23
status=0
: >"${dart_calls}"
generate_ios_bridge || status=$?
[[ "${status}" == 23 && "$(<"${dart_calls}")" == run ]]
build_runner_status=0

# A successful runner that leaves an empty file is still a generation failure.
write_freezed=0
status=0
: >"${dart_calls}"
generate_ios_bridge || status=$?
[[ "${status}" == 1 && "$(<"${dart_calls}")" == run ]]
write_freezed=1

mock_flutter() { return 1; }
if prepare_ios_flutter_build unused; then
  echo 'error: preparation ignored a pub get failure' >&2
  exit 1
fi
[[ "${calls}" == 7 ]]

find_frb_codegen() { return 1; }
if generate_ios_bridge; then
  echo 'error: an existing header bypassed the missing generator check' >&2
  exit 1
fi
echo 'iOS bridge generation checks passed.'
