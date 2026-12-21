#!/usr/bin/env sh
# Basejump one-line installer for macOS (Apple Silicon) and Linux (x86_64).
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/jparavisini/basejump/main/install.sh | sh
#   BASEJUMP_VERSION=v0.1.0 curl -fsSL https://raw.githubusercontent.com/jparavisini/basejump/main/install.sh | sh

set -eu

REPO="jparavisini/basejump"
RAW_BASE="https://raw.githubusercontent.com/${REPO}"
API_LATEST="https://api.github.com/repos/${REPO}/releases/latest"

# Sovereign Nocturnal ANSI accents (disabled when not a TTY)
if [ -t 1 ]; then
    AMBER='\033[1;33m'
    CYAN='\033[1;36m'
    DIM='\033[2m'
    RED='\033[1;31m'
    RESET='\033[0m'
else
    AMBER=''
    CYAN=''
    DIM=''
    RED=''
    RESET=''
fi

info()  { printf "${CYAN}▸${RESET} %s\n" "$1"; }
ok()    { printf "${AMBER}✓${RESET} %s\n" "$1"; }
err()   { printf "${RED}✗${RESET} %s\n" "$1" >&2; exit 1; }

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || err "Required tool '$1' not found in PATH."
}

verify_sha256() {
    file="$1"
    expected="$2"
    if command -v shasum >/dev/null 2>&1; then
        actual="$(shasum -a 256 "$file" | awk '{print $1}')"
    elif command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum "$file" | awk '{print $1}')"
    else
        info "shasum/sha256sum not found — skipping checksum verification."
        return 0
    fi
    if [ "$actual" != "$expected" ]; then
        err "Checksum mismatch for $(basename "$file")! Expected ${expected}, got ${actual}."
    fi
    ok "Verified SHA256 checksum."
}

