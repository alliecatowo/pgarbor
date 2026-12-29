#!/bin/sh
# POSIX installer for PGArbor release binaries.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/alliecatowo/pgarbor/main/packaging/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/alliecatowo/pgarbor/main/packaging/install.sh | sh -s -- --version v0.1.0-pre-alpha.5 --dir "$HOME/.local/bin"
set -eu

DEFAULT_VERSION="v0.1.0-pre-alpha.5"
DEFAULT_REPO="alliecatowo/pgarbor"
DEFAULT_DIR=""

usage() {
  cat <<'EOF'
Install PGArbor CLI from GitHub Releases with SHA256SUMS verification.

Options:
  --version <tag>   Release tag or version, or "latest" (default: v0.1.0-pre-alpha.5; env: PGARBOR_VERSION)
  --dir <path>      Installation directory (default: $HOME/.local/bin; env: PGARBOR_INSTALL_DIR)
  --repo <o/r>      GitHub repository (default: alliecatowo/pgarbor; env: PGARBOR_REPO)
  --dry-run         Print resolved platform, URLs, and target path without downloading
  --self-test       Run hermetic installer self-tests and exit
  -h, --help        Show this help message
EOF
}

die() {
  printf 'error: %s\n' "$1" >&2
  exit 1
}

detect_os() {
  os_raw=$1
  case "$os_raw" in
    Linux|linux) printf 'linux\n' ;;
    Darwin|darwin) printf 'darwin\n' ;;
    *) die "Unsupported OS: $os_raw (supported: Linux, Darwin)" ;;
  esac
}

detect_arch() {
  arch_raw=$1
  case "$arch_raw" in
    x86_64|amd64) printf 'x64\n' ;;
    aarch64|arm64) printf 'arm64\n' ;;
    *) die "Unsupported architecture: $arch_raw (supported: x86_64/amd64, aarch64/arm64)" ;;
  esac
}

