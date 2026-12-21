#!/bin/sh
# Install the prebuilt `rpi` binary from GitHub Releases.
#
#   curl -fsSL --proto '=https' --proto-redir '=https' https://raw.githubusercontent.com/bigfish1913/pi-rust/main/scripts/install.sh | sh
#
# Options (pass after `sh -s --`):
#   --version <v>     Install a specific version, e.g. --version 0.3.0 (default: latest)
#   --dir <path>      Install into <path> instead of ~/.local/bin or /usr/local/bin
#   --cdn <url>       Download from a trusted HTTPS release mirror (requires curl)
#   --without-tui     Skip terminal usage tips
#   --dry-run         Print what would be downloaded, then exit
#
# If you would rather build from source, use `cargo install rpi-cli`.

set -eu

REPO="bigfish1913/pi-rust"
BIN="rpi"
VERSION=""
INSTALL_DIR=""
CDN=""
DRY_RUN=0
SHOW_TUI_HINTS=1

log() { printf '%s\n' "$*" >&2; }
die() { log "error: $*"; exit 1; }

require_option_value() {
  case "$1" in
    ''|-?*) die "$2" ;;
  esac
}

usage() {
  cat <<'EOF'
Install the prebuilt `rpi` binary from GitHub Releases.

  curl -fsSL --proto '=https' --proto-redir '=https' https://raw.githubusercontent.com/bigfish1913/pi-rust/main/scripts/install.sh | sh

Options (pass after `sh -s --`):
  --version <v>     Install a specific version, e.g. --version 0.3.0 (default: latest)
  --dir <path>      Install into <path> instead of ~/.local/bin or /usr/local/bin
  --cdn <url>       Download from a trusted HTTPS release mirror (requires curl)
  --without-tui     Skip terminal usage tips
  --dry-run         Print what would be downloaded, then exit

If you would rather build from source, use `cargo install rpi-cli`.
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      require_option_value "${2:-}" "--version requires a value"
      VERSION="$2"; shift 2 ;;
    --version=*)
      VERSION="${1#*=}"
      [ -n "${VERSION}" ] || die "--version requires a value"
      shift ;;
    --dir)
      require_option_value "${2:-}" "--dir requires a path"
      INSTALL_DIR="$2"; shift 2 ;;
    --dir=*)
      INSTALL_DIR="${1#*=}"
      [ -n "${INSTALL_DIR}" ] || die "--dir requires a path"
      shift ;;
    --cdn)
      require_option_value "${2:-}" "--cdn requires a URL"
      CDN="$2"; shift 2 ;;
    --cdn=*) CDN="${1#*=}"; [ -n "${CDN}" ] || die "--cdn requires a URL"; shift ;;
    --without-tui) SHOW_TUI_HINTS=0; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help)
      usage
      exit 0
      ;;
    *) die "unknown argument: $1" ;;
  esac
done

if [ -n "${CDN}" ]; then
  case "${CDN}" in
    *[[:space:]]*|*\?*|*\#*|*@*) die "--cdn requires an HTTPS URL without credentials, query or fragment" ;;
    https://[!/]*) ;;
    *) die "--cdn requires an HTTPS URL" ;;
  esac
  while [ "${CDN%/}" != "${CDN}" ]; do
    CDN="${CDN%/}"
  done
fi

# --- platform detection ------------------------------------------------------

os="$(uname -s)"
arch="$(uname -m)"

case "${os}" in
  Linux)
    # The release publishes separate GNU and musl binaries. Prefer the
    # runtime's own libc marker over compiler/build-host assumptions.
    linux_libc="gnu"
    if command -v ldd >/dev/null 2>&1; then
      ldd_version="$(ldd --version 2>&1 || true)"
      case "${ldd_version}" in
        *[Mm]usl*) linux_libc="musl" ;;
      esac
    else
      # Minimal musl images may not ship ldd; use their dynamic loader as a
      # fallback. Do not use this fallback when glibc's ldd is available,
      # because build toolchains may install a second libc's loader too.
      for loader in /lib/ld-musl-*.so.1 /usr/lib/ld-musl-*.so.1; do
        if [ -e "${loader}" ]; then
          linux_libc="musl"
          break
        fi
      done
    fi
    os_part="unknown-linux-${linux_libc}"
    ;;
  Darwin) os_part="apple-darwin" ;;
  MINGW*|MSYS*|CYGWIN*) os_part="pc-windows-msvc" ;;
  *) die "unsupported operating system: ${os}. Build from source with 'cargo install rpi-cli'." ;;
