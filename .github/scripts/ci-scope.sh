#!/usr/bin/env bash
# What this push needs checked, so CI doesn't spend ten minutes on the whole
# workspace to check one plugin, or check the same files twice.
#
# Prints (and writes to $GITHUB_OUTPUT) `mode` and `packages`:
#
#   full       lint and test the whole workspace
#   packages   only the plugins in `packages`: nothing else changed
#   none       nothing Rust reads changed (docs, the plugin UI kit)
#   skip       these exact files already passed on the branch merged in
#
# The base is the last commit on this branch whose CI passed, not the push
# before this one: a failed or cancelled run's changes are then still in the
# next run's diff, so nothing goes unchecked. With no such commit, or on a
# pull request, the answer is `full`.
#
# `skip` is for a release merge: `git merge --no-ff develop` on main makes a
# commit whose files are exactly develop's. If CI passed on that develop
# commit, checking at least what this push needs, it has passed on these
# files. The rule "tag only after main is green" still holds; green just
# arrives in seconds.
#
# Needs: git history (fetch-depth: 0), gh with actions: read, and
# REPO, BRANCH, EVENT, WORKFLOW (the workflow file, ci.yml) in the environment.
set -euo pipefail

out() {
  echo "mode=$1"
  echo "packages=${2:-}"
  echo "why=$3"
  if [ -n "${GITHUB_OUTPUT:-}" ]; then
    { echo "mode=$1"; echo "packages=${2:-}"; } >> "$GITHUB_OUTPUT"
  fi
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    echo "**CI scope: $1${2:+ ($2)}** — $3" >> "$GITHUB_STEP_SUMMARY"
  fi
  exit 0
}

# The scope of the files changed between two commits: "full", "none", or the
# plugins' package names, sorted, on one line.
scope_of() {
  local base="$1" head="$2" files f dir pkgs=""
  files=$(git diff --name-only "$base" "$head")
  [ -n "$files" ] || { echo none; return; }
  while IFS= read -r f; do
    case "$f" in
      # Nothing Rust builds or tests reads these. (docs/openapi.yaml is read
      # by a test, so docs/ as a whole is not here.)
      *.md|sdk/ui/*) ;;
      # A plugin's version bump rewrites one line of the lock file. Any other
      # change to it is a dependency moving, which is everyone's business.
      Cargo.lock)
        if git diff -U0 "$base" "$head" -- Cargo.lock \
            | grep -E '^[+-][^+-]' | grep -qvE '^[+-]version = "'; then
          echo full; return
        fi ;;
      plugins/*/*)
        dir=${f#plugins/}; dir=${dir%%/*}
        # A plugin that is gone, or no crate, is not a package to check.
        if [ -f "plugins/$dir/Cargo.toml" ]; then
          pkgs="$pkgs $(sed -n 's/^name *= *"\(.*\)"/\1/p' "plugins/$dir/Cargo.toml" | head -1)"
        else
          echo full; return
        fi ;;
      *) echo full; return ;;
    esac
  done <<< "$files"
  pkgs=$(echo "$pkgs" | tr ' ' '\n' | sed '/^$/d' | sort -u | tr '\n' ' ' | sed 's/ $//')
  [ -n "$pkgs" ] && echo "$pkgs" || echo none
}

# Whether every word of $1 is among the words of $2.
within() {
  local w
  for w in $1; do
    case " $2 " in *" $w "*) ;; *) return 1 ;; esac
  done
}

# Asked for by hand: what was asked for.
if [ "${EVENT:-}" = workflow_dispatch ] && [ -n "${ONLY:-}" ]; then
  for p in $ONLY; do
    [ -f "plugins/$p/Cargo.toml" ] || [ -d "crates/$p" ] || [ "$p" = homecore ] || [ "$p" = plugin-sdk-rs ] \
      || { echo "::error::$p is not a package of this workspace"; exit 1; }
  done
  out packages "$ONLY" "asked for by hand"
fi

[ "${EVENT:-}" = push ] || out full "" "a ${EVENT:-manual} run checks everything"

api() { gh api "$@" 2>/dev/null || true; }

# The last commit on this branch that passed, if it is in this history.
base=""
for sha in $(api "repos/$REPO/actions/workflows/$WORKFLOW/runs?branch=$BRANCH&event=push&status=success&per_page=20" -q '.workflow_runs[].head_sha'); do
  if git merge-base --is-ancestor "$sha" HEAD 2>/dev/null && [ "$sha" != "$(git rev-parse HEAD)" ]; then
    base="$sha"; break
  fi
done
[ -n "$base" ] || out full "" "no earlier passing run on $BRANCH to compare with"

mine=$(scope_of "$base" HEAD)

# A merge whose files are exactly the merged branch's.
if merged=$(git rev-parse -q --verify 'HEAD^2' 2>/dev/null) \
    && [ "$(git rev-parse 'HEAD^{tree}')" = "$(git rev-parse "$merged^{tree}")" ]; then
  run=$(api "repos/$REPO/actions/workflows/$WORKFLOW/runs?head_sha=$merged&event=push&status=success&per_page=5" -q '.workflow_runs[0].id')
  # (A push's run, not one started by hand for part of the workspace.)
  if [ -n "$run" ]; then
    # What that run checked is in its Rust job's name: "(hc-a hc-b)" for
    # some plugins, no brackets for everything; a skipped job checked nothing.
    job=$(api "repos/$REPO/actions/runs/$run/jobs?per_page=50" \
      -q '[.jobs[] | select(.name | test("fmt \\+ clippy \\+ test|^ci$"))][0] | "\(.conclusion)\t\(.name)"')
    theirs=""
    case "$job" in
      success$'\t'*"("*")") theirs=${job##*\(}; theirs=${theirs%\)} ;;
      success$'\t'*) theirs=full ;;
      *) theirs=none ;;
    esac
    short=$(git rev-parse --short "$merged")
    if [ "$theirs" = full ] \
        || [ "$mine" = none ] \
        || { [ "$mine" != full ] && [ "$theirs" != none ] && within "$mine" "$theirs"; }; then
      out skip "" "the same files passed CI as $short (run $run, which checked ${theirs})"
    fi
  fi
fi

short=$(git rev-parse --short "$base")
case "$mine" in
  full) out full "" "changes since $short reach beyond single plugins" ;;
  none) out none "" "nothing Rust reads changed since $short" ;;
  *)    out packages "$mine" "only these plugins changed since $short" ;;
esac
