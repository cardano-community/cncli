#!/usr/bin/env bash
set -Eeuo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/verify-local.sh [--staged | --ci]

Modes:
  --staged   Run repository hygiene, ShellCheck, Actionlint, cargo fmt,
             manifest/git-pin jq checks, cargo deny, cargo check --locked,
             and cargo clippy --locked --release --all-targets (default).
  --ci       Run all --staged checks plus cargo test --locked --release and
             offline loopback-isolated tests.
  -h, --help Show this help message.
EOF
}

mode=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --staged)
      if [[ -n "${mode}" && "${mode}" != "staged" ]]; then
        echo "Cannot combine --staged and --ci" >&2
        exit 2
      fi
      mode="staged"
      shift
      ;;
    --ci)
      if [[ -n "${mode}" && "${mode}" != "ci" ]]; then
        echo "Cannot combine --staged and --ci" >&2
        exit 2
      fi
      mode="ci"
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ -z "${mode}" ]]; then
  mode="staged"
fi

locales="$(locale -a 2>/dev/null || true)"
if grep -qi '^C\.utf-\?8$' <<<"${locales}"; then
  export LC_ALL=C.UTF-8
elif grep -qi '^en_US\.utf-\?8$' <<<"${locales}"; then
  export LC_ALL=en_US.UTF-8
fi

repo_root="$(git rev-parse --show-toplevel)"
cd "${repo_root}"

required_tools=(git cargo rustc jq shellcheck actionlint)
for tool in "${required_tools[@]}"; do
  if ! command -v "${tool}" >/dev/null 2>&1; then
    echo "Error: required tool '${tool}' is not installed or not in PATH." >&2
    exit 1
  fi
done

if ! cargo fmt --version >/dev/null 2>&1; then
  echo "Error: 'rustfmt' component is required (cargo fmt --version failed)." >&2
  exit 1
fi

if ! cargo clippy --version >/dev/null 2>&1; then
  echo "Error: 'clippy' component is required (cargo clippy --version failed)." >&2
  exit 1
fi

if ! cargo deny --version >/dev/null 2>&1; then
  echo "Error: 'cargo-deny' is required (cargo deny --version failed)." >&2
  exit 1
fi

tmp_dir="$(mktemp -d)"
trap 'rm -rf -- "${tmp_dir}"' EXIT

echo "==> Checking line endings, trailing newlines, merge markers, and executable shebangs (${mode})"
hygiene_errors=()

has_iconv=0
if command -v iconv >/dev/null 2>&1; then
  has_iconv=1
fi

staged_paths=()
if [[ "${mode}" == "staged" ]]; then
  while IFS= read -r -d '' staged_path; do
    staged_paths+=("${staged_path}")
  done < <(git diff --cached --name-only --diff-filter=ACMR -z)
fi

is_staged_path() {
  local needle="$1"
  local item
  for item in "${staged_paths[@]}"; do
    if [[ "${item}" == "${needle}" ]]; then
      return 0
    fi
  done
  return 1
}

