#!/bin/sh
# Runs all contract tests on a simulated chain. The shim is used for tests only.
cd "$(dirname "$0")" && exec cargo test --config 'patch.crates-io.solana-invoke.path="test-shim"' "$@"
