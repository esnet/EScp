# AGENTS.md

Guidelines and reference for AI coding agents working in the EScp repository.

## Core Rules

1. **Never use `git` to write changes**. Read-only usage of git is fine.
2. **Verify every change in `tests/test.rs`.** Any proposed code change must include verification tests in `tests/test.rs` (expose helpers as `pub` through `src/lib.rs` / `src/escp.rs` as needed).
   - Do **not** add inline `#[cfg(test)]` modules inside `src/` files—keep tests in `tests/test.rs` to match the existing project convention.
   - For OpenSSH `scp` parity fixes, also run the corresponding parity test(s) in `tests/harness/parity.rs`.
3. **Keep dependencies minimal.** Prefer Rust `std` and existing dependencies in `Cargo.toml` (such as `libc`, `flatbuffers`, `crossbeam-channel`, `zstd-safe`) over adding new crates.
4. **Changes.md** All agent changes should be listed in Change log with the format:

  ```
  Change: Several word description of fix
  Why: Rationale (i.e. ticket), or something else
  Who: Agent name and model
  When: datetimestamp with TZ
  Description:
  Long form description of change. Typically no more than two or three sentances.

  ```

  

---

## Architecture Overview

EScp is a high-performance `scp`-compatible file transfer tool built as a **Rust + C hybrid**:

- **Rust (`src/`)** handles CLI argument parsing, SSH control-channel setup, FlatBuffers metadata protocol (`session_init`, `file_spec`, `message`), file/directory traversal, and receiver-side path handling and file management.
- **C (`libdtn/`)** handles the multi-threaded high-throughput data plane, TCP/UDP networking, I/O engines (POSIX, `io_uring`, shared memory), crypto, compression, and checksumming.

---

## Code Structure

```text
.
├── Cargo.toml                 # Crate config, dependencies, and `feature_parity` feature
├── mk.sh                      # Builds libdtn via CMake/Make into target/dtn/
├── src/
│   ├── main.rs                # Binary entry point -> escp::start_escp()
│   ├── lib.rs                 # Library crate re-exporting `escp::*` and `tst` (used by tests/test.rs)
│   ├── build.rs               # Cargo build script; invokes mk.sh and emits libdtn linker args
│   ├── escp.rs                # CLI args (clap), message constants, unit helpers (int_from_human), dispatch
│   └── escp/
│       ├── sender.rs          # Local sender: parse_dest, SSH launch, file/dir workers, progress, CRC check
│       ├── receiver.rs        # Remote receiver (--server): handshake, msg_file_spec, expand_tilde, file I/O
│       ├── logging.rs         # Logging setup and `dtn_args_wrapper` FFI wrapper
│       ├── bindings.rs        # C FFI bindings to libdtn (generated)
│       ├── file_spec.rs       # FlatBuffers generated code (from flats/file_spec.fbs)
│       ├── session_init.rs    # FlatBuffers generated code (from flats/session_init.fbs)
│       ├── message.rs         # FlatBuffers generated code
│       └── license.rs         # License text
├── flats/                     # FlatBuffers schemas (file_spec.fbs, session_init.fbs)
├── libdtn/                    # C data-plane library (src/, include/, CMakeLists.txt)
├── tests/
│   ├── test.rs                # Unit/library tests (primary location for verifying changes)
│   ├── harness.rs             # End-to-end transfer harness & benchmark runner
│   ├── harness/parity.rs      # OpenSSH `scp` parity test suite (gated by `feature_parity`)
│   └── test_suite.toml        # Test cases for harness.rs
└── docs/                      # Architecture, install, shared memory, and performance docs
```

---

## Build & Test Commands

- **Build (Rust + `libdtn`):**
  ```bash
  cargo build
  ```
  `src/build.rs` automatically invokes `./mk.sh` to build `libdtn` in `target/dtn/` and links `target/dtn/libdtn.a`.

- **Run unit/library tests (`tests/test.rs`):**
  ```bash
  cargo test --test test -- --nocapture
  ```
  Or run a specific test:
  ```bash
  cargo test --test test <test_name> -- --nocapture
  ```

- **Run SCP feature-parity tests (`tests/harness/parity.rs`):**
  ```bash
  cargo test --features feature_parity <test_name> -- --nocapture
  ```
  Note: Parity tests invoke both `/usr/bin/scp` and the freshly built `escp` binary (`CARGO_BIN_EXE_escp`) over SSH to `localhost`.

---

## Implementation Notes & Conventions

- **Single-file vs. multi-file/recursive path protocol:**
  - For a single non-recursive file, `sender.rs` clears `root` (`""`) and encodes the entry name as `<dest>\0<src_basename>`. In `receiver.rs`, `add_file` splits on `\0`, tries opening `<dest>` first, and falls back to `<dest>/<src_basename>` if `open()` returns `EISDIR` (errno 21).
  - For multi-file or recursive (`-r`) transfers, `sender.rs` puts the destination directory in `root` and sends relative paths in `entry.name`.
- **Tilde (`~`) expansion:**
  - Remote destination paths are sent verbatim by `sender.rs` and expanded on the remote host by `receiver::expand_tilde` (POSIX 2.6.1 / OpenSSH style via `$HOME`, `getpwuid_r`, and `getpwnam_r`).
  - Local source paths are intentionally not tilde-expanded (matching `scp` and POSIX shell conventions).
- **FFI & FlatBuffers:**
  - `src/escp/bindings.rs`, `file_spec.rs`, `session_init.rs`, and `message.rs` are generated files; keep them aligned with `libdtn/include/` and `flats/`.
- **Error handling & exit codes:**
  - `escp` is expected to match `scp` exit-code semantics (non-zero exit on SSH/auth/file errors). When touching error paths in `sender.rs` or `receiver.rs`, verify that failures propagate a non-zero exit code rather than returning cleanly with status `0`.