validate_repo() {
  case "$1" in
    */*) ;;
    *) die "Invalid repository (expected owner/repo): $1" ;;
  esac
  # Ensure only safe characters and exactly one slash.
  cleaned=$(printf '%s' "$1" | tr -d 'A-Za-z0-9._-')
  if [ "$cleaned" != "/" ]; then
    die "Invalid repository name: $1"
  fi
}

normalize_tag() {
  tag_in=$1
  case "$tag_in" in
    v*) tag_out=$tag_in ;;
    *) tag_out="v$tag_in" ;;
  esac
  bad=$(printf '%s' "$tag_out" | tr -d 'A-Za-z0-9._+-')
  if [ -n "$bad" ]; then
    die "Invalid version tag: $tag_in"
  fi
  printf '%s\n' "$tag_out"
}

fetch_to_file() {
  url=$1
  dest=$2
  case "$url" in
    https://*) ;;
    *) die "Refusing non-HTTPS URL: $url" ;;
  esac
  if command -v curl >/dev/null 2>&1; then
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --retry-delay 2 "$url" -o "$dest"
  elif command -v wget >/dev/null 2>&1; then
    wget --https-only --secure-protocol=TLSv1_2 -qO "$dest" "$url"
  else
    die "Neither curl nor wget is available"
  fi
}

parse_latest_tag_awk() {
  json_file=$1
  awk '
    {
      buf = buf $0 "\n"
    }
    END {
      n = length(buf)
      depth = 0
      in_str = 0
      esc = 0
      expect_key = 0
      expect_val = 0
      cur_key = ""
      str_buf = ""
      tok = ""
      in_tok = 0
      tag = ""
      draft = 0
      pre = 0
      stable_tag = ""
      first_tag = ""

      for (i = 1; i <= n; i++) {
        c = substr(buf, i, 1)

        if (in_str) {
          if (esc) {
            str_buf = str_buf c
            esc = 0
          } else if (c == "\\") {
            esc = 1
          } else if (c == "\"") {
            in_str = 0
            if (depth == 1) {
              if (expect_key) {
                cur_key = str_buf
                expect_key = 0
              } else if (expect_val) {
                if (cur_key == "tag_name") tag = str_buf
                cur_key = ""
                expect_val = 0
              }
            }
          } else {
            str_buf = str_buf c
          }
          continue
        }

        if (in_tok) {
          if (c ~ /[A-Za-z0-9_.+-]/) {
            tok = tok c
            continue
          }
          in_tok = 0
          if (depth == 1 && expect_val) {
            if (cur_key == "draft" && tok == "true") draft = 1
            if (cur_key == "prerelease" && tok == "true") pre = 1
            cur_key = ""
            expect_val = 0
          }
          tok = ""
        }

        if (c == "\"") {
          in_str = 1
          str_buf = ""
        } else if (c == "{") {
          depth++
          if (depth == 1) {
            tag = ""
            draft = 0
            pre = 0
            cur_key = ""
            expect_key = 1
            expect_val = 0
          }
        } else if (c == "}") {
          if (depth == 1) {
            if (tag != "" && !draft) {
              if (first_tag == "") first_tag = tag
              if (!pre && stable_tag == "") stable_tag = tag
            }
            cur_key = ""
            expect_key = 0
            expect_val = 0
          }
          if (depth > 0) depth--
        } else if (c == ":") {
          if (depth == 1 && cur_key != "") {
            expect_val = 1
          }
        } else if (c == ",") {
          if (depth == 1) {
            cur_key = ""
            expect_key = 1
            expect_val = 0
          }
        } else if (c ~ /[A-Za-z0-9_-]/) {
          if (depth == 1 && expect_val) {
            in_tok = 1
            tok = c
          }
        }
      }

      if (stable_tag != "") {
        print stable_tag
      } else if (first_tag != "") {
        print first_tag
      } else {
        exit 1
      }
    }
  ' "$json_file"
}

resolve_latest_tag_from_file() {
  tmp_json=$1
  force_awk=${2:-0}
  if [ "$force_awk" -eq 0 ] && command -v python3 >/dev/null 2>&1; then
    python3 - "$tmp_json" <<'PY'
import json, pathlib, sys
releases = json.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
stable = [r for r in releases if not r.get("draft") and not r.get("prerelease") and r.get("tag_name")]
candidates = stable or [r for r in releases if not r.get("draft") and r.get("tag_name")]
if not candidates:
    sys.exit("No published releases found")
print(candidates[0]["tag_name"])
PY
  elif [ "$force_awk" -eq 0 ] && command -v jq >/dev/null 2>&1; then
    tag_found=$(jq -r '([.[] | select(.draft != true and .prerelease != true and (.tag_name // "") != "")] | first // [.[] | select(.draft != true and (.tag_name // "") != "")] | first | .tag_name) // empty' "$tmp_json")
    if [ -z "$tag_found" ]; then
      die "Could not resolve latest release tag from GitHub API"
    fi
    printf '%s\n' "$tag_found"
  else
    tag_found=$(parse_latest_tag_awk "$tmp_json") || die "Could not resolve latest release tag from GitHub API"
    if [ -z "$tag_found" ]; then
      die "Could not resolve latest release tag from GitHub API"
    fi
    printf '%s\n' "$tag_found"
  fi
}

resolve_latest_tag() {
  repo=$1
  api_url="https://api.github.com/repos/${repo}/releases?per_page=20"
  tmp_json=$2
  fetch_to_file "$api_url" "$tmp_json"
  resolve_latest_tag_from_file "$tmp_json"
}

print_dry_run() {
  dr_repo=$1
  dr_tag=$2
  dr_platform=$3
  dr_archive_url=$4
  dr_sums_url=$5
  dr_install_dir=$6
  printf 'PGArbor install (dry-run)\n'
  printf '  repository:   %s\n' "$dr_repo"
  printf '  version:      %s\n' "$dr_tag"
  printf '  platform:     %s\n' "$dr_platform"
  printf '  archive:      %s\n' "$dr_archive_url"
  printf '  checksums:    %s\n' "$dr_sums_url"
  printf '  install dir:  %s\n' "$dr_install_dir"
}

compute_sha256() {
  file_path=$1
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file_path" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file_path" | awk '{print tolower($1)}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "$file_path" | awk '{print tolower($NF)}'
  else
    die "No SHA-256 tool found (need sha256sum, shasum, or openssl)"
  fi
}

extract_expected_sha256() {
  sums_file=$1
  target_asset=$2
  awk -v target="$target_asset" '
    /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
    {
      digest = tolower($1)
      if (digest !~ /^[0-9a-f]{64}$/) next
      name = $2
      sub(/^\*/, "", name)
      sub(/^\.\//, "", name)
      if (name == target) {
        if (found != "" && found != digest) {
          print "CONFLICT"
          exit 2
        }
        found = digest
      }
    }
    END {
      if (found == "") exit 1
      print found
    }
  ' "$sums_file"
}

