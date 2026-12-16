#!/usr/bin/env bash
# whisrs installer — downloads the latest prebuilt release tarball and runs setup.
#
# For end-user installs and updates. To build from a local checkout, see
# scripts/dev-install.sh; to build from source elsewhere, use
# `cargo install whisrs --locked` or the `whisrs-git` AUR package.
#
# Usage:
#   curl -sSf https://y0sif.github.io/whisrs/install.sh | bash
#   curl -sSf https://raw.githubusercontent.com/y0sif/whisrs/main/install.sh | bash
#   ./install.sh
#
# Environment:
#   WHISRS_VERSION=v0.2.1    Pin to a specific tag (default: latest)
#   WHISRS_MINIMAL=1         Use the minimal build (cloud-only, no offline models;
#                            still includes the tray icon, overlay, recordings and
#                            MCP server). Chosen automatically on a CPU without
#                            AVX2 (x86_64) or dotprod (aarch64)

set -euo pipefail

# Colors.
GREEN='\033[32m'
YELLOW='\033[33m'
RED='\033[31m'
BOLD='\033[1m'
RESET='\033[0m'

info()  { echo -e "  ${GREEN}${BOLD}$1${RESET} $2"; }
warn()  { echo -e "  ${YELLOW}$1${RESET}"; }
error() { echo -e "  ${RED}$1${RESET}"; }
step()  { echo -e "\n${BOLD}[$1/$TOTAL] $2${RESET}"; }

TOTAL=5

echo -e "\n${BOLD}whisrs installer${RESET} — voice-to-text dictation for Linux\n"

# ── Detect architecture ─────────────────────────────────────────────────

case "$(uname -m)" in
    x86_64)         ARCH="x86_64" ;;
    aarch64|arm64)  ARCH="aarch64" ;;
    *)
        error "Unsupported architecture: $(uname -m)"
        echo "  Prebuilt tarballs are published for x86_64 and aarch64 only."
        echo "  To build from source on this arch:"
        echo ""
        echo "    cargo install whisrs --locked"
        echo ""
        echo "  See https://github.com/y0sif/whisrs#installation for system deps."
        exit 1
        ;;
esac

# ── Step 1: Install runtime dependencies ────────────────────────────────

step 1 "Checking system dependencies..."

if [ -e /etc/NIXOS ]; then
    # NixOS has no FHS loader or library dirs, so the prebuilt binaries cannot
    # run there; the flake builds whisrs against the Nix store instead.
    info "Detected:" "NixOS"
    error "The prebuilt binaries do not run on NixOS. Install whisrs with Nix instead:"
    echo ""
    echo "    nix --extra-experimental-features 'nix-command flakes' profile install github:y0sif/whisrs"
    echo ""
    echo "  Then run: whisrs setup"
    exit 1

