#!/usr/bin/env bash
# The configuration lint (SR-02): fails on configuration read outside the store, an
# environment read or a platform.json value the store owns. It is the config crate's lint
# test (crates/config/tests/lint.rs); this runs it.
set -euo pipefail
cd "$(dirname "$0")/.."
exec cargo test ${CARGO_OFFLINE:+--offline} -p multiplet-config --test lint