verify_sha256() {
  sums_file=$1
  archive_file=$2
  target_asset=$3
  if ! expected=$(extract_expected_sha256 "$sums_file" "$target_asset"); then
    if [ "${expected:-}" = "CONFLICT" ]; then
      die "Conflicting SHA256SUMS entries for $target_asset"
    fi
    die "Asset $target_asset not found in SHA256SUMS"
  fi
  actual=$(compute_sha256 "$archive_file")
  if [ "$actual" != "$expected" ]; then
    die "SHA256 mismatch for $target_asset: expected $expected, got $actual"
  fi
  printf '%s\n' "$actual"
}

install_from_archive() {
  archive_file=$1
  dest_dir=$2
  extract_dir=$3
  mkdir -p "$extract_dir" "$dest_dir"
  tar -xzf "$archive_file" -C "$extract_dir"
  found_bin=$(find "$extract_dir" -type f -name pgarbor | head -n 1 || true)
  if [ -z "$found_bin" ]; then
    die "Could not locate pgarbor binary inside archive"
  fi
  tmp_bin="${dest_dir}/.pgarbor.tmp.$$"
  cp "$found_bin" "$tmp_bin"
  chmod 0755 "$tmp_bin"
  mv "$tmp_bin" "${dest_dir}/pgarbor"
}

