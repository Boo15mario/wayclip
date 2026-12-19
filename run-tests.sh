#!/bin/bash
# Offline test suite for wayclip, run by the packaging build harness
# against the vendored tree (.cargo/config.toml points at the vendor
# directory). Any test failure fails the package build.
set -e
cd "$(dirname "$0")"
cargo test --offline --locked -p wayclip-common -p wayclip-daemon
