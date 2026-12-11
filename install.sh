#!/usr/bin/env bash
# Install ompwire (and omp, if it is missing) with one command.
#
#   curl -fsSL https://raw.githubusercontent.com/pandudpn/ompwire/main/install.sh | bash
#
# or run it from a clone:  ./install.sh
#
# Flags:
#   --ref <main|vX.Y.Z>   what to install (default: newest release tag)
#   --no-setup            skip the interactive `ompwire setup` at the end
#   --no-omp              do not offer to install the agent
#   --no-path             leave the shell config alone
#   -h, --help            this text
#
# Environment equivalents: OMPWIRE_REF, OMPWIRE_NO_SETUP, OMPWIRE_NO_OMP,
# OMPWIRE_NO_PATH_EDIT.
set -eu

usage() {
    # static text, not a slice of $0: when this script arrives on stdin, $0 is "bash"
    cat <<'USAGE'
Install ompwire (and omp, if it is missing) with one command.

  curl -fsSL https://raw.githubusercontent.com/pandudpn/ompwire/main/install.sh | bash
  ./install.sh                                  # from a clone

Flags:
  --ref <main|vX.Y.Z>   what to install (default: newest release tag)
  --no-setup            skip the interactive `ompwire setup` at the end
  --no-omp              do not offer to install the agent
  --no-path             leave the shell config alone
  -h, --help            this text

Environment equivalents: OMPWIRE_REF, OMPWIRE_NO_SETUP, OMPWIRE_NO_OMP,
OMPWIRE_NO_PATH_EDIT.
USAGE
}

while [ $# -gt 0 ]; do
    case "$1" in
        --ref)      OMPWIRE_REF="${2:?--ref needs a value}"; shift 2 ;;
        --no-setup) OMPWIRE_NO_SETUP=1; shift ;;
        --no-omp)   OMPWIRE_NO_OMP=1; shift ;;
        --no-path)  OMPWIRE_NO_PATH_EDIT=1; shift ;;
        -h|--help)  usage; exit 0 ;;
        *) printf 'unknown argument: %s\n\n' "$1" >&2; usage >&2; exit 2 ;;
    esac
done

REPO="pandudpn/ompwire"
GIT_URL="https://github.com/${REPO}.git"
OMP_INSTALL="curl -fsSL https://omp.sh/install | sh"
BIN_DIR="${HOME}/.local/bin"

say() { printf '%s\n' "$*"; }
have() { command -v "$1" >/dev/null 2>&1; }

say "ompwire installer"

# 1. the agent comes first: the transport has nothing to drive without it
if have omp; then
    say "ok   agent: $(command -v omp)"
elif [ "${OMPWIRE_NO_OMP:-0}" = "1" ]; then
    say "--   agent missing, and OMPWIRE_NO_OMP=1 was set: continuing anyway"
else
    say "--   agent missing: omp is required before ompwire can run"
    say "     official installer: ${OMP_INSTALL}"
    if [ -t 0 ]; then
        printf '     install omp now? [Y/n]: '
        read -r answer || answer=""
        case "${answer}" in
            ""|y|Y|yes|YES) ;;
            *) say "     skipping the agent. Install omp, then re-run this script."; exit 1 ;;
        esac
    fi
    sh -lc "${OMP_INSTALL}"
    if ! have omp && [ -x "${HOME}/.local/bin/omp" ]; then
        # the installer appends ~/.local/bin to the rc files, which this shell has not read yet
        PATH="${HOME}/.local/bin:${PATH}"; export PATH
    fi
    if have omp; then
        say "ok   agent installed: $(command -v omp)"
    else
        say "--   the installer finished but omp is not on PATH yet; open a new shell and re-run"
        exit 1
    fi
fi

# 2. the binary: a release asset when this platform has one, a cargo build from the tag when it
#    does not. Both land in ~/.local/bin, so nothing later has to know which path ran.
REF="${OMPWIRE_REF:-}"
if [ -z "${REF}" ]; then
    REF=$(git ls-remote --tags --refs "${GIT_URL}" 2>/dev/null \
        | sed 's#.*refs/tags/##' | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' \
        | sort -V | tail -1)
    [ -n "${REF}" ] || REF="main"
fi

mkdir -p "${BIN_DIR}"

asset_target() {
    # the release publishes static Linux binaries; every other platform builds from source
    case "$(uname -s)" in
        Linux) ;;
        *) return 1 ;;
    esac
    case "$(uname -m)" in
        x86_64|amd64)  printf '%s\n' "x86_64-unknown-linux-musl" ;;
        aarch64|arm64) printf '%s\n' "aarch64-unknown-linux-musl" ;;
        *) return 1 ;;
    esac
}

