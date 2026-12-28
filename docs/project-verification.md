# Project verification

The [`Makefile`](../Makefile) is the deterministic command surface for local
agents, contributors, and CI. It delegates work to scripts under
[`scripts/make-targets/`](../scripts/make-targets/), so the commands are kept
in one repository-owned place.

```bash
make update             # run sorted scripts/update-*.sh scripts
make validate           # run sorted scripts/validate-*.sh scripts (not workflow-skills)
make test               # unit tests
make test-integration   # integration tests
make test-e2e           # offline host proof
make all                # all-target build
```

`make embed` remains an alias for `make test-e2e`. `make update` is the only
target above that changes source files; the checks do not modify tracked files.
Live-plane tests remain opt-in and are not part of the offline targets.

The validation and update dispatchers sort matching scripts by path and fail if
the repository has no matching scripts. Adding a new deterministic check only
requires adding a `scripts/validate-*.sh` file; no agent hook is involved.

## Library lints

`scripts/validate-clippy.sh` runs Clippy twice: over all targets with the
default lints, then over the library targets of every workspace crate, where
`unwrap`, `expect`, `panic!`, and `unsafe` are errors. Tests, examples, and
binaries are exempt. Return the typed error the surrounding code uses. A site
that must stay carries `#[expect(<lint>, reason = "...")]` on that statement or
function, and a kept `unsafe` also has a `// SAFETY:` comment.

## Fuzzing

[`fuzz/`](../fuzz) is its own Cargo workspace, so nightly and libFuzzer stay
out of the stable one. The `http_response` target feeds raw bytes to the HTTP
model adapter as a streamed and as a whole response. `.github/workflows/fuzz.yml`
runs every target weekly and on demand, and uploads a crashing input as an
artifact.

```bash
mkdir -p fuzz/corpus/http_response
cargo +nightly fuzz run http_response fuzz/corpus/http_response \
  fuzz/regressions/http_response -- -max_total_time=60
```

To fix a crash, copy the input from `fuzz/artifacts/<target>/` to
`fuzz/regressions/<target>/` under a name that says what it does, and commit it
with the fix. `cargo test --workspace` replays every file there on stable, and
the scheduled run starts from them. New discoveries land in `fuzz/corpus/`,
which Git ignores.
