#!/bin/sh -eu

cargo build --release --bin rosemary-hv
codesign -f -s - --entitlements crates/hypervisor/hypervisor.entitlements target/release/rosemary-hv
