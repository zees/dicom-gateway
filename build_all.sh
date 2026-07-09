#!/usr/bin/env bash
set -euo pipefail

# build the gateway
cargo build --release

# and the config GUI
cargo build --release --bin=dicom-gateway-config
