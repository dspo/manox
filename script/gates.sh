#!/usr/bin/env bash
# The single gate authority for this repo (review round 3, P0-3).
#
# Every gate claim in a commit message or PR update must cite THIS script's
# output — hand-picked `cargo test` invocations proved unreliable (three
# false-green incidents inside PR 765: 9a508733, 2c544a30, f1a22f1f). The
# legs mirror CI plus the one thing CI cannot see on a developer machine:
#
#   1. version    — script/check_release_version.sh: the workspace root's
#                   [workspace.package].version is the only version
#                   declaration in the repo (release bumps touch one line;
#                   the v-tag ↔ manifest identity stays checkable)
#   2. fmt        — cargo fmt --all -- --check
#   3. libs       — the two library-unit check shapes in one leg:
#                   a) prod-libs: cargo check of the production lib units
#                      (no dev-deps, no reverse-dependency feature enablement)
#                   b) lean-libs: the lean napi edge (--no-default-features),
#                      the compile gate for every cfg-gated-off production arm
#   4. clippy     — cargo clippy --workspace --all-targets -- -D warnings,
#                   under CI's own RUSTFLAGS (CI sets `-D warnings`, which
#                   promotes `clippy::let_unit_value` and friends from
#                   warnings to errors; without it this leg passed while CI
#                   failed on a `let _ =` whose call returns `()`).
#   5. test-real  — cargo test --workspace --all-targets --no-fail-fast
#                   under the developer's real HOME
#   6. test-clean — the same under a pristine temp HOME (the CI-equivalent
#                   hermeticity leg: no ~/.manox config, no provider
#                   registry, no session journals)
#   7. examples   — the offline example smoke (crates/manox-harness/scripts/
#                   check_examples.sh): cargo test only COMPILES examples,
#                   so a synthesized tool call that no longer satisfies a
#                   tool's schema stays green here and only dies in CI's
#                   example gate (the PR 826 lesson).
#
# Usage: script/gates.sh [--quick]
#   --quick  fmt + clippy + test-real only (iteration; a commit gate still
#            requires the full run)
#
# Exit code: 0 only when every selected leg passes. Each leg prints a
# one-line PASS/FAIL verdict with its duration; the summary is the block to
# paste into commit messages.

set -u

QUICK=0
if [[ "${1:-}" == "--quick" ]]; then
    QUICK=1
fi

cd "$(dirname "$0")/.." || exit 1

declare -a NAMES=()
declare -a RESULTS=()
declare -a SECONDS_TAKEN=()

run_leg() {
    local name="$1"
    shift
    local start=$SECONDS
    echo ""
    echo "════════════════════════════════════════════"
    echo "GATE: $name"
    echo "════════════════════════════════════════════"
    if "$@"; then
        NAMES+=("$name"); RESULTS+=("PASS"); SECONDS_TAKEN+=("$((SECONDS - start))")
    else
        NAMES+=("$name"); RESULTS+=("FAIL"); SECONDS_TAKEN+=("$((SECONDS - start))")
    fi
}

run_leg "version" ./script/check_release_version.sh
# Journal-schema universality: the vocabulary is feature-independent and
# decoupled from domain logic (gate logic, not schema). See docs/lean-embed.md.
run_leg "schema" ./script/check_journal_schema.sh
run_leg "fmt" cargo fmt --all -- --check
# Two library-unit check shapes in one leg — both are cheap incremental
# cargo checks and only meaningful as a pair ("the lib units compile, at
# every feature shape CI can see").
# a) The production-unit shape: no dev-deps, no reverse-dependency feature
#    enablement — cfg-gated items whose consumers are all gated are
#    dead_code HERE, exactly the unit CI compiles (the a6df124e TEST_HOME
#    lesson: the local --all-targets unification can mask it).
#    (`manox-journal` was folded back into manox-harness; the stray -p made
#    this leg fail on every checkout that never had the crate.)
# b) The lean napi edge: the gated-off production arms (no MCP, no WS
#    gateway) never compile under the full-configuration legs above — this
#    check is their compile gate (review #790). CI mirrors it in build.yml.
# c) The lean headless embed core: the in-process host an embedder links
#    statically (the Qt app). session-core/ahp-runtime/ahp with no default
#    features must compile axum-free (no ws-gateway), MCP-free, terminal-free.
#    The ws-gateway arm used to leak axum into this shape via a forced
#    dependency feature; this leg is the compile gate that keeps it out.
lib_checks() {
    cargo check \
        -p manox-agent -p manox-session-core -p manox-ahp -p manox-ahp-runtime \
        -p manox-harness -p manox-napi --lib &&
    cargo check -p manox-napi --no-default-features --lib &&
    cargo check -p manox-session-core -p manox-ahp-runtime -p manox-ahp \
        --no-default-features --lib
}
run_leg "libs" lib_checks
run_leg "clippy" env RUSTFLAGS="-D warnings" \
    cargo clippy --workspace --all-targets -- -D warnings
run_leg "test-real" cargo test --workspace --all-targets --no-fail-fast

if [[ "$QUICK" -eq 0 ]]; then
    # SHORT path on purpose: macOS unix-socket binds cap at 104 chars, and
    # `mktemp -d` under /var/folders/... pushes the session socket
    # (`<home>/.manox/sessions/<32-hex>.sock`) over the limit — a
    # platform artifact, not a hermeticity signal. /tmp keeps every
    # derived path short (CI's /home/runner is short for the same reason).
    CLEAN_HOME="/tmp/manox-gates-home-$$"
    rm -rf "$CLEAN_HOME"
    mkdir -p "$CLEAN_HOME"
    # The clean leg must not inherit the developer's ~/.manox (provider
    # config, session journals) — that is exactly the
    # hermeticity the CI runner enforces and the P0-1 regressions hid from.
    run_leg "test-clean" env HOME="$CLEAN_HOME" \
        cargo test --workspace --all-targets --no-fail-fast
    rm -rf "$CLEAN_HOME"
    run_leg "examples" ./crates/manox-harness/scripts/check_examples.sh
fi

echo ""
echo "════════════════════════════════════════════"
echo "GATES SUMMARY (script/gates.sh)"
echo "════════════════════════════════════════════"
EXIT=0
for i in "${!NAMES[@]}"; do
    printf '%-12s %s (%ss)\n' "${NAMES[$i]}" "${RESULTS[$i]}" "${SECONDS_TAKEN[$i]}"
    if [[ "${RESULTS[$i]}" != "PASS" ]]; then
        EXIT=1
    fi
done
exit "$EXIT"
