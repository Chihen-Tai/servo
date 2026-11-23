#!/usr/bin/env bash

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Regenerates mozjs.profdata, the profile `mach build` uses to build SpiderMonkey with PGO on macOS
# (see python/servo/command_base.py and Ferrate ADR-0016). Run it from the repository root after
# a SpiderMonkey (mozjs_sys) update or a compiler update; it takes about 30 minutes.
#
# 1. Builds an instrumented SpiderMonkey archive in target/mozjs-pgo and adds clang's profile
#    runtime to it (Rust links servoshell without -fprofile-generate).
# 2. Builds servoshell against that archive and runs train.py (JetStream 2.2, Speedometer 3.1).
# 3. Merges the profile into mozjs.profdata and cleans mozjs_sys, so the next `mach build`
#    compiles SpiderMonkey again with the new profile.

set -o errexit
set -o nounset
set -o pipefail

root="$(pwd)"
here="${root}/support/macos/mozjs-pgo"
work="${root}/target/mozjs-pgo"
target="aarch64-apple-darwin"
version="$(grep -A1 '^name = "mozjs_sys"' Cargo.lock | sed -n 's/^version = "\(.*\)"/\1/p')"
mkdir -p "${work}/archive/src" "${work}/profraw" "${work}/rt" "${work}/unpacked"
rm -f "${work}"/profraw/*.profraw

# 1. Instrumented archive, with the same mozjs_sys features as Servo.
cat > "${work}/archive/Cargo.toml" <<EOF
[package]
name = "mozjs-pgo"
version = "0.0.0"
edition = "2021"

[workspace]

[dependencies]
mozjs_sys = { version = "=${version}", default-features = false, features = ["jit", "intl", "libz-sys"] }
EOF
echo 'fn main() {}' > "${work}/archive/src/main.rs"
cp Cargo.lock rust-toolchain.toml "${work}/archive/"
(cd "${work}/archive" && MOZJS_FROM_SOURCE=1 MOZJS_CREATE_ARCHIVE=1 MOZ_PROFILE_GENERATE=1 \
    cargo build --release)
tar xzf "${work}/archive/target/libmozjs-${target}.tar.gz" -C "${work}/unpacked"
lipo -thin arm64 "$(clang -print-resource-dir)/lib/darwin/libclang_rt.profile_osx.a" -output "${work}/rt/profile.a"
(cd "${work}/rt" && ar x profile.a)
ar q "${work}/unpacked/js/src/build/libjs_static.a" "${work}"/rt/*.o
ranlib "${work}/unpacked/js/src/build/libjs_static.a"
(cd "${work}/unpacked" && tar czf "${work}/instrumented.tar.gz" js/src/build/libjs_static.a libjsapi.a \
    libjsglue.a jsapi.rs gluebindings.rs)

# 2. Instrumented servoshell. mozjs_sys reuses an archive it downloaded earlier, so drop that first.
find target/release/build -path '*mozjs_sys-*/out/libmozjs-*.tar.gz' -delete
MOZJS_ARCHIVE="${work}/instrumented.tar.gz" ./mach build --release
cp target/release/servoshell "${work}/servoshell"
ln -sfn "${root}/target/release/lib" "${work}/lib"
python3 "${here}/train.py" "${work}/servoshell" "${work}/profraw"

# 3. Profile, and a clean SpiderMonkey for the next build.
xcrun llvm-profdata merge -o "${here}/mozjs.profdata" "${work}"/profraw/*.profraw
cargo clean --release -p mozjs_sys
echo "Wrote ${here}/mozjs.profdata; the next ./mach build --release uses it."
