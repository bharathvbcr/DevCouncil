#!/usr/bin/env bash
# Refuse to release a commit whose required CI workflows have not passed.
#
# A tag push builds whatever commit it names. Without a pre-build gate, a red
# or untested commit on main could still ship release binaries. This script
# queries GitHub Actions for completed, successful runs at exactly
# RELEASE_COMMIT:
#   - ci.yml is always required.
#   - Path-filtered workflows (rust.yml, analysis-plane.yml) are required when
#     they ran on RELEASE_COMMIT or when RELEASE_COMMIT modifies any file
#     matching their push.paths filter. Commits touching only docs or release
#     notes skip unaffected path-filtered workflows instead of false-failing.
#
# Fails closed on malformed commit SHAs, GitHub API errors, or missing git
# parent history when evaluating path filters.
#
# Needs GH_TOKEN and GH_REPO (the job grants actions: read). Prints the
# accepted ci.yml run URL on stdout and writes run_url to GITHUB_OUTPUT.
set -euo pipefail

: "${RELEASE_COMMIT:?RELEASE_COMMIT is required}"
: "${GH_REPO:?GH_REPO is required}"

if [[ ! "$RELEASE_COMMIT" =~ ^[0-9a-f]{40}$ ]]; then
  echo "RELEASE_COMMIT is not a full 40-character lowercase hex commit id: $RELEASE_COMMIT" >&2
  exit 1
fi

if [[ ! "$GH_REPO" =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]]; then
  echo "GH_REPO is not a valid owner/repo slug: $GH_REPO" >&2
  exit 1
fi

REPO_ROOT="${REPO_ROOT:-$PWD}"
WORKFLOW_DIR="${WORKFLOW_DIR:-${REPO_ROOT}/.github/workflows}"

# Query GitHub Actions for runs of $1 at RELEASE_COMMIT.
# Sets LAST_URL (empty if no successful completed run) and LAST_SEEN (total runs).
query_workflow_runs() {
  local wf="$1"
  local runs id sha status conclusion run_url

  runs="$(gh run list --repo "$GH_REPO" --workflow "$wf" --commit "$RELEASE_COMMIT" --limit 50 \
    --json databaseId,headSha,status,conclusion,url \
    --jq '.[] | [.databaseId, .headSha, .status, .conclusion, .url] | @tsv')" || {
    echo "could not list ${wf} runs for ${RELEASE_COMMIT}; refusing release" >&2
    exit 1
  }

  LAST_URL=""
  LAST_SEEN=0
  while IFS=$'\t' read -r id sha status conclusion run_url; do
    [[ -z "${id:-}" ]] && continue
    LAST_SEEN=$((LAST_SEEN + 1))
    if [[ "$sha" == "$RELEASE_COMMIT" && "$status" == "completed" && "$conclusion" == "success" ]]; then
      LAST_URL="$run_url"
      break
    fi
  done <<< "$runs"
}