check_text_file() {
  local label="$1"
  local target_file="$2"
  local expected_exec="$3"

  if [[ ! -s "${target_file}" ]]; then
    hygiene_errors+=("${label}: tracked text file must not be empty")
    return
  fi

  if LC_ALL=C grep -q $'\r' "${target_file}"; then
    hygiene_errors+=("${label}: contains CR/CRLF bytes; use LF line endings")
  fi

  local last_byte
  last_byte="$(tail -c 1 "${target_file}" | od -An -tx1 | tr -d ' \n')"
  if [[ "${last_byte}" != "0a" ]]; then
    hygiene_errors+=("${label}: missing trailing LF newline")
  fi

  if (( has_iconv )); then
    if ! iconv -f UTF-8 -t UTF-8 "${target_file}" >/dev/null 2>&1; then
      hygiene_errors+=("${label}: invalid UTF-8")
      return
    fi
  fi

  local first_line=""
  IFS= read -r first_line < "${target_file}" || true
  first_line="${first_line%$'\r'}"
  local has_shebang=0
  if [[ "${first_line}" =~ ^#![[:space:]]*/ ]]; then
    has_shebang=1
  fi
  if [[ "${expected_exec}" == "1" && "${has_shebang}" == "0" ]]; then
    hygiene_errors+=("${label}: executable file (100755) is missing an interpreter shebang")
  fi
  if [[ "${has_shebang}" == "1" && "${expected_exec}" == "0" ]]; then
    hygiene_errors+=("${label}: file has shebang ('${first_line}') but mode is not 100755")
  fi

  local conflict_line
  while IFS= read -r conflict_line; do
    hygiene_errors+=("${label}:${conflict_line%%:*}: unresolved Git merge conflict marker")
  done < <(LC_ALL=C grep -En '^(<{7}( .*)?|={7}|\|{7}( .*)?|>{7}( .*)?)$' "${target_file}" || true)
}

blob_tmp="${tmp_dir}/blob"
exec 3< <(git ls-files --stage -z)
exec 4< <(git ls-files --eol -z)

while IFS= read -r -d '' stage_entry <&3 && IFS= read -r -d '' eol_entry <&4; do
  stage_meta="${stage_entry%%$'\t'*}"
  path="${stage_entry#*$'\t'}"
  eol_meta="${eol_entry%%$'\t'*}"
  eol_path="${eol_entry#*$'\t'}"

  if [[ "${path}" != "${eol_path}" ]]; then
    hygiene_errors+=("${path}: git ls-files --stage / --eol ordering mismatch ('${eol_path}')")
    break
  fi

  read -r file_mode blob_sha _stage_num <<<"${stage_meta}"
  if [[ "${file_mode}" == "160000" ]]; then
    continue
  fi

  read -r i_eol_field w_eol_field attr_rest <<<"${eol_meta}"
  i_eol="${i_eol_field#i/}"
  w_eol="${w_eol_field#w/}"

  is_binary=0
  for token in ${attr_rest}; do
    if [[ "${token}" == "-text" || "${token}" == "attr/-text" ]]; then
      is_binary=1
      break
    fi
  done

  if (( is_binary )); then
    if [[ "${file_mode}" != "100644" ]]; then
      hygiene_errors+=("${path}: binary file must have mode 100644, found ${file_mode}")
    fi
    continue
  fi

  if [[ "${file_mode}" != "100644" && "${file_mode}" != "100755" ]]; then
    hygiene_errors+=("${path}: unexpected Git file mode ${file_mode}")
    continue
  fi

  expected_exec=0
  if [[ "${file_mode}" == "100755" ]]; then
    expected_exec=1
  fi

  if [[ "${i_eol}" != "lf" ]]; then
    hygiene_errors+=("${path} (index): expected eol i/lf, got i/${i_eol}")
  fi

  git cat-file blob "${blob_sha}" > "${blob_tmp}"
  check_text_file "${path} (index)" "${blob_tmp}" "${expected_exec}"

  if [[ -L "${path}" ]]; then
    hygiene_errors+=("${path} (working tree): unexpected symlink")
  elif [[ -e "${path}" ]]; then
    if [[ "${w_eol}" != "lf" ]]; then
      hygiene_errors+=("${path} (working tree): expected eol w/lf, got w/${w_eol}")
    fi
    check_text_file "${path} (working tree)" "${path}" "${expected_exec}"
    if [[ -x "${path}" ]]; then
      is_exec_disk=1
    else
      is_exec_disk=0
    fi
    if [[ "${is_exec_disk}" != "${expected_exec}" ]]; then
      hygiene_errors+=("${path} (working tree): executable permission (${is_exec_disk}) does not match index mode (${file_mode})")
    fi
  elif [[ "${mode}" == "ci" ]] || is_staged_path "${path}"; then
    hygiene_errors+=("${path}: tracked file missing from working tree")
  fi
done

exec 3<&-
exec 4<&-

if [[ "${#hygiene_errors[@]}" -gt 0 ]]; then
  for err in "${hygiene_errors[@]}"; do
    echo "HYGIENE ERROR: ${err}" >&2
  done
  exit 1
fi

shell_files=()
workflow_files=()

while IFS= read -r -d '' file; do
  [[ -f "${file}" ]] || continue
  if [[ "${file}" == .githooks/* || "${file}" == *.sh ]]; then
    shell_files+=("${file}")
  elif [[ "${file}" == .github/workflows/*.yml || "${file}" == .github/workflows/*.yaml ]]; then
    workflow_files+=("${file}")
  fi
done < <(git ls-files -z)

if [[ "${#shell_files[@]}" -gt 0 ]]; then
  echo "==> Running ShellCheck on ${#shell_files[@]} shell script(s)"
  shellcheck "${shell_files[@]}"
fi

if [[ "${#workflow_files[@]}" -gt 0 ]]; then
  echo "==> Running actionlint on ${#workflow_files[@]} workflow file(s)"
  actionlint "${workflow_files[@]}"
fi

if [[ "${mode}" == "staged" ]]; then
  partially_staged=()
  while IFS= read -r -d '' file; do
    if ! git diff --quiet -- "${file}"; then
      partially_staged+=("${file}")
    fi
  done < <(git diff --cached --name-only --diff-filter=ACMR -z)

  if [[ "${#partially_staged[@]}" -gt 0 ]]; then
    stage_snapshot_dir="${tmp_dir}/staged"
    mkdir -p "${stage_snapshot_dir}"
    git checkout-index --prefix="${stage_snapshot_dir}/" -- "${partially_staged[@]}"

    staged_shell=()
    staged_wf=()
    staged_rs=()
    for rel in "${partially_staged[@]}"; do
      snap="${stage_snapshot_dir}/${rel}"
      [[ -f "${snap}" ]] || continue
      if [[ "${rel}" == .githooks/* || "${rel}" == *.sh ]]; then
        staged_shell+=("${snap}")
      elif [[ "${rel}" == .github/workflows/*.yml || "${rel}" == .github/workflows/*.yaml ]]; then
        staged_wf+=("${snap}")
      elif [[ "${rel}" == *.rs ]]; then
        staged_rs+=("${snap}")
      fi
    done

    if [[ "${#staged_shell[@]}" -gt 0 ]]; then
      shellcheck "${staged_shell[@]}"
    fi
    if [[ "${#staged_wf[@]}" -gt 0 ]]; then
      actionlint "${staged_wf[@]}"
    fi
    if [[ "${#staged_rs[@]}" -gt 0 ]]; then
      rustfmt --check --edition 2021 --config-path "${repo_root}/.rustfmt.toml" "${staged_rs[@]}"
    fi
  fi
fi

echo "==> Verifying Cargo.toml license, git rev pins, and compiler guardrails"
actual_rustc="$(unset RUSTUP_TOOLCHAIN && rustc -V | tr -d '\r')"
if [[ "${actual_rustc}" == *-nightly* || "${actual_rustc}" == *-dev* ]]; then
  echo "Error: stable rustc is required for curve25519-dalek safety, got: ${actual_rustc}" >&2
  exit 1
fi
if grep -Eq 'avx512ifma|simd_backend|curve25519_dalek_backend|target-cpu=native' .cargo/config.toml Cargo.toml; then
  echo "Error: forbidden AVX-512 or simd_backend setting in .cargo/config.toml or Cargo.toml." >&2
  exit 1
fi
combined_rustflags="${RUSTFLAGS:-}${CARGO_ENCODED_RUSTFLAGS:-}"
if [[ "${combined_rustflags}" =~ (avx512ifma|simd_backend|curve25519_dalek_backend|target-cpu=native) ]]; then
  echo "Error: forbidden AVX-512 or simd_backend flag in RUSTFLAGS." >&2
  exit 1
fi
(
  unset RUSTUP_TOOLCHAIN
  cargo metadata --locked --no-deps --format-version 1
) | jq -e '
  (.packages[] | select(.name == "cncli")) as $pkg
  | ($pkg.license == "Apache-2.0")
  and (
    [ $pkg.dependencies[] | select(.source != null and (.source | startswith("git+"))) ]
    | length > 0
    and all(
      ((.req | type) == "string" and .req != "*" and (.req | length > 0))
      and (.source | test("^git\\+https://[^?]+\\?rev=[0-9a-f]{40}$"))
    )
  )
  and (
    [ $pkg.dependencies[] | select(.name == "curve25519-dalek") ]
    | all((.features | index("simd_backend")) == null)
  )
' >/dev/null

echo "==> Running cargo deny --locked check advisories licenses sources bans"
cargo deny --locked check advisories licenses sources bans

echo "==> Running cargo fmt --all -- --check"
cargo fmt --all -- --check

echo "==> Running cargo check --locked"
cargo check --locked

echo "==> Running cargo clippy --locked --release --all-targets -- -D warnings"
cargo clippy --locked --release --all-targets -- -D warnings

if [[ "${mode}" == "ci" ]]; then
  echo "==> Running cargo test --locked --release"
  cargo test --locked --release

  os_name="$(uname -s)"
  if [[ "${os_name}" == "Linux" ]] && command -v unshare >/dev/null 2>&1 && command -v ip >/dev/null 2>&1; then
    if unshare --user --map-root-user --net bash -c 'ip link set lo up' >/dev/null 2>&1; then
      echo "==> Running offline test suite in rootless loopback-only network namespace"
      unshare --user --map-root-user --net bash -c 'set -Eeuo pipefail; ip link set lo up; exec cargo test --locked --offline'
    elif command -v sudo >/dev/null 2>&1 && sudo -n unshare --net bash -c 'ip link set lo up' >/dev/null 2>&1; then
      echo "==> Running offline test suite in sudo loopback-only network namespace"
      current_user="$(id -un)"
      rustup_home="${RUSTUP_HOME:-${HOME}/.rustup}"
      cargo_home="${CARGO_HOME:-${HOME}/.cargo}"
      sudo -n unshare --net bash -c \
        'set -Eeuo pipefail; ip link set lo up; exec sudo -n -u "$1" env PATH="$2" RUSTUP_HOME="$3" CARGO_HOME="$4" cargo test --locked --offline' \
        bash "${current_user}" "${PATH}" "${rustup_home}" "${cargo_home}"
    else
      echo "==> unshare --net not permitted on this Linux host; running cargo test --locked --offline"
      cargo test --locked --offline
    fi
  else
    echo "==> Running cargo test --locked --offline"
    cargo test --locked --offline
  fi
fi

echo "==> Verification passed (${mode})"
