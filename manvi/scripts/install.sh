#!/usr/bin/env sh
# User-friendly bootstrap installer for the MANVI CLI (`manvi`).
#
# Usage:
#   bash manvi/scripts/install.sh                    # installs `manvi` into $(go env GOBIN) or ~/go/bin
#   bash manvi/scripts/install.sh --prefix ~/.local  # installs `manvi` into ~/.local/bin
#   bash manvi/scripts/install.sh --with-components  # also installs DevCouncil's analysis suite
#   bash manvi/scripts/install.sh --dry-run          # preview actions without changing anything
#   bash manvi/scripts/install.sh --help             # show this help

set -eu

usage() {
  cat <<'EOF'
manvi installer — build and install the MANVI CLI from this checkout

Usage:
  bash manvi/scripts/install.sh [options]

Options:
  --prefix DIR         Install into DIR/bin instead of Go's default bin directory
  --with-components    Also build DevCouncil analysis components (devmap, dcstore, dcverify, dcgrep, dcredact)
  --dry-run            Print the commands that would run without modifying anything
  -h, --help           Show this help

Prerequisites:
  - Go toolchain matching root go.mod (install via https://go.dev/dl/ or `brew install go`)
  - Optional: Rust/Cargo for DevCouncil analysis components (dcstore/dcverify/dcgrep/devmap)

Next after install:
  manvi doctor         Check configuration, store reachability, and component paths
  manvi use local      Configure local models (Ollama, LM Studio, vLLM, llama.cpp, Jan)
  manvi use cloud      Configure Claude via Anthropic API
EOF
}

prefix=""
with_components=0
dry_run=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --dry-run)
      dry_run=1
      shift
      ;;
    --with-components)
      with_components=1
      shift
      ;;
    --prefix)
      shift
      if [ "$#" -eq 0 ] || [ -z "$1" ]; then
        echo "install.sh: --prefix requires a directory" >&2
        exit 2
      fi
      prefix="$1"
      shift
      ;;
    --prefix=*)
      prefix="${1#--prefix=}"
      if [ -z "$prefix" ]; then
        echo "install.sh: --prefix requires a directory" >&2
        exit 2
      fi
      shift
      ;;
    *)
      echo "install.sh: unknown option: $1 (try --help)" >&2
      exit 2
      ;;
  esac
done

case "${DRY_RUN:-}" in
  ''|0) ;;
  *) dry_run=1 ;;
esac

repo_root="$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)"

if ! command -v go >/dev/null 2>&1; then
  echo "install.sh: Go toolchain not found on PATH." >&2
  echo "Install Go (matching root go.mod) from https://go.dev/dl/ or 'brew install go', then re-run:" >&2
  echo "  bash manvi/scripts/install.sh" >&2
  exit 1
fi

go_bin_dir=""
if [ -n "$prefix" ]; then
  go_bin_dir="${prefix%/}/bin"
else
  go_bin_dir="$(go env GOBIN 2>/dev/null || true)"
  if [ -z "$go_bin_dir" ]; then
    gopath="$(go env GOPATH 2>/dev/null || true)"
    [ -n "$gopath" ] || gopath="${HOME:-.}/go"
    go_bin_dir="${gopath%%:*}/bin"
  fi
fi

if [ "$dry_run" -eq 1 ]; then
  echo "[dry-run] install dir: $go_bin_dir"
  if [ -n "$prefix" ]; then
    echo "[dry-run] GOBIN=\"$go_bin_dir\" go -C \"$repo_root\" install ./manvi/manvi/cmd/manvi"
  else
    echo "[dry-run] go -C \"$repo_root\" install ./manvi/manvi/cmd/manvi"
  fi
  if [ "$with_components" -eq 1 ]; then
    dc_installer="$repo_root/scripts/install.sh"
    if [ -n "$prefix" ]; then
      echo "[dry-run] bash \"$dc_installer\" analysis --prefix \"$prefix\""
    else
      echo "[dry-run] bash \"$dc_installer\" analysis"
    fi
  fi
  exit 0
fi

if [ -n "$prefix" ]; then
  mkdir -p "$go_bin_dir"
  echo "Installing manvi into $go_bin_dir ..."
  GOBIN="$go_bin_dir" go -C "$repo_root" install ./manvi/manvi/cmd/manvi
else
  echo "Installing manvi into $go_bin_dir ..."
  go -C "$repo_root" install ./manvi/manvi/cmd/manvi
fi

installed_bin="$go_bin_dir/manvi"
if [ ! -x "$installed_bin" ] && [ -x "${installed_bin}.exe" ]; then
  installed_bin="${installed_bin}.exe"
fi

if [ "$with_components" -eq 1 ]; then
  dc_installer="$repo_root/scripts/install.sh"
  echo "Installing DevCouncil analysis suite from $repo_root ..."
  if [ -n "$prefix" ]; then
    bash "$dc_installer" analysis --prefix "$prefix"
  else
    bash "$dc_installer" analysis
  fi
fi

echo ""
echo "Installed: $installed_bin"
"$installed_bin" --version || true

case ":${PATH:-}:" in
  *":$go_bin_dir:"*) ;;
  *)
    echo ""
    echo "Add $go_bin_dir to your PATH so shells and Waylode find 'manvi':"
    echo "  export PATH=\"$go_bin_dir:\$PATH\""
    ;;
esac

echo ""
echo "Next steps:"
echo "  1. Check components and environment:  manvi doctor"
echo "  2. Pick local or cloud mode:          manvi use local   # or: manvi use cloud"
echo "  3. Launch interactive TUI:            manvi"
