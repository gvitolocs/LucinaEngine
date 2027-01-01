#!/usr/bin/env bash
# Verus on the shipped files (rule D-011), through verify-gate: verification/glyph_key.rs (src/glyph_key_bits.rs).
# Exits non-zero when Verus reports any error.
set -uo pipefail
cd "$(dirname "$0")/.."
verus=${VERUS:-verus}
exec ~/.local/bin/verify-gate -- "$verus" verification/glyph_key.rs