install_asset() {
    version="$1"
    target="$2"
    name="ompwire-${version}-${target}.tar.gz"
    work=$(mktemp -d) || return 1
    if [ -n "${OMPWIRE_ASSET_DIR:-}" ]; then
        # the release workflow points this at the artifact it just built, so the smoke test runs
        # the installer before the release exists
        src="${OMPWIRE_ASSET_DIR%/}"
        cp "${src}/${name}" "${work}/${name}" || { rm -rf "${work}"; return 1; }
        cp "${src}/SHA256SUMS" "${work}/SHA256SUMS" || { rm -rf "${work}"; return 1; }
    else
        base="https://github.com/${REPO}/releases/download/v${version}"
        curl -fsSL -o "${work}/${name}" "${base}/${name}" || { rm -rf "${work}"; return 1; }
        curl -fsSL -o "${work}/SHA256SUMS" "${base}/SHA256SUMS" || { rm -rf "${work}"; return 1; }
    fi
    # the release's SHA256SUMS lists "hash  name"; a locally built one may say "./name"
    line=$(grep -F "  ${name}" "${work}/SHA256SUMS" | head -1)
    [ -n "${line}" ] || line=$(grep -F " ./${name}" "${work}/SHA256SUMS" | head -1)
    if [ -z "${line}" ]; then
        say "FAIL ${name} is not listed in SHA256SUMS"
        rm -rf "${work}"
        return 1
    fi
    if have sha256sum; then
        ( cd "${work}" && printf '%s\n' "${line}" | sha256sum -c - ) \
            || { rm -rf "${work}"; return 1; }
    elif have shasum; then
        ( cd "${work}" && printf '%s\n' "${line}" | shasum -a 256 -c - ) \
            || { rm -rf "${work}"; return 1; }
    else
        say "FAIL no sha256sum or shasum available to verify the download"
        rm -rf "${work}"
        return 1
    fi
    mkdir -p "${work}/unpack"
    tar -xzf "${work}/${name}" -C "${work}/unpack" || { rm -rf "${work}"; return 1; }
    if [ ! -x "${work}/unpack/ompwire" ]; then
        say "FAIL ${name} does not contain an ompwire binary"
        rm -rf "${work}"
        return 1
    fi
    # install next to the target and rename: a half-written binary must never be on PATH
    cp "${work}/unpack/ompwire" "${BIN_DIR}/.ompwire.new" || { rm -rf "${work}"; return 1; }
    chmod 755 "${BIN_DIR}/.ompwire.new"
    mv -f "${BIN_DIR}/.ompwire.new" "${BIN_DIR}/ompwire"
    rm -rf "${work}"
}

install_with_cargo() {
    if ! have cargo; then
        say "FAIL no prebuilt binary for $(uname -s)/$(uname -m), and cargo is not installed."
        say "     install Rust:  curl -fsSL https://sh.rustup.rs | sh"
        say "     then run this script again; it builds ompwire from ${REF}."
        return 1
    fi
    case "${REF}" in
        v[0-9]*)
            say "ok   installing ompwire ${REF} with cargo (tag)"
            cargo install --quiet --locked --force --root "${HOME}/.local" \
                --git "${GIT_URL}" --tag "${REF}" ompwire
            ;;
        *)
            say "ok   installing ompwire ${REF} with cargo (branch)"
            cargo install --quiet --locked --force --root "${HOME}/.local" \
                --git "${GIT_URL}" --branch "${REF}" ompwire
            ;;
    esac
}

case "${REF}" in
    v[0-9]*)
        version="${REF#v}"
        if target=$(asset_target); then
            if install_asset "${version}" "${target}"; then
                say "ok   installed ompwire ${REF} (${target})"
            else
                say "--   falling back to a cargo build from ${REF}"
                install_with_cargo || exit 1
            fi
        else
            say "--   no static binary for $(uname -s)/$(uname -m); building from source"
            install_with_cargo || exit 1
        fi
        ;;
    *)
        say "--   ${REF} is not a release tag; building from source with cargo"
        install_with_cargo || exit 1
        ;;
esac

# 3. the command has to be reachable now and in every future shell
case ":${PATH}:" in
    *":${BIN_DIR}:"*) ;;
    *) PATH="${BIN_DIR}:${PATH}"; export PATH ;;
esac

shell_rc() {
    # the file an interactive shell of this user will actually read
    shell_name=$(basename "${SHELL:-sh}")
    case "${shell_name}" in
        zsh)  printf '%s\n' "${ZDOTDIR:-${HOME}}/.zshrc" ;;
        bash) if [ -f "${HOME}/.bashrc" ]; then printf '%s\n' "${HOME}/.bashrc";
              else printf '%s\n' "${HOME}/.bash_profile"; fi ;;
        fish) printf '%s\n' "${HOME}/.config/fish/config.fish" ;;
        *)    printf '%s\n' "${HOME}/.profile" ;;
    esac
}

ensure_path() {
    [ "${OMPWIRE_NO_PATH_EDIT:-0}" = "1" ] && {
        say "--   OMPWIRE_NO_PATH_EDIT=1: not touching your shell config"
        return 0
    }
    rc=$(shell_rc)
    case "${rc}" in
        *config.fish) line='fish_add_path $HOME/.local/bin' ;;
        *)            line='export PATH="$HOME/.local/bin:$PATH"' ;;
    esac
    if [ -f "${rc}" ] && grep -qF '.local/bin' "${rc}" 2>/dev/null; then
        say "ok   PATH already set in ${rc}"
        return 0
    fi
    mkdir -p "$(dirname "${rc}")" 2>/dev/null || true
    {
        printf '\n# ompwire: put ~/.local/bin on PATH (added by the ompwire installer)\n'
        printf '%s\n' "${line}"
    } >> "${rc}" || {
        say "FAIL could not write ${rc}; add this line yourself:"
        say "     ${line}"
        return 1
    }
    say "ok   added ~/.local/bin to PATH in ${rc}"
}

ensure_path || true
if ! have ompwire; then
    say "FAIL ompwire was installed but the command is still not reachable."
    say "     open a new shell, then run:  ompwire setup"
    exit 1
fi

say "ok   ompwire $(ompwire -V 2>/dev/null | awk '{print $2}') at $(command -v ompwire)"
if [ "${OMPWIRE_NO_PATH_EDIT:-0}" != "1" ]; then
    say "     this shell picks it up after:  hash -r   (or open a new shell)"
fi

if [ "${OMPWIRE_NO_SETUP:-0}" = "1" ]; then
    say ""
    say "next:  ompwire setup"
    exit 0
fi

say ""
if [ -t 0 ]; then
    exec ompwire setup
fi

say "next:  ompwire setup      # terminal prompts need an interactive shell"
