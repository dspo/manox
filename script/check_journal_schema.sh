#!/usr/bin/env bash
# Journal-schema universality: the durable vocabulary must be feature-
# independent and decoupled from domain logic. Feature gates act on the
# LOGIC layer (production/serving), never the SCHEMA layer (recognition/
# fold) — so a lean embed reads and folds every journal, and gated-domain
# rows are "not produced", not "unknown". No compatibility contract,
# state-root isolation, or version axis is needed (see docs/lean-embed.md).
#
# The crate graph already enforces the main decoupling (the schema lives in
# manox-harness; domain logic in manox-agent, which depends on harness, not
# the reverse). This guard pins the two invariants a future trimming PR
# could accidentally break:
#
#   1. the Event schema carries no #[cfg(feature = ...)] — the vocabulary
#      is universal across every feature shape;
#   2. the schema imports no ext/domain-logic module (crate::ext) — payloads
#      stay opaque (JsonValue/primitives), never typed structs from logic.
#
# Exit 0 only when both hold.

set -euo pipefail

cd "$(dirname "$0")/.."

EVENT=crates/manox-harness/src/core/session/event.rs

fail() {
    echo "check_journal_schema: FAIL: $1" >&2
    exit 1
}

[ -f "$EVENT" ] || fail "missing schema file $EVENT"

# 1. Vocabulary universal: no feature gate anywhere in the schema file.
if grep -nE 'cfg\(feature' "$EVENT"; then
    fail "journal schema must be feature-independent — gate logic, not schema"
fi

# 2. Schema decoupled: no import of ext/domain logic.
if grep -nE '^use crate::ext' "$EVENT"; then
    fail "journal schema must not import ext/domain logic (keep payloads opaque)"
fi

echo "check_journal_schema: OK (vocabulary universal, schema decoupled from logic)"
