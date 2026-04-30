#!/usr/bin/env bash
set -euo pipefail

# build the broker
cargo build --release

# and the config GUI
cargo build --release --bin=dicom-broker-config
