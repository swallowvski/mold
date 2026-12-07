# mold for Windows (`mold-link`)

**mold for Windows** (`mold-link`) is a high-performance Windows x64 PE/COFF
linker built as a fork of [rui314/mold](https://github.com/rui314/mold). It is
designed as a fast drop-in replacement for MSVC `link.exe` and LLVM `lld-link`
to accelerate large C, C++, and Rust builds on Windows.

> **Fork notice:** This repository is an independent derivative of
> [mold](https://github.com/rui314/mold) by Rui Ueyama, focused specifically on
> native Windows PE/COFF linking (`mold-link.exe`). For Linux (ELF) and macOS
> (Mach-O), please use upstream [rui314/mold](https://github.com/rui314/mold).
> Upstream's `elf/`, `macho/`, `arch/`, and `cli/` crates are kept intact in
> this repository so upstream `common/` and toolchain improvements can be merged
> cleanly.

## Features

- **Parallel PE32+ linking for Windows x64 (`AMD64`)**: Executables (`.exe`) and
  DLLs (`.dll`) with `link.exe` / `lld-link`-compatible command-line options and
  response files (`@file`).
- **Archives, imports, and exports**: Static and thin `.lib` archives,
  `/WHOLEARCHIVE`, import libraries (both consumption and `.lib` generation),
  `/DEF:`, `/EXPORT:`, delay-load imports (`/DELAYLOAD:`), and `.drectve`
  handling.
- **Optimization & security features**: Dead-code elimination (`/OPT:REF`),
  Identical COMDAT Folding (`/OPT:ICF`, `/OPT:SAFEICF`), base relocations,
  Control Flow Guard (`/GUARD:CF`), Windows resources (`.res`), and manifests.
- **PDB debug information**: Parallel CodeView / PDB generation supporting
  `/DEBUG`, `/DEBUG:FULL`, `/DEBUG:GHASH`, and `/DEBUG:NONE`.
- **Optional persistent linker daemon**: Keeps parsed objects, archives,
  selection results, type merges, and PE layouts warm in memory across rebuilds,
  enabling in-place Delta PE patching for fast edit-rebuild cycles.

## How to Build & Install

### Prerequisites

- Windows x64
- Rust 1.95 or later (`x86_64-pc-windows-msvc` toolchain via
  [rustup](https://rustup.rs/))
- Visual Studio Build Tools / Windows SDK (for MSVC CRT & SDK libraries)

### Build `mold-link.exe`

The workspace defaults to the Windows COFF crates (`default-members = ["coff",
"link"]`), so a plain Cargo build compiles only `mold-link.exe`:

```powershell
git clone https://github.com/swallowvski/mold.git
cd mold
cargo build --locked --release
```

The release executable is written to `target\release\mold-link.exe`.

### Install

Run the Windows install script right after building:

```powershell
pwsh -File .\install-mold.ps1
```

By default, this installs:
- `%USERPROFILE%\.cargo\bin\mold-link.exe` (or `$env:CARGO_HOME\bin\mold-link.exe`)
- `%USERPROFILE%\.cargo\share\doc\mold\LICENSE`

Because Cargo's `bin` directory is already on `PATH`, `mold-link` is available
immediately without modifying the registry or restarting your shell.

Optional flags for `install-mold.ps1`:
- `-Prefix <dir>`: Install into a custom directory (for example, `C:\tools\mold`).
- `-AddToPath`: Add `<Prefix>\bin` to the current user's `PATH`.
- `-CreateLldLinkAlias`: Also install an `lld-link.exe` hard link (or copy) in
  `<Prefix>\bin` for drop-in `lld-link` replacement.

### Create a Release Archive

To build and package a distributable `.zip` and `.sha256` under `dist\`:

```powershell
pwsh -File .\dist.ps1
```

## How to Use

### Rust (Cargo)

Add the following to `.cargo\config.toml` in your project (or globally in
`%USERPROFILE%\.cargo\config.toml`):

```toml
[target.x86_64-pc-windows-msvc]
linker = "mold-link.exe"
```

To try `mold-link` for a single shell session without editing config files:

```powershell
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = "mold-link.exe"
cargo build
```

### C / C++ (`clang-cl`, CMake, Ninja)

- **Clang (`clang-cl`)**: pass `-fuse-ld=mold-link` (or
  `-fuse-ld=C:/path/to/mold-link.exe`).
- **CMake**: pass `-DCMAKE_LINKER=mold-link.exe` (or configure `lld-link`
  drop-in mode with `install-mold.ps1 -CreateLldLinkAlias`).

### Persistent Daemon Mode (Optional)

For rapid incremental edit-rebuild loops on large binaries, `mold-link` can run
as a local Windows named-pipe daemon:

```powershell
# Start the background daemon
mold-link --daemon-start

# Route subsequent link invocations through the daemon
$env:MOLD_DAEMON = "1"   # or "auto" to auto-start when needed

# Inspect cache stats, clear caches, or stop the daemon
mold-link --daemon-status
mold-link --daemon-clear
mold-link --daemon-stop
```

You can also pass `--use-daemon` per invocation or isolate daemon instances with
`--daemon-pipe=<name>` / `MOLD_DAEMON_PIPE`.

## Testing

```powershell
# Run mold-coff unit tests and mold-link integration tests
cargo test --locked

# Run release-mode daemon integration tests
cargo test --release --locked -p mold-link --test daemon

# Verify the full workspace (including upstream ELF/Mach-O crates) still checks cleanly
cargo check --locked --workspace
```

## Upstream Attribution

This project is forked from [rui314/mold](https://github.com/rui314/mold),
created by Rui Ueyama. Core shared infrastructure in `common/` (memory-mapped
inputs, parallel utilities, diagnostics, and output helpers) as well as the
workspace design come from upstream `mold`.

If you are looking for the official Linux/macOS linker or wish to support the
original `mold` project, please visit
[github.com/rui314/mold](https://github.com/rui314/mold).

## License

This project is distributed under the **MIT License** — see [LICENSE](LICENSE)
for the full text.

In accordance with the MIT License, the original copyright notice
(`Copyright (c) 2023 Rui Ueyama`) and permission notice from upstream `mold` are
preserved in [LICENSE](LICENSE).