main() {
    need_cmd curl

    OS="$(uname -s)"
    ARCH="$(uname -m)"

    case "$OS" in
        Darwin)
            [ "$ARCH" = "arm64" ] || err "Prebuilt macOS binaries currently target Apple Silicon (arm64). On Intel Macs, build from source with 'make app'."
            PLATFORM="macos-arm64"
            ;;
        Linux)
            [ "$ARCH" = "x86_64" ] || err "Prebuilt Linux binaries currently target x86_64. On ${ARCH}, build from source with 'make linux'."
            PLATFORM="linux-x86_64"
            ;;
        *)
            err "Unsupported OS: ${OS}. Basejump supports macOS and Linux."
            ;;
    esac

    printf "\n${AMBER}BASEJUMP${RESET} ${DIM}— local-first desktop voice & Computer Use Agent${RESET}\n\n"

    if [ -n "${BASEJUMP_VERSION:-}" ]; then
        TAG="$BASEJUMP_VERSION"
    else
        info "Fetching latest release from github.com/${REPO}..."
        TAG="$(curl -fsSL "$API_LATEST" | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
        [ -n "$TAG" ] || err "Could not resolve latest release tag. Set BASEJUMP_VERSION=vX.Y.Z or check https://github.com/${REPO}/releases."
    fi

    if [ "$PLATFORM" = "macos-arm64" ]; then
        ASSET="Basejump-${TAG}-macos-arm64.zip"
    else
        ASSET="basejump-${TAG}-linux-x86_64.tar.gz"
    fi

    DL_BASE="https://github.com/${REPO}/releases/download/${TAG}"
    TMP_DIR="$(mktemp -d)"
    trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

    info "Downloading ${ASSET} (${TAG})..."
    curl -fL --progress-bar "${DL_BASE}/${ASSET}" -o "${TMP_DIR}/${ASSET}"

    if curl -fsSL "${DL_BASE}/checksums-sha256.txt" -o "${TMP_DIR}/checksums-sha256.txt" 2>/dev/null; then
        EXPECTED="$(awk -v f="$ASSET" '$2 == f || $2 == "*"f {print $1; exit}' "${TMP_DIR}/checksums-sha256.txt")"
        if [ -n "$EXPECTED" ]; then
            verify_sha256 "${TMP_DIR}/${ASSET}" "$EXPECTED"
        fi
    fi

    BIN_DIR="${BASEJUMP_BIN_DIR:-${HOME}/.local/bin}"
    mkdir -p "$BIN_DIR"

    if [ "$PLATFORM" = "macos-arm64" ]; then
        need_cmd ditto
        APP_DIR="${BASEJUMP_APP_DIR:-/Applications}"
        if [ ! -w "$APP_DIR" ]; then
            APP_DIR="${HOME}/Applications"
            mkdir -p "$APP_DIR"
        fi
        info "Installing Basejump.app into ${APP_DIR}..."
        ditto -xk "${TMP_DIR}/${ASSET}" "${TMP_DIR}/extracted"
        rm -rf "${APP_DIR}/Basejump.app"
        mv "${TMP_DIR}/extracted/Basejump.app" "${APP_DIR}/Basejump.app"
        xattr -dr com.apple.quarantine "${APP_DIR}/Basejump.app" 2>/dev/null || true
        ln -sf "${APP_DIR}/Basejump.app/Contents/MacOS/basejump" "${BIN_DIR}/basejump"
        ok "Installed ${APP_DIR}/Basejump.app"
        ok "Linked CLI: ${BIN_DIR}/basejump"
    else
        need_cmd tar
        info "Extracting basejump binary into ${BIN_DIR}..."
        tar -xzf "${TMP_DIR}/${ASSET}" -C "${TMP_DIR}"
        install -m 755 "${TMP_DIR}/basejump-${TAG}/basejump" "${BIN_DIR}/basejump"
        ok "Installed ${BIN_DIR}/basejump"
    fi

    # Scaffold starter ~/.config/basejump/config.toml (never overwrite existing config!)
    CFG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/basejump"
    CFG_PATH="${CFG_DIR}/config.toml"
    if [ ! -f "$CFG_PATH" ]; then
        mkdir -p "$CFG_DIR"
        info "Creating starter config at ${CFG_PATH} (defaults to local Ollama)..."
        if [ "$PLATFORM" = "linux-x86_64" ] && [ -f "${TMP_DIR}/basejump-${TAG}/config.example.toml" ]; then
            cp "${TMP_DIR}/basejump-${TAG}/config.example.toml" "$CFG_PATH"
        else
            curl -fsSL "${RAW_BASE}/${TAG}/config.example.toml" -o "$CFG_PATH"
        fi
        chmod 600 "$CFG_PATH"
        ok "Created ${CFG_PATH} (chmod 600)"
    else
        info "Keeping existing config at ${CFG_PATH}"
    fi

    # Scaffold starter ~/brain (never overwrite existing brain!)
    BRAIN_DIR="${HOME}/brain"
    if [ ! -d "$BRAIN_DIR" ]; then
        info "Scaffolding starter Markdown brain at ${BRAIN_DIR}..."
        mkdir -p "${BRAIN_DIR}/apps" "${BRAIN_DIR}/skills/cua-driver" "${BRAIN_DIR}/skills/skill-creator" "${BRAIN_DIR}/memory" "${BRAIN_DIR}/sessions"
        if [ "$PLATFORM" = "linux-x86_64" ] && [ -d "${TMP_DIR}/basejump-${TAG}/brain.example" ]; then
            cp -R "${TMP_DIR}/basejump-${TAG}/brain.example/." "${BRAIN_DIR}/"
        else
            for f in SOUL.md USER.md MEMORY.md apps/browser.md skills/cua-driver/SKILL.md skills/skill-creator/SKILL.md; do
                curl -fsSL "${RAW_BASE}/${TAG}/brain.example/${f}" -o "${BRAIN_DIR}/${f}" 2>/dev/null || true
            done
        fi
        ok "Created starter brain at ${BRAIN_DIR}"
    else
        info "Keeping existing brain at ${BRAIN_DIR}"
    fi

    printf "\n${AMBER}Ready to jump!${RESET}\n"
    printf "  1. Pick a model in ${CYAN}%s${RESET}:\n" "$CFG_PATH"
    printf "     ${DIM}• Local Ollama (default):${RESET}  ollama pull qwen2.5vl:7b\n"
    printf "     ${DIM}• OpenAI / OpenRouter:${RESET}     uncomment Option B + export OPENAI_API_KEY\n"
    printf "     ${DIM}• Tailscale / LAN server:${RESET}  uncomment Option C\n"
    printf "  2. Validate config:\n"
    printf "     ${CYAN}%s/basejump check-config${RESET}\n" "$BIN_DIR"
    if [ "$PLATFORM" = "macos-arm64" ]; then
        printf "  3. Launch Basejump:\n"
        printf "     ${CYAN}open %s/Basejump.app${RESET}  ${DIM}(press Opt+Space for Command Bar, Esc Esc to abort)${RESET}\n\n" "$APP_DIR"
    else
        printf "  3. Run a task:\n"
        printf "     ${CYAN}%s/basejump run \"Open Firefox and check the weather\"${RESET}\n\n" "$BIN_DIR"
    fi

    case ":${PATH}:" in
        *":${BIN_DIR}:"*) ;;
        *)
            printf "${DIM}Note: add %s to your PATH to run 'basejump' directly.${RESET}\n\n" "$BIN_DIR"
            ;;
    esac
}

main "$@"