run_self_test() {
  # OS/arch mapping tests
  [ "$(detect_os Linux)" = "linux" ] || die "detect_os Linux failed"
  [ "$(detect_os Darwin)" = "darwin" ] || die "detect_os Darwin failed"
  [ "$(detect_arch x86_64)" = "x64" ] || die "detect_arch x86_64 failed"
  [ "$(detect_arch amd64)" = "x64" ] || die "detect_arch amd64 failed"
  [ "$(detect_arch aarch64)" = "arm64" ] || die "detect_arch aarch64 failed"
  [ "$(detect_arch arm64)" = "arm64" ] || die "detect_arch arm64 failed"
  [ "$(normalize_tag 0.1.0-pre-alpha.5)" = "v0.1.0-pre-alpha.5" ] || die "normalize_tag failed"
  [ "$(normalize_tag v0.1.0-pre-alpha.5)" = "v0.1.0-pre-alpha.5" ] || die "normalize_tag v failed"

  test_tmp=$(mktemp -d "${TMPDIR:-/tmp}/pgarbor-install-selftest.XXXXXX")
  trap 'rm -rf "$test_tmp"' EXIT

  # Prepare fake release tarball
  mkdir -p "$test_tmp/pkg/pgarbor"
  cat > "$test_tmp/pkg/pgarbor/pgarbor" <<'EOF'
#!/bin/sh
echo "pgarbor-selftest"
EOF
  chmod 0755 "$test_tmp/pkg/pgarbor/pgarbor"
  archive="$test_tmp/pgarbor-linux-x64.tar.gz"
  tar -czf "$archive" -C "$test_tmp/pkg" pgarbor
  digest=$(compute_sha256 "$archive")

  # Test ./path, plain path, binary *path, and ignore .sig suffix collision
  sums="$test_tmp/SHA256SUMS"
  printf '%s  ./pgarbor-linux-x64.tar.gz\n' "$digest" > "$sums"
  printf '0000000000000000000000000000000000000000000000000000000000000000  pgarbor-linux-x64.tar.gz.sig\n' >> "$sums"
  [ "$(verify_sha256 "$sums" "$archive" "pgarbor-linux-x64.tar.gz")" = "$digest" ] || die "verify ./ failed"

  printf '%s  pgarbor-linux-x64.tar.gz\n' "$digest" > "$sums"
  [ "$(verify_sha256 "$sums" "$archive" "pgarbor-linux-x64.tar.gz")" = "$digest" ] || die "verify plain failed"

  printf '%s *pgarbor-linux-x64.tar.gz\n' "$digest" > "$sums"
  [ "$(verify_sha256 "$sums" "$archive" "pgarbor-linux-x64.tar.gz")" = "$digest" ] || die "verify star failed"

  # Missing entry must fail
  printf '%s  ./other.tar.gz\n' "$digest" > "$sums"
  if (verify_sha256 "$sums" "$archive" "pgarbor-linux-x64.tar.gz" >/dev/null 2>&1); then
    die "expected missing SHA256SUMS entry to fail"
  fi

  # Conflicting entries must fail
  printf '%s  ./pgarbor-linux-x64.tar.gz\n' "$digest" > "$sums"
  printf '1111111111111111111111111111111111111111111111111111111111111111  pgarbor-linux-x64.tar.gz\n' >> "$sums"
  if (verify_sha256 "$sums" "$archive" "pgarbor-linux-x64.tar.gz" >/dev/null 2>&1); then
    die "expected conflicting SHA256SUMS entries to fail"
  fi

  # Tampered file must fail
  printf '%s  ./pgarbor-linux-x64.tar.gz\n' "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff" > "$sums"
  if (verify_sha256 "$sums" "$archive" "pgarbor-linux-x64.tar.gz" >/dev/null 2>&1); then
    die "expected SHA256 mismatch to fail"
  fi

  # Install into temp directory
  dest="$test_tmp/bin"
  install_from_archive "$archive" "$dest" "$test_tmp/extract"
  [ -x "$dest/pgarbor" ] || die "installed binary is not executable"
  [ "$("$dest/pgarbor")" = "pgarbor-selftest" ] || die "installed binary output mismatch"

  # Latest-tag parser tests (minified JSON, drafts, prereleases, nested decoy tag_name)
  api_min="$test_tmp/releases-min.json"
  printf '%s' '[{"url":"https://api.github.com/draft","tag_name":"v9.9.9-draft","draft":true,"prerelease":false},{"url":"https://api.github.com/pre","tag_name":"v1.1.0-rc.1","draft":false,"prerelease":true},{"url":"https://api.github.com/stable","assets":[{"tag_name":"v0.0.0-decoy"}],"author":{"login":"bot"},"draft":false,"prerelease":false,"tag_name":"v1.0.0"}]' > "$api_min"
  [ "$(resolve_latest_tag_from_file "$api_min" 0)" = "v1.0.0" ] || die "resolve_latest_tag_from_file primary failed"
  [ "$(resolve_latest_tag_from_file "$api_min" 1)" = "v1.0.0" ] || die "resolve_latest_tag_from_file awk fallback failed"

  api_pre="$test_tmp/releases-pre.json"
  printf '%s' '[{"url":"https://api.github.com/draft","tag_name":"v9.0.0","draft":true,"prerelease":false},{"url":"https://api.github.com/pre","tag_name":"v0.2.0-alpha.1","draft":false,"prerelease":true}]' > "$api_pre"
  [ "$(resolve_latest_tag_from_file "$api_pre" 0)" = "v0.2.0-alpha.1" ] || die "prerelease fallback primary failed"
  [ "$(resolve_latest_tag_from_file "$api_pre" 1)" = "v0.2.0-alpha.1" ] || die "prerelease fallback awk failed"

  api_empty="$test_tmp/releases-empty.json"
  printf '%s' '[{"url":"https://api.github.com/draft","tag_name":"v9.0.0","draft":true,"prerelease":false}]' > "$api_empty"
  if (resolve_latest_tag_from_file "$api_empty" 1 >/dev/null 2>&1); then
    die "expected draft-only releases to fail in awk fallback"
  fi

  # Dry-run must not create target directory (and must work when piped via stdin)
  dry_dest="$test_tmp/should-not-exist"
  if [ -f "$0" ]; then
    sh "$0" --dry-run --version 0.1.0-pre-alpha.5 --dir "$dry_dest" >/dev/null
    if (env -u HOME -u PGARBOR_INSTALL_DIR sh "$0" --dry-run --version 0.1.0-pre-alpha.5 >/dev/null 2>&1); then
      die "expected missing HOME without --dir to fail"
    fi
  else
    print_dry_run "$DEFAULT_REPO" "v0.1.0-pre-alpha.5" "linux-x64" "https://example.invalid/a.tar.gz" "https://example.invalid/SHA256SUMS" "$dry_dest" >/dev/null
  fi
  [ ! -e "$dry_dest" ] || die "--dry-run must not create install dir"

  rm -rf "$test_tmp"
  trap - EXIT
  printf 'install.sh self-test PASSED\n'
}

