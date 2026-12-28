#!/usr/bin/env bash

set -o errexit
set -o nounset
set -o pipefail

ROOT_PATH="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "${ROOT_PATH}"

"${CARGO:-cargo}" clippy --all-targets --locked -- -D warnings

# Library code returns errors and adds no `unsafe`. Building only the library
# targets leaves tests, examples and binaries exempt, which a manifest [lints]
# table cannot do. A site that must stay carries #[expect(<lint>, reason = "...")].
"${CARGO:-cargo}" clippy --workspace --lib --locked -- -D warnings \
    -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D unsafe_code