# Check whether RELEASE_COMMIT touches any path matched by $1's push.paths filter.
# Exits 0 if applicable (commit touches a matching path or workflow has no paths filter),
# exits 1 if provably not applicable (no changed file matches push.paths),
# exits 2 on error (fail closed).
workflow_applies_to_commit() {
  local wf="$1"
  local wf_path="${WORKFLOW_DIR}/${wf}"

  if [[ ! -f "$wf_path" ]]; then
    echo "workflow file not found: ${wf_path}; refusing to skip ${wf}" >&2
    return 2
  fi

  if ! git -C "$REPO_ROOT" rev-parse --verify --quiet "${RELEASE_COMMIT}^{commit}" >/dev/null; then
    echo "commit ${RELEASE_COMMIT} not found in local repository; refusing to skip ${wf}" >&2
    return 2
  fi

  if ! git -C "$REPO_ROOT" rev-parse --verify --quiet "${RELEASE_COMMIT}^" >/dev/null; then
    echo "parent of ${RELEASE_COMMIT} is unavailable (shallow checkout?); refusing to skip ${wf}" >&2
    return 2
  fi

  local changed_files
  if ! changed_files="$(git -C "$REPO_ROOT" diff-tree --no-commit-id --name-only -r -m --first-parent "$RELEASE_COMMIT")"; then
    echo "could not list changed files for ${RELEASE_COMMIT}; refusing to skip ${wf}" >&2
    return 2
  fi

  local status=0
  CHANGED_FILES="$changed_files" node -e '
const fs = require("node:fs");
const wfPath = process.argv[1];
const changed = (process.env.CHANGED_FILES || "").split(/\r?\n/).filter(Boolean);
const yaml = fs.readFileSync(wfPath, "utf8");
const jobsAt = yaml.search(/^jobs\s*:/m);
const head = jobsAt === -1 ? yaml : yaml.slice(0, jobsAt);

// Extract push.paths globs only.
const lines = head.split(/\r?\n/);
let inPush = false;
let inPaths = false;
let hasPushPaths = false;
const globs = [];
for (const line of lines) {
  if (/^\s*(#.*)?$/.test(line)) continue;
  const ev = /^  ([A-Za-z0-9_-]+)\s*:/.exec(line);
  if (ev) {
    inPush = ev[1] === "push";
    inPaths = false;
    continue;
  }
  if (!inPush) continue;
  if (/^    paths\s*:/.test(line)) {
    inPaths = true;
    hasPushPaths = true;
    continue;
  }
  if (/^    [A-Za-z0-9_-]+\s*:/.test(line)) {
    inPaths = false;
    continue;
  }
  if (inPaths) {
    const item = /^      -\s*["\x27]?([^"\x27#\s]+)["\x27]?\s*(#.*)?$/.exec(line);
    if (item) globs.push(item[1]);
  }
}

if (!hasPushPaths) {
  process.stdout.write("(no push.paths filter)");
  process.exit(0);
}

function globToRegex(glob) {
  let out = "^";
  let i = 0;
  while (i < glob.length) {
    if (glob.startsWith("**/", i)) {
      out += "(?:.*/)?";
      i += 3;
    } else if (glob.startsWith("**", i)) {
      out += ".*";
      i += 2;
    } else if (glob[i] === "*") {
      out += "[^/]*";
      i += 1;
    } else if (glob[i] === "?") {
      out += "[^/]";
      i += 1;
    } else {
      out += glob[i].replace(/[.+^${}()|[\]\\]/g, "\\$&");
      i += 1;
    }
  }
  out += "$";
  return new RegExp(out);
}

const matchers = globs.map(globToRegex);
const matched = changed.filter((f) => matchers.some((re) => re.test(f)));
if (matched.length > 0) {
  process.stdout.write(matched.slice(0, 5).join(", "));
  process.exit(0);
}
process.exit(1);
' "$wf_path" || status=$?

  return "$status"
}

# 1. ci.yml is always required.
query_workflow_runs "ci.yml"
if [[ -z "$LAST_URL" ]]; then
  echo "no successful ci.yml run at ${RELEASE_COMMIT} (${LAST_SEEN} run(s) found); push the tag after CI is green on this commit" >&2
  exit 1
fi
ci_url="$LAST_URL"
echo "ci.yml passed at ${RELEASE_COMMIT}: ${ci_url}"

# 2. Path-filtered Rust / analysis-plane workflows.
for wf in rust.yml analysis-plane.yml; do
  query_workflow_runs "$wf"
  if [[ -n "$LAST_URL" ]]; then
    echo "${wf} passed at ${RELEASE_COMMIT}: ${LAST_URL}"
    continue
  fi
  if [[ "$LAST_SEEN" -gt 0 ]]; then
    echo "no successful ${wf} run at ${RELEASE_COMMIT} (${LAST_SEEN} non-passing run(s) found); refusing release" >&2
    exit 1
  fi

  matched=""
  applies_rc=0
  matched="$(workflow_applies_to_commit "$wf")" || applies_rc=$?
  if [[ "$applies_rc" -eq 0 ]]; then
    echo "no successful ${wf} run at ${RELEASE_COMMIT} (0 run(s) found) and commit touches matching paths: ${matched}" >&2
    exit 1
  elif [[ "$applies_rc" -eq 1 ]]; then
    echo "${wf} skipped at ${RELEASE_COMMIT} (no changed files match push.paths)"
  else
    exit 1
  fi
done

echo "$ci_url"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
  printf 'run_url=%s\n' "$ci_url" >> "$GITHUB_OUTPUT"
fi