main() {
  version="${PGARBOR_VERSION:-$DEFAULT_VERSION}"
  install_dir="${PGARBOR_INSTALL_DIR:-$DEFAULT_DIR}"
  repo="${PGARBOR_REPO:-$DEFAULT_REPO}"
  dry_run=0
  self_test=0

  while [ "$#" -gt 0 ]; do
    case "$1" in
      --version)
        [ "$#" -ge 2 ] || die "--version requires a value"
        version=$2
        shift 2
        ;;
      --dir)
        [ "$#" -ge 2 ] || die "--dir requires a value"
        install_dir=$2
        shift 2
        ;;
      --repo)
        [ "$#" -ge 2 ] || die "--repo requires a value"
        repo=$2
        shift 2
        ;;
      --dry-run)
        dry_run=1
        shift
        ;;
      --self-test)
        self_test=1
        shift
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        die "Unknown option: $1 (try --help)"
        ;;
    esac
  done

  if [ "$self_test" -eq 1 ]; then
    run_self_test
    exit 0
  fi

  if [ -z "$install_dir" ]; then
    [ -n "${HOME:-}" ] || die "HOME is not set; specify --dir or PGARBOR_INSTALL_DIR"
    install_dir="${HOME}/.local/bin"
  fi

  validate_repo "$repo"
  os=$(detect_os "$(uname -s)")
  arch=$(detect_arch "$(uname -m)")
  platform="${os}-${arch}"
  asset="pgarbor-${platform}.tar.gz"

  if [ "$version" = "latest" ]; then
    if [ "$dry_run" -eq 1 ]; then
      tag="latest"
    else
      api_tmp=$(mktemp "${TMPDIR:-/tmp}/pgarbor-api.XXXXXX")
      trap 'rm -f "$api_tmp"' EXIT
      tag=$(resolve_latest_tag "$repo" "$api_tmp")
      rm -f "$api_tmp"
      trap - EXIT
      tag=$(normalize_tag "$tag")
    fi
  else
    tag=$(normalize_tag "$version")
  fi

  base_url="https://github.com/${repo}/releases/download/${tag}"
  archive_url="${base_url}/${asset}"
  sums_url="${base_url}/SHA256SUMS"

  if [ "$dry_run" -eq 1 ]; then
    print_dry_run "$repo" "$tag" "$platform" "$archive_url" "$sums_url" "$install_dir"
    exit 0
  fi

  work_dir=$(mktemp -d "${TMPDIR:-/tmp}/pgarbor-install.XXXXXX")
  trap 'rm -rf "$work_dir"' EXIT

  printf 'Downloading %s (%s)...\n' "$asset" "$tag"
  fetch_to_file "$sums_url" "$work_dir/SHA256SUMS"
  fetch_to_file "$archive_url" "$work_dir/$asset"
  verified=$(verify_sha256 "$work_dir/SHA256SUMS" "$work_dir/$asset" "$asset")
  printf 'Verified SHA256: %s\n' "$verified"

  install_from_archive "$work_dir/$asset" "$install_dir" "$work_dir/extract"
  rm -rf "$work_dir"
  trap - EXIT

  printf 'Installed PGArbor to %s/pgarbor\n' "$install_dir"
  case ":${PATH:-}:" in
    *:"$install_dir":*) ;;
    *)
      printf 'Add %s to your PATH:\n' "$install_dir"
      printf "  export PATH=\"%s:\$PATH\"\n" "$install_dir"
      ;;
  esac
}

main "$@"
