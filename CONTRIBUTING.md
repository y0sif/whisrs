# Contributing to whisrs

Thanks for considering a contribution to whisrs.

## Ways to Contribute

### Desktop and distro reports

When something works differently on your desktop or distro than
[Supported Environments](README.md#supported-environments) says, open an issue with the
Compositor / Distro Test Report template. Run the daemon as `RUST_LOG=debug whisrsd` for the logs.

### Bug reports

Open an issue with the bug report template: it asks for the steps, your environment and the
daemon logs.

### Code contributions

1. Fork the repo
2. Create a feature branch (`git checkout -b feature/my-thing`)
3. Make your changes
4. Run the [checks](#checks)
5. Commit with a clear message
6. Open a PR using the template

## Development Setup

### Prerequisites

```bash
# Arch Linux
sudo pacman -S base-devel alsa-lib libxkbcommon pkg-config clang cmake

# Ubuntu/Debian
sudo apt install build-essential libasound2-dev libxkbcommon-dev pkg-config libclang-dev cmake

# Fedora
sudo dnf install gcc-c++ alsa-lib-devel libxkbcommon-devel pkg-config clang-devel cmake
```

`clang` and `cmake` are needed because two default features build C++: `local-whisper`
(whisper.cpp via whisper-rs) and `local-transcribe` (transcribe.cpp, in the `whisrs-engine`
binary). A GPU feature needs more packages, listed in
[GPU Acceleration](docs/gpu-acceleration.md#build-time-system-dependencies). To skip the C++
toolchain, build without both:

```bash
cargo build --no-default-features --features tray,overlay,hooks,recording,mcp,opus
```

That is the minimal release build. Dropping `recording,mcp` too leaves out the recording
feature and `whisrs mcp` (which needs it); dropping `opus` leaves out Ogg Opus uploads
(`[audio] upload_format`).

### Running engine tests on older x86 CPUs

If `the_engine_speaks_the_worker_protocol` fails waiting for the first reply, run
`target/debug/whisrs-engine </dev/null` to check whether the engine exits with an
illegal instruction. On an x86 CPU without AVX2, BMI2 or FMA, build the test
engine with those instructions disabled:

```bash
TRANSCRIBE_CMAKE_ARGS="-DGGML_NATIVE=OFF -DGGML_AVX2=OFF -DGGML_BMI2=OFF -DGGML_FMA=OFF" cargo test
```

This applies to transcribe.cpp for that test run. Keep the release build flags below.

### Running locally

```bash
# Terminal 1: start the daemon with debug logging
RUST_LOG=debug cargo run --bin whisrsd

# Terminal 2: send commands
cargo run --bin whisrs -- toggle
cargo run --bin whisrs -- status
cargo run --bin whisrs -- cancel
```

### Project structure

The directory map is in [AGENTS.md](AGENTS.md#layout). The five crates under `crates/` are
published to crates.io on their own: their version rule is in [AGENTS.md](AGENTS.md#workspace-crates).

## Checks

CI runs every command below on each pull request. Run them before you push:

```bash
scripts/check-docs.sh
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test

# Builds without `recording` and without `mcp`
cargo clippy --all-targets --no-default-features --features tray,overlay,hooks -- -D warnings
cargo clippy --all-targets --no-default-features --features tray,overlay,hooks,recording -- -D warnings
cargo test --no-default-features --features tray,overlay,hooks

# The workspace crates (root `cargo test` skips their tests)
cargo clippy -p xkb-type --all-features --all-targets -- -D warnings
cargo test -p xkb-type --all-features
cargo clippy -p audio-silence-gate --all-targets -- -D warnings
cargo test -p audio-silence-gate
cargo clippy -p filler-remove -p asr-dedup -p prompt-echo --all-features --all-targets -- -D warnings
cargo test -p filler-remove -p asr-dedup -p prompt-echo --all-features

# The GPU features still resolve (nothing is compiled)
for feature in vulkan cuda hipblas; do
  cargo metadata --locked --format-version 1 --features "$feature" > /dev/null
done

# Release builds, full and minimal: no instructions above the release CPU baseline, and
# whisper.cpp and transcribe.cpp never in one binary
GGML_NATIVE=OFF TRANSCRIBE_CMAKE_ARGS=-DGGML_NATIVE=OFF cargo build --release
scripts/check-cpu-baseline.sh
GGML_NATIVE=OFF cargo build --release --no-default-features --features tray,overlay,hooks,recording,mcp,opus
scripts/check-cpu-baseline.sh target/release/whisrsd target/release/whisrs  # not the full build's engine
```

`cargo fmt` fixes what the first check reports.

## Tests

A change adds a test when it fixes a real bug (the test fails without the fix) or adds a
contract: an IPC message's wire format, a documented invariant, a public API. Any other change
extends the test that already covers the behavior, or adds one when none does. A new config
key gets no test of its own: the registry tests check every key's schema row and its line in
`docs/config-reference.md` (`WHISRS_UPDATE_DOCS=1 cargo test` regenerates that page).

- One test per behavior, named for the behavior. The cases of one behavior are rows of one
  table-driven test.
- Build fixtures with the module's existing test helpers before writing new setup.
- Test what whisrs decides, not derives, std or other crates. A serde or clap attribute gets a
  test only when it is a documented contract (an alias, a hidden flag another program calls).
- Keep issue numbers out of test names and comments: the commit message carries them.
- New repro scripts, benchmarks and manual harnesses stay local and are never committed.

The `whisrs config` TUI's render tests compare each screen with a snapshot of its
rows in `src/cli/tui/snapshots/`. After a change to a screen that is meant, rewrite them
with `WHISRS_UPDATE_SNAPSHOTS=1 cargo test --bin whisrs` and read the diff.

## Other distros and desktops

A change that can behave differently on another distro, desktop or init system (typing,
hotkeys, window tracking, the overlay and tray, audio, `install.sh`, `whisrs setup`, the systemd
and OpenRC services, udev) is worth trying there before the PR.
[distrohop](https://github.com/y0sif/distrohop) runs those setups in VMs and has a whisrs
scenario: it builds your checkout, installs it the way users do, runs setup and dictates into a
terminal. `distrohop ls` lists the targets.

```sh
distrohop test whisrs-dictation --on arch-sway,ubuntu-gnome --local .
```

Say in the PR which targets you ran, or that you didn't.

## Code Style

Follow the coding conventions in [AGENTS.md](AGENTS.md). Keep dependencies minimal: don't add a
crate for something you can write in 20 lines.

## Commit Messages

Keep them concise. First line is a summary (imperative mood), then a blank line, then details if needed.

```
Add Sway window tracking via IPC

Use swayipc crate to query focused window and restore focus.
Tested on Sway 1.9 with Wayland.
```
