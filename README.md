# mold for Windows (`mold-link`)

**mold for Windows** (`mold-link`) is a high-performance Windows x64 PE/COFF
linker built as a fork of [rui314/mold](https://github.com/rui314/mold). It is
designed as a fast drop-in replacement for MSVC `link.exe` and LLVM `lld-link`
to speed up large C, C++, and Rust builds on Windows.

Across a 10-target Windows 11 benchmark suite (Chromium 161, LLVM/Clang 21,
MySQL 9.6, Firefox `xul.dll`, TensorFlow, SQLite, and Rust self-link),
`mold-link` achieves a **1.88x geometric mean speedup** over `lld-link` in cold
one-shot runs — linking `chrome.dll` in **4.08 s** without PDBs (**1.87x**
faster) and **6.49 s** with `/DEBUG:GHASH` PDBs (**2.19x** faster), and down to
**0.33 s** on a 1-file edit-relink in persistent daemon mode; see
[Benchmark](#benchmark) for full results.

> **Fork notice:** This repository is an independent derivative of
> [mold](https://github.com/rui314/mold) by Rui Ueyama, focused specifically on
> native Windows x64 PE/COFF linking (`mold-link.exe`). For Linux (ELF) and
> macOS (Mach-O), please use upstream
> [rui314/mold](https://github.com/rui314/mold). Upstream's `elf/`, `macho/`,
> `arch/`, and `cli/` crates remain untouched in this repository so upstream
> `common/` and toolchain updates can be merged cleanly.

## Why does linking speed matter?

When building compiled languages such as C, C++, or Rust on Windows, a build
has two phases: the compiler turns source files into COFF object files (`.obj`),
and the linker combines all objects and libraries (`.lib`) into an executable
(`.exe`) or DLL (`.dll`), plus an optional PDB debug database (`.pdb`).

On large codebases, linking is the serial bottleneck at the end of every
edit-compile-debug cycle. Even when only one `.obj` file changes, the linker
still has to process the entire program. `mold-link` parallelizes object
reading, symbol resolution, COMDAT folding, relocation, and PDB generation — and
optionally keeps a local background daemon warm between builds — to keep
iteration loops fast.

## Benchmark

Here is a head-to-head comparison of `lld-link` (LLD 24.0.0), `bald-pe`
(1.0.0), `radlink` (0.9.30 ALPHA), MSVC `link.exe` (14.52.37029.0), and
`mold-link` (3.0.0) across 10 real-world Windows x64 targets (18 target/debug
combinations):

- **Machine:** AMD Ryzen 9 9950X3D (16 cores), Microsoft Windows 11 Pro
  (build 26200), 189.5 GiB RAM
- **Method:** Rotated round-robin execution order per repetition; wall-clock
  median of 3 measured runs after 1 warm-up run. All cold one-shot runs disable
  incremental/daemon caches (`MOLD_DAEMON=off` for `mold-link`,
  `--no-incremental --cache=0` for `bald-pe`).

**Cold / one-shot builds (`/DEBUG:NONE`)**

| Target (PE size) | `lld-link` | `bald-pe` | `radlink` | MSVC `link` | `mold-link` | `lld` / `mold` | `native` A/B⁶ |
|---|---:|---:|---:|---:|---:|---:|---:|
| `chrome_wer.dll` (0.1 MiB) | 46.3 ms | 37.0 ms | 36.7 ms | 63.0 ms | **31.2 ms** | 1.49x | +4.1% |
| `sqlite` (1.0 MiB) | 45.9 ms | 33.4 ms | 47.3 ms | 64.9 ms | **32.9 ms** | 1.40x | -0.9% |
| `chrome.exe` (4.1 MiB) | 198 ms | 208 ms | 201 ms | — | **102 ms** | 1.94x | -1.7% |
| `rust-selflink` (8.6 MiB) | 156 ms | 86.1 ms | 95.4 ms | 235 ms | **80.8 ms** | 1.93x | -1.2% |
| `base_unittests.exe` (50 MiB) | 644 ms | 682 ms | 832 ms | — | **358 ms** | 1.80x | -1.6% |
| `mysqld.exe` (52 MiB) | 595 ms | 483 ms | 546 ms | 1.47 s | **323 ms** | 1.84x | -0.8% |
| `clang.exe` (123 MiB) | 998 ms | 543 ms | 810 ms | 2.36 s | **428 ms** | 2.33x | -2.1% |
| `xul.dll` (Firefox, 185 MiB) | 1.69 s | 14.56 s | 2.20 s | FAIL¹ | **917 ms** | 1.84x | -1.5% |
| `chrome.dll` (492 MiB) | 7.64 s | 8.11 s | 8.12 s | — | **4.08 s** | 1.87x | -1.1% |
| `_pywrap_tensorflow_common.dll` (1.01 GiB) | 5.12 s | 5.29 s | FAIL² | FAIL³ | **3.36 s** | 1.52x | -2.0% |

**Cold / one-shot builds (`/DEBUG:GHASH`, with PDB)**

| Target (PE + `mold` PDB size) | `lld-link` | `bald-pe` | `radlink` | `mold-link` | `lld` / `mold` | `native` A/B⁶ |
|---|---:|---:|---:|---:|---:|---:|
| `chrome_wer.dll` (0.1 MiB + 3.2 MiB PDB) | 76.0 ms | 74.5 ms | 51.2 ms | **40.1 ms** | 1.89x | -1.6% |
| `chrome.exe` (4.1 MiB + 30 MiB PDB) | 326 ms | 382 ms | 275 ms | **133 ms** | 2.44x | -1.2% |
| `base_unittests.exe` (50 MiB + 207 MiB PDB) | 1.17 s | 945 ms | 1.11 s | **559 ms** | 2.09x | +1.9% |
| `mysqld.exe` (58 MiB + 323 MiB PDB) | 1.13 s | 778 ms | 757 ms | **631 ms** | 1.80x | -2.2% |
| `clang.exe` (135 MiB + 823 MiB PDB) | 2.37 s | 1.54 s | 1.40 s | **1.16 s** | 2.05x | -0.9% |
| `xul.dll` (Firefox, 185 MiB + 1.65 GiB PDB) | 6.30 s | 17.28 s | 5.96 s | **3.36 s** | 1.87x | -0.0% |
| `chrome.dll` (492 MiB + 2.44 GiB PDB) | 14.22 s | 11.48 s | 11.41 s | **6.49 s** | 2.19x | -0.4% |
| `_pywrap_tensorflow_common.dll` (1.01 GiB + 7.33 GiB PDB) | FAIL⁴ | FAIL⁵ | FAIL² | **9.96 s** | — | -1.2% |

- **Geometric mean speedup (shared passing cases):** **1.88x** vs `lld-link`
  (n=17), **1.92x** vs `bald-pe` (n=17; **1.56x** excluding Firefox `xul.dll`),
  **1.66x** vs `radlink` (n=16), **3.11x** vs MSVC `link.exe` (n=5), and
  **1.49x** over the fastest competitor per target (`mold-link` placed #1 in
  18/18 cells; `sqlite/none` vs `bald-pe` is within 0.5 ms / <1σ).
- **Output sizes:** `mold-link` produces **4%–26% smaller PDBs** than
  competitors on every `/DEBUG:GHASH` target (e.g., `chrome.dll.pdb`: 2.44 GiB
  vs `lld-link` 2.98 GiB), while PE outputs are ~3%–7% larger.
- **Opt-in `-C target-cpu=native` (⁶):** Dedicated 5-rep rotated A/B comparing
  portable `mold-link` vs `RUSTFLAGS="-C target-cpu=native"` on the same Ryzen 9
  9950X3D. Native was faster in **16/18 cells** with a **0.81% geometric mean
  reduction** (1.008x, up to **-2.2%** on `mysqld/ghash` and **-2.1%** on
  `clang/none`) — modest because hot CodeView scanning already uses
  runtime-dispatched SIMD (`fearless_simd`).
- ¹ MSVC `link.exe` failed with `LNK1107` on `translator_gn.lib`. ² `radlink`
  emitted a truncated 7.6–8.2 KiB PE stub. ³ MSVC `link.exe` failed with
  `LNK1227` (conflicting weak external). ⁴ `lld-link` failed writing the >4 GiB
  PDB (`Stream Error: The stream is too short`). ⁵ `bald-pe` failed with
  `PDB type stream exceeds 4 GiB`.

**Persistent daemon mode (1-file edit-relink on `chrome.dll`)**

With `mold-link --daemon-start` and `MOLD_DAEMON=1`, modifying a single input
object (`dllmain.obj`) and relinking `chrome.dll`:

- `/DEBUG:NONE`: **0.33 s** median (in-place Delta PE patch)
- `/DEBUG:GHASH`: **4.61 s** median (cached objects/archives/selection/type merges + full PDB write)

## Why is `mold-link` so fast?

`mold-link` builds on upstream `mold`'s core philosophy — pervasive parallelism
and cache-friendly data structures (described in the upstream paper
*"mold: A Massively Parallel Linker"*,
[arXiv:2608.23228](https://arxiv.org/abs/2608.23228)) — and adds
Windows/COFF-specific optimizations:

- Parallel COFF object/archive parsing, sharded symbol tables, and parallel
  `/OPT:REF` + `/OPT:ICF` / `/OPT:SAFEICF`
- Parallel CodeView type merging (including `/DEBUG:GHASH` fast-path) and
  parallel MSF/PDB stream emission
- Optional Windows named-pipe daemon that retains parsed objects, archives,
  archive-selection results, type merges, and PE section layouts in memory so
  unchanged inputs do not have to be re-parsed and small edits can patch the PE
  image in place

## How to Build

### Prerequisites

- Windows x64
- Rust 1.95 or later (`x86_64-pc-windows-msvc` toolchain via
  [rustup](https://rustup.rs/))
- Visual Studio Build Tools / Windows SDK (for MSVC CRT and SDK libraries)

### Compile `mold-link`

The Cargo workspace sets `default-members = ["coff", "link"]`, so a plain
`cargo build --release` builds only `mold-link.exe` without compiling the
upstream ELF or Mach-O crates:

```powershell
git clone https://github.com/swallowvski/mold.git
cd mold
cargo build --locked --release
```

The executable is `target\release\mold-link.exe`.

> **For speed freaks chasing every last millisecond:** The default build is
> portable across x64 CPUs (with runtime-dispatched SIMD for hot CodeView
> paths). If you are building strictly for your own machine and want `rustc` to
> target your exact CPU instruction set (AVX2, BMI2, AVX-512, etc.), opt in to
> `-C target-cpu=native` before running `install-mold.ps1`:
>
> ```powershell
> $env:RUSTFLAGS = "-C target-cpu=native"
> cargo build --locked --release
> pwsh -File .\install-mold.ps1
> ```
>
> Do not distribute binaries built with `target-cpu=native` to other machines —
> they may crash with an illegal instruction on CPUs lacking the same
> extensions.

### Install `mold-link`

Run the Windows install script right after building:

```powershell
pwsh -File .\install-mold.ps1
```

By default, this installs:

- `%USERPROFILE%\.cargo\bin\mold-link.exe` (or `$env:CARGO_HOME\bin\mold-link.exe`)
- `%USERPROFILE%\.cargo\share\doc\mold\LICENSE`

Because Cargo's `bin` directory is already on `PATH`, `mold-link` is usable
immediately in the current shell without editing the Windows registry or
restarting your terminal.

Useful options for `install-mold.ps1`:

- `-Prefix <dir>`: Install under a custom directory (for example,
  `pwsh -File .\install-mold.ps1 -Prefix C:\tools\mold -AddToPath`).
- `-AddToPath`: Add `<Prefix>\bin` to the current user's `PATH` when using a
  custom `-Prefix`.
- `-CreateLldLinkAlias`: Also install an `lld-link.exe` hard link (falling back
  to a copy if needed) in `<Prefix>\bin` for build systems that look
  specifically for `lld-link.exe`.

You can also run `target\release\mold-link.exe` directly without installing it,
or build a distributable `.zip` and `.sha256` under `dist\` with:

```powershell
pwsh -File .\dist.ps1
```

## How to Use

<details><summary>Using with Clang (clang-cl), CMake, and Ninja</summary>

With `clang-cl`, pass `-fuse-ld=mold-link` (if `mold-link.exe` is on `PATH`) or
pass the full path:

```powershell
clang-cl main.cpp -fuse-ld=mold-link
clang-cl main.cpp -fuse-ld=C:/path/to/mold-link.exe
```

With **CMake + Ninja** (using `clang-cl` or MSVC `cl`), configure the linker at
configure time:

```powershell
cmake -G Ninja -B build `
  -DCMAKE_LINKER=mold-link.exe
```

When using `clang-cl` as the compiler in CMake, you can also pass `-fuse-ld`:

```powershell
cmake -G Ninja -B build `
  -DCMAKE_C_COMPILER=clang-cl `
  -DCMAKE_CXX_COMPILER=clang-cl `
  -DCMAKE_EXE_LINKER_FLAGS="-fuse-ld=mold-link" `
  -DCMAKE_SHARED_LINKER_FLAGS="-fuse-ld=mold-link"
```

If a build system hardcodes `lld-link.exe`, install into a dedicated directory
with `-CreateLldLinkAlias` and prepend that directory to `PATH`:

```powershell
pwsh -File .\install-mold.ps1 -Prefix C:\tools\mold-lld -CreateLldLinkAlias
$env:PATH = "C:\tools\mold-lld\bin;$env:PATH"
```

</details>

<details><summary>Using with Visual Studio / MSBuild</summary>

MSBuild invokes the linker configured by `LinkToolExe` and `LinkToolPath`. You
can override them on the command line:

```powershell
msbuild MySolution.sln /p:Configuration=Release /p:Platform=x64 `
  /p:LinkToolExe=mold-link.exe `
  /p:LinkToolPath=%USERPROFILE%\.cargo\bin
```

Or add a `Directory.Build.props` next to your `.sln` / `.vcxproj` files:

```xml
<Project>
  <PropertyGroup Condition="'$(Platform)' == 'x64'">
    <LinkToolExe>mold-link.exe</LinkToolExe>
    <LinkToolPath>$(USERPROFILE)\.cargo\bin</LinkToolPath>
  </PropertyGroup>
</Project>
```

</details>

<details><summary>If you are using Rust (Cargo)</summary>

Unlike Linux — where `rustc` invokes `cc` and takes `-C link-arg=-fuse-ld=mold`
— on Windows MSVC (`x86_64-pc-windows-msvc`), `rustc` invokes the linker
directly (`link.exe` by default).

Create `.cargo\config.toml` in your project directory with:

```toml
[target.x86_64-pc-windows-msvc]
linker = "mold-link.exe"
```

If `mold-link.exe` is not on your `PATH`, specify its full path instead:

```toml
[target.x86_64-pc-windows-msvc]
linker = "C:/tools/mold/bin/mold-link.exe"
```

To use `mold-link` for all Rust projects on your machine, put the same snippet
in `%USERPROFILE%\.cargo\config.toml`.

To try `mold-link` for a single shell session without editing any config file:

```powershell
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = "mold-link.exe"
cargo build
```

</details>

<details><summary>If you are using Nim</summary>

Create `config.nims` in your project directory (or
`%USERPROFILE%\.config\config.nims` for all projects):

```nim
when defined(windows) and defined(amd64) and findExe("mold-link.exe").len > 0:
  when defined(vcc):
    switch("vcc.linkerexe", "mold-link.exe")
  elif defined(clang_cl):
    switch("passL", "-fuse-ld=mold-link")
```

Make sure `mold-link.exe` is on `PATH` (as installed by `install-mold.ps1`).

</details>

<details><summary>Persistent daemon mode (fast incremental rebuilds)</summary>

Windows process creation and cold object/archive parsing add overhead on every
rebuild. `mold-link` includes an optional local named-pipe daemon that keeps
parsed inputs, archive selection, type merges, and PE layouts cached in memory:

```powershell
# Start the background daemon
mold-link --daemon-start

# Route subsequent links through the daemon
$env:MOLD_DAEMON = "1"
```

Supported `MOLD_DAEMON` values:

- `1` / `true`: Use the daemon if running; fall back to a standalone link
  otherwise.
- `auto` / `start`: Automatically start the daemon if it is not running yet.
- `require`: Require the daemon and fail if it cannot be reached.

Daemon control flags:

```powershell
mold-link --daemon-start    # Start the daemon in the background
mold-link --daemon-status   # Print cache statistics and memory usage
mold-link --daemon-clear    # Clear cached inputs and layouts without stopping
mold-link --daemon-stop     # Gracefully stop the daemon
mold-link --daemon          # Run the daemon in the foreground
```

You can also opt into the daemon for a single command with `--use-daemon`, or
isolate separate daemon instances with `--daemon-pipe=<name>` (or the
`MOLD_DAEMON_PIPE` environment variable).

</details>

<details><summary>GitHub Actions (Windows CI)</summary>

You can build and activate `mold-link` in a Windows GitHub Actions workflow:

```yaml
- name: Build and install mold-link
  shell: pwsh
  run: |
    git clone --depth 1 https://github.com/swallowvski/mold.git C:\mold-src
    cargo build --manifest-path C:\mold-src\Cargo.toml --locked --release
    pwsh -File C:\mold-src\install-mold.ps1

- name: Build project with mold-link
  shell: pwsh
  env:
    CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER: mold-link.exe
  run: cargo build --release
```

</details>

<details><summary>Verify that you are using mold-link</summary>

1. **Via timing diagnostics (`MOLD_TIME`)** — works for any link (with or
   without PDB):

   ```powershell
   $env:MOLD_TIME = "1"
   cargo build
   ```

   When `mold-link` runs, it prints a per-pass timing breakdown to stderr.

2. **Via PDB metadata (`llvm-pdbutil`)** — for builds with `/DEBUG`:

   `mold-link` records itself as the `* Linker *` module producer (`S_COMPILE3`)
   inside the generated `.pdb` file:

   ```powershell
   llvm-pdbutil dump --symbols <output.pdb> | Select-String "mold-link"
   ```

</details>

<details><summary>Supported features and current limitations</summary>

**Supported:**

- Windows x64 (`AMD64`) PE32+ executables (`.exe`) and DLLs (`.dll`)
- `link.exe` / `lld-link` command-line options and nested `@file` response files
- Static `.lib` archives, thin archives, `/WHOLEARCHIVE`, `.drectve` directives,
  weak externals, and `/ALTERNATENAME:`
- Import libraries (consumption and `.lib` generation), `/DEF:`, `/EXPORT:`,
  and `/DELAYLOAD:`
- Dead-code elimination (`/OPT:REF`), COMDAT folding (`/OPT:ICF`,
  `/OPT:SAFEICF`), base relocations, `/GUARD:CF`, Windows resources (`.res`),
  and manifests (`/MANIFEST`, `/MANIFESTINPUT:`)
- PDB generation (`/DEBUG`, `/DEBUG:FULL`, `/DEBUG:GHASH`, `/DEBUG:NONE`)
- Optional persistent daemon (`--daemon-start`) with in-place Delta PE patching

**Current limitations:**

- **Target architecture:** x64 (`AMD64`) only; x86 (`i386`) and Windows ARM64
  are not yet implemented.
- **LTO / LTCG:** Whole-program LTO/LTCG bitcode objects (`/LTCG`) are not
  supported; link regular COFF `.obj` files.

</details>

## Testing

```powershell
# Run mold-coff unit tests and mold-link integration tests
cargo test --locked

# Run release-mode daemon integration tests
cargo test --release --locked -p mold-link --test daemon

# Verify that the full workspace (including upstream ELF/Mach-O crates) checks cleanly
cargo check --locked --workspace
```

## Upstream Attribution

This project is forked from [rui314/mold](https://github.com/rui314/mold),
created by Rui Ueyama. The shared infrastructure in `common/` (memory-mapped
I/O, parallel utilities, diagnostics, and output helpers) and the overall
workspace architecture come from upstream `mold`.

For official Linux/macOS builds, upstream documentation, or to sponsor the
original `mold` project, please visit
[github.com/rui314/mold](https://github.com/rui314/mold).

## License

This project is distributed under the **MIT License** — see [LICENSE](LICENSE)
for the full text.

In accordance with the MIT License, the original copyright notice
(`Copyright (c) 2023 Rui Ueyama`) and permission notice from upstream `mold` are
preserved in [LICENSE](LICENSE).
