#!/bin/sh
# Offline installer tests; run with `sh scripts/tests/install.Tests.sh`.
# Network tools are stubbed in a temporary PATH; extraction, checksums,
# copying and execution use real files from a throwaway directory.
set -eu

TIMEOUT=0
case "$0" in
  */*) SCRIPT_DIR=${0%/*} ;;
  *) SCRIPT_DIR=. ;;
esac
TESTS_DIR=$(cd "$SCRIPT_DIR" && pwd)
INSTALLER="$TESTS_DIR/../install.sh"

ROOT=$(mktemp -d "${TMPDIR:-/tmp}/rpi-install-tests.XXXXXX")
trap 'rm -rf "$ROOT"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

STUB_BIN="$ROOT/stub-bin"
mkdir -p "$STUB_BIN"

cat > "$STUB_BIN/uname" <<'EOF'
#!/bin/sh
case "${1:-}" in
  -s) printf '%s\n' "${RPI_TEST_OS:-Linux}" ;;
  -m) printf '%s\n' "${RPI_TEST_ARCH:-x86_64}" ;;
  *) printf '%s\n' "${RPI_TEST_OS:-Linux}" ;;
esac
EOF

cat > "$STUB_BIN/ldd" <<'EOF'
#!/bin/sh
if [ "${RPI_TEST_LIBC:-gnu}" = musl ]; then
  printf '%s\n' 'musl libc (x86_64)'
else
  printf '%s\n' 'ldd (Ubuntu GLIBC 2.39-0ubuntu8.5) 2.39'
fi
EOF

cat > "$STUB_BIN/curl" <<'EOF'
#!/bin/sh
out=""
url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -w|--proto|--proto-redir|--connect-timeout|--max-time) shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
printf '%s\n' "$url" >> "$RPI_TEST_LOG"
case "$url" in
  https://api.github.com/*)
    case "${RPI_TEST_MODE:-success}" in
      api-failure) printf '403'; exit 22 ;;
      empty-tag) printf '{"tag_name": ""}' > "$out" ;;
      *) printf '{"tag_name": "v0.3.19"}' > "$out" ;;
    esac
    printf '200'
    exit 0
    ;;
esac
case "$url" in
  *.sha256)
    case "${RPI_TEST_MODE:-success}" in
      missing-checksum) printf '404'; exit 22 ;;
    esac
    hash="$RPI_TEST_ARCHIVE_HASH"
    asset="${RPI_TEST_ASSET:-rpi-v0.3.19-x86_64-unknown-linux-gnu.tar.gz}"
    case "${RPI_TEST_MODE:-success}" in
      mismatch) hash='0000000000000000000000000000000000000000000000000000000000000000' ;;
      malformed) printf 'not a sha256 checksum\n' > "$out"; printf '200'; exit 0 ;;
      wrong-asset) asset='another-asset.tar.gz' ;;
    esac
    printf '%s  %s\n' "$hash" "$asset" > "$out"
    printf '200'
    exit 0
    ;;
  *)
    case "${RPI_TEST_MODE:-success}" in
      missing-asset) printf '404'; exit 22 ;;
    esac
    cp "$RPI_TEST_ARCHIVE" "$out" || exit 1
    printf '200'
    exit 0
    ;;
esac
EOF

chmod +x "$STUB_BIN/uname" "$STUB_BIN/ldd" "$STUB_BIN/curl"
ORIGINAL_PATH=${PATH}
PATH="$STUB_BIN:$PATH"

CURRENT=""
STATUS=0
OUT=""
CASE_DIR=""
INSTALL_DIR=""

fail() {
  printf 'FAIL: %s: %s\n' "$CURRENT" "$*" >&2
  exit 1
}

pass() {
  printf 'PASS: %s\n' "$CURRENT"
}

assert_status() {
  [ "$STATUS" -eq "$1" ] || fail "expected exit $1, got $STATUS; output: $OUT"
}

assert_failure() {
  [ "$STATUS" -ne 0 ] || fail "expected failure, but the installer succeeded; output: $OUT"
}

assert_contains() {
  case "$OUT" in
    *"$1"*) ;;
    *) fail "output does not contain '$1': $OUT" ;;
  esac
}

assert_not_contains() {
  case "$OUT" in
    *"$1"*) fail "output unexpectedly contains '$1': $OUT" ;;
  esac
}

assert_tmp_clean() {
  if [ -n "$(ls -A "$TMPDIR" 2>/dev/null)" ]; then
    fail "temporary downloads were left behind in $TMPDIR"
  fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum < "$1" | awk '{ print $1 }'
  else
    shasum -a 256 < "$1" | awk '{ print $1 }'
  fi
}

# Fixture binary: reports its version and can advertise TUI commands.
FIXTURE_DIR="$ROOT/fixture"
mkdir -p "$FIXTURE_DIR"
cat > "$FIXTURE_DIR/rpi" <<'EOF'
#!/bin/sh
if [ "$1" = "install" ] && [ "$2" = "--help" ]; then
  case "${RPI_TEST_TUI:-1}" in
    legacy) printf '%s\n' '--github <owner/repo>' ;;
    *) printf '%s\n' 'rpi install rpi-tui    Install the official frontend or run rpi --console' ;;
  esac
fi
if [ "$1" = "--version" ]; then
  printf 'rpi fixture 0.3.19\n'
fi
EOF
chmod +x "$FIXTURE_DIR/rpi"

DEFAULT_ARCHIVE="$ROOT/rpi-v0.3.19-x86_64-unknown-linux-gnu.tar.gz"
( cd "$FIXTURE_DIR" && tar -czf "$DEFAULT_ARCHIVE" rpi )
DEFAULT_ARCHIVE_HASH=$(sha256_of "$DEFAULT_ARCHIVE")

EMPTY_DIR="$ROOT/empty"
mkdir -p "$EMPTY_DIR"
printf 'Archive without rpi\n' > "$EMPTY_DIR/README.txt"
EMPTY_ARCHIVE="$ROOT/missing-binary.tar.gz"
( cd "$EMPTY_DIR" && tar -czf "$EMPTY_ARCHIVE" README.txt )
EMPTY_ARCHIVE_HASH=$(sha256_of "$EMPTY_ARCHIVE")

export RPI_TEST_LOG="/dev/null"

begin_case() {
  if [ -n "$CURRENT" ]; then
    pass
  fi
  CURRENT="$1"
  CASE_DIR="$ROOT/cases/$1"
  mkdir -p "$CASE_DIR/tmp" "$CASE_DIR/home"
  export TMPDIR="$CASE_DIR/tmp"
  export HOME="$CASE_DIR/home"
  export RPI_TEST_LOG="$CASE_DIR/requests.log"
  : > "$RPI_TEST_LOG"
  export RPI_TEST_MODE=success
  export RPI_TEST_OS=Linux
  export RPI_TEST_ARCH=x86_64
  export RPI_TEST_LIBC=gnu
  export RPI_TEST_TUI=1
  export RPI_TEST_ASSET=""
  export RPI_TEST_ARCHIVE="$DEFAULT_ARCHIVE"
  export RPI_TEST_ARCHIVE_HASH="$DEFAULT_ARCHIVE_HASH"
  INSTALL_DIR="$CASE_DIR/install dir"
}

run_installer() {
  STATUS=0
  OUT=$(sh "$INSTALLER" "$@" 2>&1) || STATUS=$?
}

request_count() {
  if [ -s "$RPI_TEST_LOG" ]; then
    wc -l < "$RPI_TEST_LOG" | tr -d ' '
  else
    printf '0'
  fi
}

# --- usage and argument validation -----------------------------------------

begin_case "help-text"
run_installer --help
assert_status 0
assert_contains "cargo install rpi-cli"
assert_contains "--version <v>"
assert_contains "--dry-run"

begin_case "help-piped"
STATUS=0
OUT=$(cat "$INSTALLER" | sh -s -- --help 2>&1) || STATUS=$?
assert_status 0
assert_contains "cargo install rpi-cli"
assert_tmp_clean

begin_case "help-with-closed-stdin"
STATUS=0
OUT=$(sh "$INSTALLER" --help </dev/null 2>&1) || STATUS=$?
assert_status 0
assert_contains "cargo install rpi-cli"

for case_spec in \
  "missing-version-value|--version|--version requires a value" \
  "empty-inline-version|--version=|--version requires a value" \
  "missing-dir-value|--dir|--dir requires a path" \
  "empty-inline-dir|--dir=|--dir requires a path" \
  "missing-cdn-value|--cdn|--cdn requires a URL" \
  "empty-inline-cdn|--cdn=|--cdn requires a URL"
do
  CASE_NAME=${case_spec%%|*}
  REST=${case_spec#*|}
  OPTION=${REST%%|*}
  EXPECTED=${REST#*|}
  begin_case "$CASE_NAME"
  run_installer "$OPTION"
  assert_failure
  assert_contains "$EXPECTED"
done

for bad_version in '1.2' 'not-a-version' '1.2.3.4' '1.2.3-'; do
  begin_case "malformed-version-$bad_version"
  run_installer --version "$bad_version" --dry-run
  assert_failure
  assert_contains "--version requires a release version"
done

begin_case "prerelease-build-version"
run_installer --version v1.3.0-rc.1+build.5 --dir=-test-dir --dry-run
assert_status 0
assert_contains "version:  1.3.0-rc.1+build.5"
assert_contains "releases/download/v1.3.0-rc.1+build.5/"

begin_case "multiline-version"
MULTILINE_VERSION="0.3.19
1.0.0"
run_installer --version "$MULTILINE_VERSION" --dry-run
assert_failure
assert_contains "--version requires a release version"

begin_case "option-token-version-value"
run_installer --version --dry-run
assert_failure
assert_contains "--version requires a value"

begin_case "option-token-dir-value"
run_installer --dir --dry-run
assert_failure
assert_contains "--dir requires a path"

begin_case "option-token-cdn-value"
run_installer --cdn --version 0.3.19 --dry-run
assert_failure
assert_contains "--cdn requires a URL"

begin_case "unknown-option"
run_installer --bogus
assert_failure
assert_contains "unknown argument: --bogus"

for bad_cdn in \
  'http://example.com' \
  'https://' \
  'https://user@example.com' \
  'https://example.com/?token=1' \
  'https://example.com/#fragment' \
  'https://example.com/a b'
do
  begin_case "invalid-cdn"
  run_installer --cdn "$bad_cdn" --version 0.3.19 --dry-run
  assert_failure
  assert_contains "--cdn requires an HTTPS URL"
done

# --- platforms and dry-run --------------------------------------------------

begin_case "unsupported-os"
RPI_TEST_OS=Plan9
run_installer --version 0.3.19 --dry-run
assert_failure
assert_contains "unsupported operating system"

begin_case "unsupported-arch"
RPI_TEST_ARCH=riscv64
run_installer --version 0.3.19 --dry-run
assert_failure
assert_contains "unsupported architecture"

begin_case "unsupported-target-pair"
RPI_TEST_OS=MINGW64_NT-10.0
RPI_TEST_ARCH=aarch64
run_installer --version 0.3.19 --dry-run
assert_failure
assert_contains "no prebuilt binary for aarch64-pc-windows-msvc"

begin_case "musl-detection"
RPI_TEST_LIBC=musl
run_installer --version 0.3.19 --dry-run
assert_status 0
assert_contains "platform: x86_64-unknown-linux-musl"
assert_contains "rpi-v0.3.19-x86_64-unknown-linux-musl.tar.gz"

begin_case "windows-dry-run"
RPI_TEST_OS=MINGW64_NT-10.0
run_installer --version 0.3.19 --dry-run
assert_status 0
assert_contains "platform: x86_64-pc-windows-msvc"
assert_contains "rpi-v0.3.19-x86_64-pc-windows-msvc.zip"
[ "$(request_count)" -eq 0 ] || fail "pinned dry-run accessed the network"

begin_case "pinned-dry-run"
run_installer --version v0.3.19 --dry-run
assert_status 0
assert_contains "platform: x86_64-unknown-linux-gnu"
assert_contains "version:  0.3.19"
assert_contains "https://github.com/bigfish1913/pi-rust/releases/download/v0.3.19/rpi-v0.3.19-x86_64-unknown-linux-gnu.tar.gz"
[ "$(request_count)" -eq 0 ] || fail "pinned dry-run accessed the network"
assert_tmp_clean
[ ! -e "$INSTALL_DIR" ] || fail "dry-run created the installation directory"

begin_case "latest-dry-run"
RPI_TEST_OS=Darwin
RPI_TEST_ARCH=arm64
run_installer --dry-run
assert_status 0
assert_contains "platform: aarch64-apple-darwin"
assert_contains "version:  0.3.19"
assert_contains "releases/download/v0.3.19/rpi-v0.3.19-aarch64-apple-darwin.tar.gz"
[ "$(request_count)" -eq 1 ] || fail "latest version should make exactly one API request"
grep -q '^https://api.github.com/repos/bigfish1913/pi-rust/releases/latest$' "$RPI_TEST_LOG" \
  || fail "latest version did not query the release API"

begin_case "cdn-dry-run-trailing-slash"
run_installer --cdn "https://mirror.example.com//" --version 0.3.19 --dry-run
assert_status 0
assert_contains "https://mirror.example.com/rpi/releases/v0.3.19/rpi-v0.3.19-x86_64-unknown-linux-gnu.tar.gz"

begin_case "latest-api-failure"
RPI_TEST_MODE=api-failure
run_installer --dry-run
assert_failure
assert_contains "could not query https://api.github.com/repos/bigfish1913/pi-rust/releases/latest"
assert_contains "Pass --version"

begin_case "latest-empty-tag"
RPI_TEST_MODE=empty-tag
run_installer --dry-run
assert_failure
assert_contains "could not determine the latest release version"
assert_contains "pass --version"

# --- full installation ------------------------------------------------------

begin_case "pinned-install"
run_installer --version 0.3.19 --dir "$INSTALL_DIR"
assert_status 0
assert_contains "Installed rpi 0.3.19 to $INSTALL_DIR/rpi"
assert_contains "rpi install rpi-tui"
assert_contains "rpi --console"
[ -x "$INSTALL_DIR/rpi" ] || fail "installed binary is not executable"
cmp -s "$FIXTURE_DIR/rpi" "$INSTALL_DIR/rpi" || fail "installed binary differs from the archive"
[ "$(request_count)" -eq 2 ] || fail "expected archive and checksum downloads, got $(request_count)"
sed -n '1p' "$RPI_TEST_LOG" | grep -q 'releases/download/v0.3.19/rpi-v0.3.19-x86_64-unknown-linux-gnu.tar.gz$' \
  || fail "wrong archive URL: $(sed -n '1p' "$RPI_TEST_LOG")"
sed -n '2p' "$RPI_TEST_LOG" | grep -q '\.tar\.gz\.sha256$' \
  || fail "wrong checksum URL: $(sed -n '2p' "$RPI_TEST_LOG")"
assert_tmp_clean

begin_case "leading-dash-install-dir"
(
  cd "$CASE_DIR"
  run_installer --version=0.3.19 --dir=-test-dir
  assert_status 0
  [ -x ./-test-dir/rpi ] || fail "missing installed executable"
  cmp -s "$FIXTURE_DIR/rpi" ./-test-dir/rpi || fail "installed binary differs from the archive"
  assert_tmp_clean
)

begin_case "latest-install-custom-dir"
run_installer --dir="$INSTALL_DIR"
assert_status 0
[ -x "$INSTALL_DIR/rpi" ] || fail "installed binary is not executable"
[ "$(request_count)" -eq 3 ] || fail "expected API, archive and checksum requests"
assert_tmp_clean

begin_case "legacy-tui-hints"
RPI_TEST_TUI=legacy
run_installer --version 0.3.19 --dir "$INSTALL_DIR"
assert_status 0
assert_contains 'rpi install rpi-tui --github pi-rust/rpi-extension'
assert_not_contains "rpi --console"

begin_case "without-tui-hints"
run_installer --version 0.3.19 --dir "$INSTALL_DIR" --without-tui
assert_status 0
assert_not_contains "rpi install rpi-tui"
assert_not_contains "rpi --console"

begin_case "checksum-mismatch-preserves-install"
RPI_TEST_MODE=mismatch
mkdir -p "$INSTALL_DIR"
printf 'existing installation\n' > "$INSTALL_DIR/rpi"
run_installer --version 0.3.19 --dir "$INSTALL_DIR"
assert_failure
assert_contains "checksum verification failed"
[ "$(cat "$INSTALL_DIR/rpi")" = "existing installation" ] || fail "checksum mismatch overwrote the existing installation"
assert_tmp_clean

begin_case "malformed-checksum"
RPI_TEST_MODE=malformed
run_installer --version 0.3.19 --dir "$INSTALL_DIR"
assert_failure
assert_contains "checksum verification failed"
[ ! -e "$INSTALL_DIR/rpi" ] || fail "malformed checksum installed a binary"

begin_case "wrong-checksum-asset"
RPI_TEST_MODE=wrong-asset
run_installer --version 0.3.19 --dir "$INSTALL_DIR"
assert_failure
assert_contains "checksum verification failed"
[ ! -e "$INSTALL_DIR/rpi" ] || fail "checksum for another asset installed a binary"

begin_case "missing-asset"
RPI_TEST_MODE=missing-asset
run_installer --version 0.3.19 --dir "$INSTALL_DIR"
assert_failure
assert_contains "could not download"
[ ! -e "$INSTALL_DIR/rpi" ] || fail "failed download installed a binary"
assert_tmp_clean

begin_case "missing-checksum-on-github-is-noted"
RPI_TEST_MODE=missing-checksum
run_installer --version 0.3.19 --dir "$INSTALL_DIR"
assert_status 0
assert_contains "no checksum published"
[ -x "$INSTALL_DIR/rpi" ] || fail "missing checksum blocked the GitHub install"

begin_case "missing-checksum-on-cdn-fails"
RPI_TEST_MODE=missing-checksum
run_installer --version 0.3.19 --dir "$INSTALL_DIR" --cdn "https://mirror.example.com"
assert_failure
assert_contains "could not download the checksum"
[ ! -e "$INSTALL_DIR/rpi" ] || fail "CDN install without checksum installed a binary"

begin_case "archive-without-binary"
RPI_TEST_ARCHIVE="$EMPTY_ARCHIVE"
RPI_TEST_ARCHIVE_HASH="$EMPTY_ARCHIVE_HASH"
run_installer --version 0.3.19 --dir "$INSTALL_DIR"
assert_failure
assert_contains "archive did not contain the rpi binary"
[ ! -e "$INSTALL_DIR/rpi" ] || fail "incomplete archive installed a binary"
assert_tmp_clean

pass
PATH="$ORIGINAL_PATH"
printf 'All POSIX installer tests passed.\n'
