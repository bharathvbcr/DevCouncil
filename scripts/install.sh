#!/usr/bin/env sh
# First-time bootstrap for DevCouncil.
#
# `devcouncil install` is the installer. This script only gets it running on
# a machine with no host yet: it builds cmd/dcinstall — the same install code,
# without the Gusset engine the host links — into a temporary directory and
# runs it with the same arguments (uninstall when --uninstall is among them).
# Every preset, flag and health check belongs to that command; `--help`
# prints them.
#
#   bash scripts/install.sh                          # host + every analysis binary
#   bash scripts/install.sh --only=devmap            # one component, no host
#   bash scripts/install.sh analysis --prefix /usr/local
#   bash scripts/install.sh --uninstall dcgrep --yes
#   bash scripts/install.sh --help
#
# Without Go, devmap alone installs with (pinned to a release tag; the
# default branch is whatever was merged last). Run without Go, this script
# prints the command for this checkout: its tag, or its commit if untagged.
#   cargo install --git https://github.com/bharathvbcr/DevCouncil.git --tag vX.Y.Z --locked --root ~/.local devmap-cli

set -eu

if ! command -v go >/dev/null 2>&1; then
  # Builtins only: with no Go there may be no other tool either, git included,
  # so the refs are read from the git directory as files.
  script_dir="${0%/*}"
  [ "$script_dir" = "$0" ] && script_dir=.
  checkout="$script_dir/.."

  # A linked worktree and a submodule have a .git file naming the directory.
  git_dir=
  if [ -d "$checkout/.git" ]; then
    git_dir="$checkout/.git"
  elif [ -f "$checkout/.git" ]; then
    line=
    IFS= read -r line < "$checkout/.git" || :
    case "$line" in
      'gitdir: '/*|'gitdir: '[A-Za-z]:*) git_dir="${line#gitdir: }" ;;
      'gitdir: '*) git_dir="$checkout/${line#gitdir: }" ;;
    esac
  fi
  # A linked worktree has its own HEAD; branches and tags are in the common
  # directory it names.
  refs_dir="$git_dir"
  if [ -n "$git_dir" ] && [ -f "$git_dir/commondir" ]; then
    line=
    IFS= read -r line < "$git_dir/commondir" || :
    case "$line" in
      /*|[A-Za-z]:*) refs_dir="$line" ;;
      ?*) refs_dir="$git_dir/$line" ;;
    esac
  fi

  # Sets $ref_sha to what the ref named $1 holds, or to nothing.
  read_ref() {
    ref_sha=
    [ -n "$refs_dir" ] || return 0
    if [ -f "$refs_dir/$1" ]; then
      IFS= read -r ref_sha < "$refs_dir/$1" || :
    elif [ -f "$refs_dir/packed-refs" ]; then
      while read -r packed_sha packed_name; do
        if [ "$packed_name" = "$1" ]; then
          ref_sha="$packed_sha"
          break
        fi
      done < "$refs_dir/packed-refs" || :
    fi
  }

  # The tag is this checkout's release — the constant the release gate holds
  # package.json, Cargo.toml and the vX.Y.Z tag to. That constant is raised
  # before the tag is pushed, so the tag is named only if this clone has it.
  tag=
  version_file="$checkout/backend/go_orchestrator/devcouncil/version/version.go"
  if [ -f "$version_file" ]; then
    while IFS= read -r line; do
      case "$line" in
        'const Version = "'*'"') tag="${line#const Version = \"}"; tag="v${tag%\"}" ;;
      esac
    done < "$version_file" || :
  fi
  if [ -n "$tag" ]; then
    read_ref "refs/tags/$tag"
    [ -n "$ref_sha" ] || tag=
  fi

  commit=
  if [ -z "$tag" ] && [ -n "$git_dir" ] && [ -f "$git_dir/HEAD" ]; then
    IFS= read -r commit < "$git_dir/HEAD" || :
    case "$commit" in
      'ref: '*) read_ref "${commit#ref: }"; commit="$ref_sha" ;;
    esac
    case "$commit" in
      *[!0-9a-f]*) commit= ;;
    esac
    [ "${#commit}" -eq 40 ] || commit=
  fi

  repo_url=https://github.com/bharathvbcr/DevCouncil
  echo "go is required: this script builds the DevCouncil host, and the host is the installer." >&2
  if [ -n "$tag" ]; then
    echo "Without Go, install prebuilt devmap (no toolchain): curl --proto '=https' --tlsv1.2 -LsSf $repo_url/releases/download/$tag/devmap-cli-installer.sh | sh" >&2
    echo "Or build devmap alone with Cargo: cargo install --git $repo_url.git --tag $tag --locked --root ~/.local devmap-cli" >&2
  elif [ -n "$commit" ]; then
    echo "This clone has no tag for its version, so there may be no release of it to download." >&2
    echo "Without Go, build devmap alone from this commit with Cargo (the commit must be on GitHub): cargo install --git $repo_url.git --rev $commit --locked --root ~/.local devmap-cli" >&2
  else
    echo "This copy names no release tag or commit to pin to. Pick a tag from $repo_url/tags." >&2
    echo "Without Go, build devmap alone with Cargo: cargo install --git $repo_url.git --tag vX.Y.Z --locked --root ~/.local devmap-cli" >&2
  fi
  exit 1
fi

repo_root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"

verb=install
for arg do
  shift
  if [ "$arg" = --uninstall ]; then
    verb=uninstall
  else
    set -- "$@" "$arg"
  fi
done

# DRY_RUN=1 is how the scripts this replaced were asked to touch nothing.
# Dropping it would turn a rehearsal into a real install.
case "${DRY_RUN:-}" in
  ''|0) ;;
  *) set -- "$@" --dry-run ;;
esac

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# dcinstall is `devcouncil install` without what the host links, so a first
# install — devmap alone, above all — needs Go but not the Gusset checkout.
go -C "$repo_root/backend/go_orchestrator" build -o "$tmp/dcinstall" ./cmd/dcinstall

status=0
DEVCOUNCIL_ROOT="$repo_root" "$tmp/dcinstall" "$verb" "$@" || status=$?
exit "$status"
