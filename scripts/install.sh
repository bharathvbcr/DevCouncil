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
# default branch is whatever was merged last)
#   cargo install --git https://github.com/bharathvbcr/DevCouncil.git --tag vX.Y.Z --locked --root ~/.local devmap-cli

set -eu

if ! command -v go >/dev/null 2>&1; then
  # Builtins only: with no Go there may be no other tool either. Resolve a
  # published release tag from release-compat.json (or verify that version.go's
  # tag actually exists locally); otherwise emit a commit-pinned --rev fallback
  # and never an unpublished --tag or stale releases/latest URL.
  script_dir="${0%/*}"
  [ "$script_dir" = "$0" ] && script_dir=.
  repo_dir="$script_dir/.."

  read_json_string() {
    rjs_file="$1"
    rjs_key="$2"
    [ -f "$rjs_file" ] || return 1
    while IFS= read -r rjs_line || [ -n "$rjs_line" ]; do
      case "$rjs_line" in
        *"\"$rjs_key\""*:*)
          rjs_rest="${rjs_line#*\"$rjs_key\"}"
          rjs_rest="${rjs_rest#*:}"
          while :; do
            case "$rjs_rest" in
              " "*|"	"*) rjs_rest="${rjs_rest#?}" ;;
              *) break ;;
            esac
          done
          case "$rjs_rest" in
            \"*)
              rjs_rest="${rjs_rest#\"}"
              printf '%s\n' "${rjs_rest%%\"*}"
              return 0
              ;;
          esac
          ;;
      esac
    done < "$rjs_file"
    return 1
  }

  is_semver_tag() {
    case "$1" in
      v[0-9]*.[0-9]*.[0-9]*)
        case "$1" in
          *[!v0-9.]*) return 1 ;;
          *) return 0 ;;
        esac
        ;;
      *) return 1 ;;
    esac
  }

  is_sha40() {
    case "$1" in
      *[!0-9a-f]*|'') return 1 ;;
    esac
    [ "${#1}" -eq 40 ]
  }

  resolve_git_dir() {
    rgd_root="$1"
    if [ -d "$rgd_root/.git" ]; then
      printf '%s\n' "$rgd_root/.git"
      return 0
    fi
    if [ -f "$rgd_root/.git" ]; then
      IFS= read -r rgd_line < "$rgd_root/.git" || return 1
      case "$rgd_line" in
        "gitdir: "*)
          rgd_path="${rgd_line#gitdir: }"
          case "$rgd_path" in
            /*) printf '%s\n' "$rgd_path" ;;
            *) printf '%s\n' "$rgd_root/$rgd_path" ;;
          esac
          return 0
          ;;
      esac
    fi
    return 1
  }

  git_tag_exists() {
    gte_root="$1"
    gte_tag="$2"
    if command -v git >/dev/null 2>&1; then
      if git -C "$gte_root" rev-parse --verify --quiet "refs/tags/$gte_tag" >/dev/null 2>&1; then
        return 0
      fi
    fi
    gte_gdir="$(resolve_git_dir "$gte_root" || true)"
    [ -n "$gte_gdir" ] || return 1
    if [ -f "$gte_gdir/refs/tags/$gte_tag" ]; then
      return 0
    fi
    if [ -f "$gte_gdir/packed-refs" ]; then
      while IFS= read -r gte_line || [ -n "$gte_line" ]; do
        case "$gte_line" in
          *" refs/tags/$gte_tag") return 0 ;;
        esac
      done < "$gte_gdir/packed-refs"
    fi
    return 1
  }

  resolve_head_sha() {
    rhs_root="$1"
    if [ -n "${DEVCOUNCIL_COMMIT_PIN:-}" ] && is_sha40 "$DEVCOUNCIL_COMMIT_PIN"; then
      printf '%s\n' "$DEVCOUNCIL_COMMIT_PIN"
      return 0
    fi
    if command -v git >/dev/null 2>&1; then
      rhs_sha="$(git -C "$rhs_root" rev-parse --verify HEAD 2>/dev/null || true)"
      if is_sha40 "$rhs_sha"; then
        printf '%s\n' "$rhs_sha"
        return 0
      fi
    fi
    rhs_gdir="$(resolve_git_dir "$rhs_root" || true)"
    [ -n "$rhs_gdir" ] && [ -f "$rhs_gdir/HEAD" ] || return 1
    IFS= read -r rhs_head < "$rhs_gdir/HEAD" || return 1
    case "$rhs_head" in
      "ref: "*)
        rhs_ref="${rhs_head#ref: }"
        if [ -f "$rhs_gdir/$rhs_ref" ]; then
          IFS= read -r rhs_sha < "$rhs_gdir/$rhs_ref" || return 1
          if is_sha40 "$rhs_sha"; then
            printf '%s\n' "$rhs_sha"
            return 0
          fi
        fi
        if [ -f "$rhs_gdir/packed-refs" ]; then
          while IFS= read -r rhs_line || [ -n "$rhs_line" ]; do
            case "$rhs_line" in
              *" $rhs_ref")
                rhs_sha="${rhs_line%% *}"
                if is_sha40 "$rhs_sha"; then
                  printf '%s\n' "$rhs_sha"
                  return 0
                fi
                ;;
            esac
          done < "$rhs_gdir/packed-refs"
        fi
        ;;
      *)
        if is_sha40 "$rhs_head"; then
          printf '%s\n' "$rhs_head"
          return 0
        fi
        ;;
    esac
    return 1
  }

  resolved_tag=""
  resolved_commit=""
  manifest_error=""
  manifest_file="${DEVCOUNCIL_RELEASE_MANIFEST:-}"
  if [ -n "$manifest_file" ]; then
    if [ ! -f "$manifest_file" ]; then
      manifest_error="DEVCOUNCIL_RELEASE_MANIFEST not found: $manifest_file"
    else
      m_tag="$(read_json_string "$manifest_file" tag || true)"
      m_commit="$(read_json_string "$manifest_file" commit || true)"
      if is_semver_tag "$m_tag" && is_sha40 "$m_commit"; then
        resolved_tag="$m_tag"
        resolved_commit="$m_commit"
      else
        manifest_error="DEVCOUNCIL_RELEASE_MANIFEST is missing a valid tag or 40-char commit: $manifest_file"
      fi
    fi
  elif [ -f "$repo_dir/release-compat.json" ]; then
    m_tag="$(read_json_string "$repo_dir/release-compat.json" tag || true)"
    m_commit="$(read_json_string "$repo_dir/release-compat.json" commit || true)"
    if is_semver_tag "$m_tag" && is_sha40 "$m_commit"; then
      resolved_tag="$m_tag"
      resolved_commit="$m_commit"
    fi
  fi

  if [ -z "$manifest_error" ] && [ -z "$resolved_tag" ]; then
    candidate_tag=""
    if [ -f "$repo_dir/backend/go_orchestrator/devcouncil/version/version.go" ]; then
      while IFS= read -r line; do
        case "$line" in
          'const Version = "'*'"')
            candidate_tag="${line#const Version = \"}"
            candidate_tag="v${candidate_tag%\"}"
            ;;
        esac
      done < "$repo_dir/backend/go_orchestrator/devcouncil/version/version.go" || :
    fi
    if is_semver_tag "$candidate_tag" && git_tag_exists "$repo_dir" "$candidate_tag"; then
      resolved_tag="$candidate_tag"
    else
      resolved_commit="$(resolve_head_sha "$repo_dir" || true)"
    fi
  fi

  echo "go is required: this script builds the DevCouncil host, and the host is the installer." >&2
  if [ -n "$manifest_error" ]; then
    echo "ERROR: $manifest_error" >&2
  elif [ -n "$resolved_tag" ]; then
    echo "Without Go, install prebuilt devmap for $resolved_tag (no toolchain): curl --proto '=https' --tlsv1.2 -LsSf https://github.com/bharathvbcr/DevCouncil/releases/download/$resolved_tag/devmap-cli-installer.sh | sh" >&2
    echo "Or build devmap alone with Cargo: cargo install --git https://github.com/bharathvbcr/DevCouncil.git --tag $resolved_tag --locked --root ~/.local devmap-cli" >&2
  elif [ -n "$resolved_commit" ]; then
    echo "No published release tag matches this checkout; build devmap pinned to commit $resolved_commit:" >&2
    echo "  cargo install --git https://github.com/bharathvbcr/DevCouncil.git --rev $resolved_commit --locked --root ~/.local devmap-cli" >&2
  else
    echo "No published release manifest or local commit SHA could be determined." >&2
    echo "Provide DEVCOUNCIL_RELEASE_MANIFEST=/path/to/release-compat.json or DEVCOUNCIL_COMMIT_PIN=<40-char-sha>." >&2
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