esac

case "${arch}" in
  x86_64|amd64) arch_part="x86_64" ;;
  aarch64|arm64) arch_part="aarch64" ;;
  *) die "unsupported architecture: ${arch}. Build from source with 'cargo install rpi-cli'." ;;
esac

# Only the combinations the release workflow actually builds.
case "${arch_part}-${os_part}" in
  x86_64-unknown-linux-gnu|x86_64-unknown-linux-musl|aarch64-unknown-linux-gnu|aarch64-apple-darwin|x86_64-apple-darwin|x86_64-pc-windows-msvc) ;;
  *) die "no prebuilt binary for ${arch_part}-${os_part}. Build from source with 'cargo install rpi-cli'." ;;
esac

target="${arch_part}-${os_part}"

# --- downloader --------------------------------------------------------------

if command -v curl >/dev/null 2>&1; then
  downloader=curl
elif [ -n "${CDN}" ]; then
  # wget cannot enforce HTTPS across all mirror redirects on supported systems.
  die "--cdn requires curl for HTTPS-only redirects"
elif command -v wget >/dev/null 2>&1; then
  downloader=wget
  case "$(wget --help 2>&1 || true)" in
    *BusyBox*) downloader=busybox-wget ;;
  esac
else
  die "neither curl nor wget is available"
fi

tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fetch_file() {
  attempt=1
  while :; do
    code=0
    case "$downloader" in
      curl)
        http_status="$(curl -fsSL --proto '=https' --proto-redir '=https' \
          --connect-timeout 15 --max-time "$3" -w '%{http_code}' -o "$2" "$1" \
          2>"${tmp}/request.log")" || code=$?
        ;;
      wget|busybox-wget)
        if [ "$downloader" = wget ]; then
          LC_ALL=C wget -t 1 -T 30 -S -O "$2" "$1" 2>"${tmp}/request.log" || code=$?
        else
          LC_ALL=C wget -T 30 -S -O "$2" "$1" 2>"${tmp}/request.log" || code=$?
        fi
        http_status="$(awk '$1 ~ /^HTTP\// { status = $2 } END { print status }' "${tmp}/request.log")"
        ;;
    esac
    case "$code:$http_status" in
      0:2??) return 0 ;;
      *:404)
        log "${downloader} failed for $1 (HTTP 404)"
        return 4 ;;
    esac

    retry=0
    case "$http_status" in
      408|429|500|502|503|504) retry=1 ;;
      ''|000|2??|3??)
        case "$downloader:$code" in
          curl:5|curl:6|curl:7|curl:18|curl:28|curl:35|curl:52|curl:55|curl:56|wget:4|busybox-wget:1) retry=1 ;;
        esac ;;
    esac
    if [ "$retry" -eq 0 ] || [ "$attempt" -eq 3 ]; then
      log "${downloader} failed for $1 (HTTP ${http_status:-unavailable}, exit ${code})"
      return 1
    fi
    sleep "$attempt"
    attempt=$((attempt + 1))
  done
}

# --- resolve version ---------------------------------------------------------