elif command -v pacman &>/dev/null; then
    info "Detected:" "Arch Linux"
    needed=()
    for pkg in alsa-lib libxkbcommon ca-certificates curl tar; do
        if ! pacman -Qi "$pkg" &>/dev/null; then
            needed+=("$pkg")
        fi
    done
    if [ ${#needed[@]} -gt 0 ]; then
        echo "  Installing: ${needed[*]}"
        sudo pacman -S --needed --noconfirm "${needed[@]}"
    else
        echo "  All runtime libraries already installed."
    fi

elif command -v apt-get &>/dev/null; then
    info "Detected:" "Debian/Ubuntu"
    needed=()
    alsa_pkg="libasound2"
    if ! apt-cache policy "$alsa_pkg" 2>/dev/null | grep -q 'Candidate: [^(]'; then
        alsa_pkg="libasound2t64"
    fi
    for pkg in "$alsa_pkg" libxkbcommon0 ca-certificates curl tar; do
        if ! dpkg -s "$pkg" &>/dev/null 2>&1; then
            needed+=("$pkg")
        fi
    done
    if [ ${#needed[@]} -gt 0 ]; then
        echo "  Installing: ${needed[*]}"
        sudo apt-get update -qq
        sudo apt-get install -y -qq "${needed[@]}"
    else
        echo "  All runtime libraries already installed."
    fi

elif command -v dnf &>/dev/null; then
    info "Detected:" "Fedora/RHEL"
    needed=()
    for pkg in alsa-lib libxkbcommon ca-certificates curl tar; do
        if ! rpm -q "$pkg" &>/dev/null 2>&1; then
            needed+=("$pkg")
        fi
    done
    if [ ${#needed[@]} -gt 0 ]; then
        echo "  Installing: ${needed[*]}"
        sudo dnf install -y "${needed[@]}"
    else
        echo "  All runtime libraries already installed."
    fi

elif command -v zypper &>/dev/null; then
    info "Detected:" "openSUSE"
    sudo zypper install -y alsa libxkbcommon0 ca-certificates curl tar

else
    # No known package manager: carry on when what the prebuilt binaries need
    # is already installed. ldconfig sits in /sbin, off a normal user's PATH
    # on some distros; without it, look in the usual lib dirs.
    ld_cache=""
    for ldconfig in ldconfig /sbin/ldconfig /usr/sbin/ldconfig; do
        if command -v "$ldconfig" &>/dev/null; then
            ld_cache=$("$ldconfig" -p 2>/dev/null || true)
            break
        fi
    done
    have_lib() {
        if [ -n "$ld_cache" ]; then
            [[ "$ld_cache" == *"$1 ("* ]]
            return
        fi
        for dir in /lib64 /usr/lib64 /lib /usr/lib /lib/*-linux-gnu /usr/lib/*-linux-gnu; do
            [ -e "$dir/$1" ] && return 0
        done
        return 1
    }
    missing=()
    have_lib libc.so.6 || missing+=("libc.so.6 (glibc: the prebuilt binaries do not run on musl)")
    have_lib libasound.so.2 || missing+=("libasound.so.2 (alsa-lib)")
    have_lib libxkbcommon.so.0 || missing+=("libxkbcommon.so.0 (libxkbcommon)")
    have_lib libstdc++.so.6 || missing+=("libstdc++.so.6 (gcc's libstdc++)")
    for cmd in curl tar sudo; do
        command -v "$cmd" &>/dev/null || missing+=("$cmd")
    done
    if [ ${#missing[@]} -gt 0 ]; then
        error "No known package manager, and these are missing:"
        for item in "${missing[@]}"; do
            echo "    $item"
        done
        echo "  Install them with your package manager and re-run this script."
        exit 1
    fi
    info "Detected:" "no known package manager; the needed libraries are present"
fi

# ── Step 2: Resolve the release tag ─────────────────────────────────────

step 2 "Resolving release tag..."

if [ -n "${WHISRS_VERSION:-}" ]; then
    TAG="$WHISRS_VERSION"
    info "Pinned:" "$TAG (WHISRS_VERSION)"
else
    # Follow the /releases/latest redirect to the canonical tag URL, then
    # extract the trailing tag name. No GitHub API token or jq required.
    TAG=$(curl -sSL -o /dev/null -w '%{url_effective}' \
        "https://github.com/y0sif/whisrs/releases/latest" \
        | sed 's|.*/tag/||' | tr -d '[:space:]')

    if [ -z "$TAG" ] || [ "$TAG" = "latest" ]; then
        error "Could not resolve the latest release tag."
        echo "  Set WHISRS_VERSION=v0.2.1 (or similar) and re-run."
        exit 1
    fi
    info "Latest:" "$TAG"
fi

# ── Step 3: Download and extract the tarball ────────────────────────────

step 3 "Downloading prebuilt tarball..."

# The full build's offline models (whisper.cpp in whisrsd, transcribe.cpp in
# whisrs-engine) need AVX2 on x86_64 and dotprod on aarch64; without it, they
# crash as soon as they load a local model.
case "$ARCH" in
    x86_64)  CPU_FLAG="avx2"    CPU_NAME="AVX2" ;;
    aarch64) CPU_FLAG="asimddp" CPU_NAME="dotprod (ARMv8.2)" ;;
esac
cpu_lacks_floor() {
    [ -r /proc/cpuinfo ] && ! grep -qw "$CPU_FLAG" /proc/cpuinfo
}

if [ "${WHISRS_MINIMAL:-}" = "1" ]; then
    ARTIFACT="whisrs-linux-${ARCH}-minimal.tar.gz"
    info "Variant:" "minimal (cloud backends only)"
elif cpu_lacks_floor; then
    ARTIFACT="whisrs-linux-${ARCH}-minimal.tar.gz"
    warn "This CPU has no ${CPU_NAME}, which the full build's offline models need."
    echo "  For offline models, build from source: cargo install whisrs --locked"
    info "Variant:" "minimal (cloud backends only)"
else
    ARTIFACT="whisrs-linux-${ARCH}.tar.gz"
    info "Variant:" "full (with offline models)"
fi

URL="https://github.com/y0sif/whisrs/releases/download/${TAG}/${ARTIFACT}"
info "URL:" "$URL"

TMPDIR=$(mktemp -d)
trap 'rm -rf "$TMPDIR"' EXIT

if ! curl -fsSL -o "$TMPDIR/whisrs.tar.gz" "$URL"; then
    error "Download failed."
    echo "  Check that release ${TAG} has artifact ${ARTIFACT}:"
    echo "    https://github.com/y0sif/whisrs/releases/tag/${TAG}"
    exit 1
fi

tar xzf "$TMPDIR/whisrs.tar.gz" -C "$TMPDIR"

if [ ! -x "$TMPDIR/whisrs" ] || [ ! -x "$TMPDIR/whisrsd" ]; then
    error "Extracted tarball is missing the expected binaries."
    exit 1
fi

# ── Step 4: Install binaries and restart any running daemon ─────────────

step 4 "Installing binaries..."

sudo install -Dm755 "$TMPDIR/whisrs"  /usr/local/bin/whisrs
sudo install -Dm755 "$TMPDIR/whisrsd" /usr/local/bin/whisrsd
info "Installed:" "/usr/local/bin/whisrs"
info "Installed:" "/usr/local/bin/whisrsd"
# whisrsd runs the transcribe.cpp models in whisrs-engine, found beside it.
# A build without one (the minimal build, or an older release): remove the
# one an earlier install left, which comes from another build.
if [ -x "$TMPDIR/whisrs-engine" ]; then
    sudo install -Dm755 "$TMPDIR/whisrs-engine" /usr/local/bin/whisrs-engine
    info "Installed:" "/usr/local/bin/whisrs-engine"
elif [ -e /usr/local/bin/whisrs-engine ]; then
    sudo rm -f /usr/local/bin/whisrs-engine
    info "Removed:" "/usr/local/bin/whisrs-engine (this build has none)"
fi

# True when a whisrs user service is active under systemd or OpenRC.
service_is_active() {
    systemctl --user is-active whisrs.service &>/dev/null && return 0
    rc-service --user whisrs status &>/dev/null && return 0
    return 1
}

if service_is_active; then
    info "Restarting:" "running daemon (whisrs restart)"
    /usr/local/bin/whisrs restart || true
elif pgrep -x whisrsd &>/dev/null; then
    warn "whisrsd is running but not under a service manager."
    echo "  Restart it manually: pkill whisrsd; sleep 0.2; whisrsd &"
else
    echo "  No running daemon — it will start after setup."
fi

# ── Step 5: Run interactive setup ───────────────────────────────────────

step 5 "Running whisrs setup..."

echo ""
# Setup is a full-screen TUI and needs the terminal on stdin; under
# `curl | bash` stdin is the pipe, so it reads the terminal instead.
if [ -t 1 ] && (exec </dev/tty) 2>/dev/null; then
    /usr/local/bin/whisrs setup </dev/tty
else
    warn "No terminal to run setup in."
    echo "  Run it yourself: whisrs setup"
fi

if service_is_active; then
    /usr/local/bin/whisrs restart || true
    info "Daemon restarted" "with new config."
fi

echo -e "\n${GREEN}${BOLD}Installation complete!${RESET}\n"
