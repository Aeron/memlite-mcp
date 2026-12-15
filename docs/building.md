# Building

Building MemLite requires Rust 1.92 or newer and a native build toolchain.
MemLite uses Unix sockets and file locks for its shared worker.

Supported platforms:

- Linux x86-64: `x86_64-unknown-linux-gnu`
- Linux ARM64: `aarch64-unknown-linux-gnu`
- Apple Silicon, macOS 13.4 or newer: `aarch64-apple-darwin`

On Apple Silicon macOS, set `MACOSX_DEPLOYMENT_TARGET` to `13.4` or newer
before running the Cargo commands below. This matches the minimum version of
the bundled ONNX Runtime objects:

```sh
export MACOSX_DEPLOYMENT_TARGET=13.4
```

## Prebuilt binary requirements

Raw Linux release archives use system libraries. They require glibc 2.38 or
newer, OpenSSL 3, and libstdc++ from GCC 13.1 or newer on x86-64 or GCC 14.1
or newer on ARM64. The Homebrew formula instead declares OpenSSL and sets the
loader and library paths for Homebrew's Linux runtime.

Release CI smoke-tests on Ubuntu 24.04 and macOS 15, not on the minimum
runtimes. The macOS deployment target and the Linux library requirements
are not runtime verification on those minimum versions.

## Install with Cargo

```sh
cargo install --locked memlite-mcp
```

Cargo's binary directory must be on your `PATH` to run `memlite`.

## Build from source

Clone the repository and build:

```sh
git clone https://github.com/Aeron/memlite-mcp.git
cd memlite-mcp
cargo build --release --locked
```

Cargo writes the release binary to `target/release/memlite`.
To install it into Cargo's binary directory instead:

```sh
cargo install --path . --locked
```

## Development

With [just](https://just.systems/) installed, run `just` to list available
commands. The recipes default `MACOSX_DEPLOYMENT_TARGET` to `13.4` while
preserving an existing environment override.

```sh
just check
just release
just install
just run --help
just test -- --test-threads=1
just bench --bench toon_format -- --noplot
```

`just check` checks formatting, runs Clippy on all targets, and runs tests.
Build, install, lint, test, and benchmark recipes forward extra arguments to
Cargo. `just run` forwards them to MemLite.

## Releases

Update the version in `Cargo.toml`, `Cargo.lock`, and `server.json` together.
Push the version bump to `main` last. Wait for Testing to pass on that exact
push before pushing a bare numeric tag matching `Cargo.toml`. A docs-only push
can skip Testing, and a later push can cancel it. Manual Testing runs do not
count toward the release gate.

Before promotion, Release checks the digests and runs database migrations and
stats with the extracted binary on all three platforms. It also builds the
packaged Cargo source with `cargo publish --dry-run --locked`. Do not publish
its draft by hand.

Use **Re-run failed jobs** to retry a failure. If staged artifacts have expired,
rerun all jobs or dispatch the workflow on the tag (for example,
`gh workflow run release.yml --ref 1.2.3`). Retries recheck the tag and expected
assets without changing public GitHub releases. They skip crates.io versions
already published.