if [ -z "${VERSION}" ]; then
  latest_url="https://api.github.com/repos/${REPO}/releases/latest"
  if ! fetch_file "${latest_url}" "${tmp}/latest.json" 30; then
    die "could not query ${latest_url}. Pass --version to skip the lookup."
  fi
  VERSION="$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"v\([^"]*\)".*/\1/p' "${tmp}/latest.json" | head -n 1)"
  [ -n "${VERSION}" ] || die "could not determine the latest release version from ${latest_url}; pass --version"
fi
VERSION="${VERSION#v}"
# grep matches one line at a time; reject characters outside release tags first.
case "${VERSION}" in
  *[!0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz.+-]*)
    die "--version requires a release version such as 0.3.0 (got '${VERSION}')" ;;
esac
printf '%s' "${VERSION}" | LC_ALL=C grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$' \
  || die "--version requires a release version such as 0.3.0 (got '${VERSION}')"

if [ "${os_part}" = "pc-windows-msvc" ]; then
  asset="${BIN}-v${VERSION}-${target}.zip"
else
  asset="${BIN}-v${VERSION}-${target}.tar.gz"
fi

if [ -n "${CDN}" ]; then
  url="${CDN}/rpi/releases/v${VERSION}/${asset}"
else
  url="https://github.com/${REPO}/releases/download/v${VERSION}/${asset}"
fi

if [ "${DRY_RUN}" -eq 1 ]; then
  log "platform: ${target}"
  log "version:  ${VERSION}"
  log "url:      ${url}"
  exit 0
fi

# --- extract -----------------------------------------------------------------

log "Downloading ${asset}"
fetch_file "${url}" "${tmp}/${asset}" 300 || die "could not download ${url}"

case "${asset}" in
  *.zip) command -v unzip >/dev/null 2>&1 || die "unzip is required to install on Windows" ;;
  *) if ! command -v tar >/dev/null 2>&1; then die "tar is required"; fi ;;
esac

if fetch_file "${url}.sha256" "${tmp}/${asset}.sha256" 30; then
  expected="$(awk -v asset="${asset}" '$2 == asset || $2 == "*" asset { print $1; exit }' "${tmp}/${asset}.sha256")"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum <"${tmp}/${asset}")" || die "could not compute archive checksum"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 <"${tmp}/${asset}")" || die "could not compute archive checksum"
  else
    die "sha256sum or shasum is required to verify the archive"
  fi
  [ "${expected}" = "${actual%% *}" ] || die "checksum verification failed for ${asset}"
elif [ "$?" -eq 4 ] && [ -z "${CDN}" ]; then
  log "note: no checksum published for ${asset}; skipping verification"
else
  die "could not download the checksum at ${url}.sha256"
fi

if [ "${os_part}" = "pc-windows-msvc" ]; then
  ( cd "${tmp}" && unzip -q "${asset}" )
else
  ( cd "${tmp}" && tar -xzf "${asset}" )
fi

src="${tmp}/${BIN}"
[ -f "${src}" ] || src="${tmp}/${BIN}.exe"
[ -f "${src}" ] || die "archive did not contain the ${BIN} binary"

# --- install -----------------------------------------------------------------

if [ -z "${INSTALL_DIR}" ]; then
  if [ -w /usr/local/bin ] 2>/dev/null; then
    INSTALL_DIR="/usr/local/bin"
  else
    INSTALL_DIR="${HOME}/.local/bin"
  fi
fi
# A literal --dir=-name is a relative path, even for utilities that parse options.
case "${INSTALL_DIR}" in
  -*) INSTALL_DIR="./${INSTALL_DIR}" ;;
esac
mkdir -p "${INSTALL_DIR}"

dest="${INSTALL_DIR}/${BIN}"
if [ "${os_part}" = "pc-windows-msvc" ]; then
  dest="${dest}.exe"
fi

if command -v install >/dev/null 2>&1; then
  install -m 755 "${src}" "${dest}"
else
  cp "${src}" "${dest}"
  chmod 755 "${dest}" 2>/dev/null || true
fi

log "Installed ${BIN} ${VERSION} to ${dest}"

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    log ""
    log "Note: ${INSTALL_DIR} is not on your PATH. Add it with:"
    log "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac

"${dest}" --version >&2 2>/dev/null || true

# Only advertise commands supported by the installed host.
if [ "$SHOW_TUI_HINTS" -eq 1 ] && install_help=$("${dest}" install --help 2>/dev/null); then
  case "$install_help" in
    *'rpi install rpi-tui '*) log 'Run "rpi" to open the TUI. To try the recommended extension, run "rpi install rpi-tui", then "rpi".' ;;
    *'--github <owner/repo>'*) log 'To install the recommended TUI extension, run "rpi install rpi-tui --github pi-rust/rpi-extension". Then run "rpi --tui".' ;;
  esac
  case "$install_help" in
    *'rpi --console'*) log 'For simple line-by-line chat, run "rpi --console".' ;;
  esac
fi
