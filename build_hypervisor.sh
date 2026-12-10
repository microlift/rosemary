#!/bin/sh -eu

cargo build --release
codesign -f -s - --entitlements crates/hypervisor/hypervisor.entitlements target/release/rosemary-hv