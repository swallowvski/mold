# mold COFF/PE 実装 進捗記録

## 基点

- リポジトリ: `C:/Users/taill/source/mold`（`git rev-parse --show-toplevel` の表示）
- ブランチ: `main`
- 基点コミット: `331ac663668dc0b1f4949403854613b9b1913025`（"Fix CI"）
- ここまでのコミット（`git log --oneline 331ac66..`）: `c54e0f9f9` 段階1（1A〜1E と Windows 固有の修正）、`e53e55b6a` 段階0の計測系と `mold-link` の `--help`、`d5339f3d1` 段階2の読み取り（2A アーカイブ、2B-i インポート）と `inspect-import` 例。
- 作業開始時の `git status --short --untracked-files=all`: `?? AGENTS.md` のみ。既存の COFF 実装なし。
- 変更前ワークスペースメンバー（`Cargo.toml`）: `["cli", "common", "elf", "macho", "arch/*", "tests"]`。`coff/` は未作成だった。
- ソース規模（参考）: `common` 28ファイル/4572行、`elf` 80ファイル/37532行、`macho` 71ファイル/41900行、`cli` 3ファイル/167行、`tests` 4ファイル/1106行。
- 既存のテスト配置: `tests/elf/*.sh` とランナー `tests/elf.rs`（パッケージ `mold-tests`、`cli/integration.rs` が `tests/elf` を実行）。 crate 内部のロジックのテストは `#[cfg(test)] mod tests` を同じファイルに置く作法（`elf/symbol.rs`, `common/glob.rs`, `macho/tapi.rs` など）。COFF のフィクスチャは `tests/coff/fixtures/rel32/`。
- CI の実行情報: `cargo build --locked`、`cargo check --locked --workspace --all-targets`、`cargo test --locked -p mold-common -p mold-elf -p mold-tests -p mold --lib --test integration`。Windows のビルドのみ `build-windows.ps1`（`cargo build --release --locked --package mold` → `mold.exe`）。テスト実行の CI は Linux/macOS。
- `rust-toolchain.toml` は channel = "stable"、`rustfmt.toml` は `use_small_heuristics = "Max"`（幅100）、`use_field_init_shorthand = true`。

## 検証環境

- Windows ネイティブ（pwsh）。**WSL はこのセッションからアクセス不可**（`wsl.exe -l -v` → `Wsl/E_ACCESSDENIED`）。当面すべてネイティブ Windows で検証する。
- rustc 1.100.0 / cargo 1.100.0（`stable-x86_64-pc-windows-msvc`）。
- Visual Studio Community 2026（`C:\Program Files\Microsoft Visual Studio\18\Community`）。MSVC toolset 14.16.27023 / 14.50.35717。`cl.exe`, `link.exe`, `ml64.exe`, `lib.exe`, `dumpbin.exe` は `VC\Tools\MSVC\14.50.35717\bin\Hostx64\x64`。`VC\Tools\Llvm\**\bin` は clang-format/tidy のみ。
- rustup 同梱（PATH 外）: `...\lib\rustlib\x86_64-pc-windows-msvc\bin\` の `llvm-readobj.exe`, `llvm-objdump.exe`, `rust-lld.exe`（`-flavor link` で COFF ドライバが起動する汎用ドライバ）など。`clang` / `llvm-mc` は同梱されない。
- 1A で winget（v1.29.380）から `LLVM.LLVM` 23.1.6 を導入済み → `C:\Program Files\LLVM\bin` に `clang.exe`（Target: x86_64-pc-windows-msvc）、`lld-link.exe`（LLD 23.1.6）、`llvm-readobj.exe`, `llvm-objdump.exe`。**MSI は PATH を登録しない**ため、`HKCU\Environment` の Path に `C:\Program Files\LLVM\bin` を追記し、`WM_SETTINGCHANGE` をブロードキャストした後で DSH を再起動した。現在は**新規シェルでもこのセッションでも `clang` / `lld-link` / `llvm-readobj` が素の名前で解決できる**（AGENTS.md のコマンドをそのまま実行して通過）。残る注意:
  - User PATH の末尾に `;` が残り空エントリが1つある（カレントディレクトリが検索対象に入る挙動。不要なら `-split ';' | ? { $_ }` で掃除）。
  - `cl.exe` / `link.exe` / `ml64.exe` は PATH に無い（MSVC は vcvars 前提）。段階0で `link.exe` を測るときは `VC\Auxiliary\Build\vcvars64.bat` 経由かフルパス。
  - `mold-link.exe` / `mold.exe` は `target\debug\` または `target\release\` にあり、意図通り PATH 外。コマンド例はフルパスで書く。
  - テストは `MOLD_COFF_CLANG` / `MOLD_COFF_LLD_LINK` / `MOLD_COFF_READOBJ` でツールを指定できる（PATH に無い環境向けの逃げ道。現在は不要）。
- rustc の既定リンカー（x86_64-pc-windows-msvc）は `link.exe` のまま（実測で確認）。段階0は `link.exe` と `lld-link.exe` の両方を測る。
- 実行確認の作法: `Start-Process -Wait -PassThru` はこの環境でハングするため **直接起動して `$LASTEXITCODE`** を読む。

## 完了したタスク

### 1A — アセンブリ入力2本と参照出力の再現手順（状態: 完了）

合格条件: 入力を COFF にアセンブルし、`entry.obj` に `IMAGE_REL_AMD64_REL32` を確認、`lld-link` で参照 PE32+ を生成。→ 満たした。

作成ファイル: `tests/coff/fixtures/rel32/entry.s`（`.globl entry` / `jmp answer`）、`tests/coff/fixtures/rel32/answer.s`（`movl $42, %eax` / `ret`）。生成した `.obj` / `.exe` は一時ディレクトリのみ。

実測:

- `entry.obj` 303 B。`Machine 0x8664`、`SectionCount 3`、`PointerToSymbolTable 0x9B`、`SymbolCount 8`、`StringTableSize 4`、`OptionalHeaderSize 0`。
  - `.text`: `RawDataSize 5`、`PointerToRawData 0x8C`、`PointerToRelocations 0x91`、`RelocationCount 1`、`Characteristics 0x60300020`。ほかに `.data`(0x40) / `.bss`(0x80) が長さ0。
  - 再配置 `0x1 IMAGE_REL_AMD64_REL32 answer`。シンボル: セクション定義3（aux 1件ずつ）、`entry` External(sec 1)、`answer` External + sec 0。
- `answer.obj` 276 B。`.text` 6 B（`b8 2a 00 00 00 c3`）、再配置0、`answer` External(sec 1, value 0)。
- `ref.exe` 1024 B。`Magic 0x20B`、`Machine 0x8664`、`Subsystem CUI(3)`、`AddressOfEntryPoint 0x1000`、`ImageBase 0x140000000`、`SectionAlignment 4096`、`FileAlignment 512`、`SizeOfHeaders 512`、`SizeOfImage 8192`、`Characteristics 0x8120`（`/FIXED` 由来の `RELOCS_STRIPPED` もファイル側に立つ）、`SectionCount 1`、データディレクトリは全て0。
- `ref.exe` の `.text` は RVA `0x1000` / ファイルオフセット `0x200`、バイト列 `e9 03 00 00 00 cc cc cc b8 2a 00 00 00 c3`。LLD は `answer` を RVA `0x1008` に置き（`entry` 直後の 0x1005 ではない）、`jmp` 変位は `+3`、間3バイトは int3。→ 1D では「`answer` の RVA −（再配置フィールド直後の RVA）」を自前の配置で一致させればよい（LLD と同じ配置は要求しない）。
- ネイティブ実行で `ref.exe` の終了コード **42**（1E の条件を先取り確認）。

再現コマンド（`$llvm = 'C:\Program Files\LLVM\bin'`）:

```powershell
$llvm = 'C:\Program Files\LLVM\bin'
$fixture = (Resolve-Path 'tests/coff/fixtures/rel32').Path
$out = New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString()))
Push-Location $out.FullName
try {
  & "$llvm\clang.exe" --target=x86_64-pc-windows-msvc -c (Join-Path $fixture 'entry.s') -o entry.obj
  & "$llvm\clang.exe" --target=x86_64-pc-windows-msvc -c (Join-Path $fixture 'answer.s') -o answer.obj
  & "$llvm\llvm-readobj.exe" --headers --symbols --relocations entry.obj
  & "$llvm\lld-link.exe" /MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:entry /NODEFAULTLIB /FIXED /OUT:ref.exe entry.obj answer.obj
  & "$llvm\llvm-readobj.exe" --file-headers --section-headers ref.exe
  & .\ref.exe; $LASTEXITCODE
} finally { Pop-Location }
```

### 1B — `coff/` のワークスペース登録と最小 COFF リーダー（状態: 完了）

合格条件: フィクスチャから `.text`、シンボル、再配置レコードを読み出せる。切り詰めた入力を診断付きで拒否できる。→ 満たした。

変更ファイル:

- `Cargo.toml` — `members` に `"coff"` を追加。`workspace.dependencies` には `mold-coff` を**入れていない**: 段階1の入口バイナリ（1C）が参照するまで未使用となり cargo が `unused workspace dependency` を毎回出すため。
- `Cargo.lock` — `mold-coff` のエントリ追加（`mold-common` に依存）。`--locked` の CI に対応するため意図的に差分として残す。
- `coff/Cargo.toml` — パッケージ `mold-coff`。依存は `mold-common` のみ。
- `coff/lib.rs` — モジュール構成（`coff` / `consts` / `reader`）と、段階1が扱う範囲・後段で扱う範囲の宣言。
- `coff/coff.rs` — リトルエンディアン整数 `U16`/`U32`/`I16`（`macho/macho.rs` の `le_integer!` と同じ作り方。アライン1で入力内にそのままビューできる）、`FileHeader`(20) / `SectionHeader`(40) / `SymbolRecord`(18) / `Relocation`(10) を `FileRecord` として定義し、`const _: () = assert!(...)` でサイズとアラインを固定。`padded_name`、`section_alignment`（ALIGN 指定の復号、未指定は AMD64 の既定 16）。
- `coff/consts.rs` — PE/COFF の定数（段階1で読むものを中心に、COMDAT 選択子やマシン種も先に定義）。`machine_name` で診断に語名を与える。
- `coff/reader.rs` — `parse(name, bytes) -> Result<Object, ReadError>`。
  - セクション・シンボル・再配置は**入力バイト列のビュー**（コピーしない）。ELF/Mach-O リーダーと同じ方針。
  - ヘッダーが示す全オフセットは `slice_at` で範囲検査し、`{file}: the symbol table at 0x… runs past the end of the file: it would end at N, but the file is M bytes` のように**ファイル名・対象・必要長・実長**を diagnostics に出す。`{file}({section}):` の形でセクション名も添える。
  - 補助シンボルレコードは読み飛ばすがバイト列は `Symbol::aux` として保持（COMDAT/弱外部で使う）。行番号レコードは無視。
  - 形式識別: オブジェクトは magic を持たないので、`SizeOfOptionalHeader != 0` ならイメージとして拒否。マシンが AMD64 でない／`IMAGE_FILE_BYTES_REVERSED_*` も原因付きで拒否。`LNK_NRELOC_OVFL` は未対応と明示。
  - 長い名前: セクション名 `/N` と、名前欄が全ゼロのシンボル（`Value` が string table のオフセット）を解決。オフセットが範囲外ならエラー。
  - 再配置の `SymbolTableIndex` が範囲内かをリーダーで検証（後段の解読が索引を信用できる状態にしておく）。
  - テストは `#[cfg(test)] mod tests`（elf/macho の作法と同じ場所）。フィクスチャの `.s` を**テスト実行時に clang でアセンブル**し、一時ディレクトリに `.obj` を作る（生成物をツリーに置かない）。アセンブラが見つからない環境では skip を印刷して戻る。`MOLD_COFF_CLANG` / `CLANG` でパスを上書きできる。

テスト8件と結果（`test result: ok. 8 passed; 0 failed`）:

| テスト | 確認していること |
| --- | --- |
| `entry_obj_is_read` | `.text` の内容が `e9 00 00 00 00`、アライン4、再配置1件（VA 1、`REL32`、`answer` の索引）、`answer` は sec 0 で未定義・`entry` は sec 1 定義。論理シンボル5件＝生レコード8件（aux 3件）、aux の最初の4バイトはセクション長5。string table 長4 |
| `answer_obj_is_read` | `.text` が `b8 2a 00 00 00 c3`、再配置なし、`answer` は sec 1 の定義 |
| `every_truncation_is_refused` | 0..303 バイトの**全て**の切り詰めが `Err` で、メッセージがファイル名始まり（パニックなし） |
| `an_image_is_not_an_object` | `SizeOfOptionalHeader` を 240 に書き換えると "not an object file" |
| `other_machines_are_refused` | `0x14c` を "i386" 付きで拒否 |
| `a_symbol_table_outside_the_file_is_refused` | `PointerToSymbolTable` を範囲外にすると "symbol table" 付きで拒否 |
| `a_relocation_without_a_symbol_is_refused` | 索引 9999 → `entry.obj(.text)` と "symbol table" を含むエラー |
| `long_section_names_are_resolved` | clang が出す `/4` を解決し `.text$.a_long_name` になる（生ヘッダーが `/` 始まりであることも確認） |

実行コマンドと結果:

```powershell
$env:MOLD_COFF_CLANG = 'C:\Program Files\LLVM\bin\clang.exe'
cargo fmt -p mold-coff              # exit 0
cargo test -p mold-coff             # 8 passed, 警告なし
cargo fmt --check -p mold-coff      # exit 0
cargo check --locked --workspace --all-targets   # Finished, exit 0
cargo test --locked -p mold-elf --lib            # 13 passed; 0 failed
cargo test --locked -p mold-common --lib         # 20 passed; 1 failed（下記）
```

`cargo check --workspace --all-targets` 中の `mold-tests` の `unused dependency libc / serde_json` 警告は**本変更从前からのもの**（`macho` モジュールが macOS 限定でコンパイルされないため）。

### この回の作業 2件: 引き継いだ不具合の修正と 1C

### 1) `mold-common` の `path::tests::clean_paths` が Windows で失敗

- 修正前の再現: `cargo test --locked -p mold-common --lib path::` →
  `assertion left == right failed / left: "a\c" / right: "a/c"`（`common/path.rs:41`）。
- 最小入力: `path_clean("a/./b/../c")`。
- 原因の切り分け: `clean_path` の戻り値は OS に渡すパス（`elf/cmdline.rs:1944` の `-L` 正規化、`elf/passes.rs:4397` の `--dependency-file`、`common/mapped_file.rs:292` の chroot 結合）と診断表示（`elf/input_files.rs:863`）に使われる。よって **ホストの区切り文字で描画されるのは正しい**。テスト側が Unix 描画を前提にしていた。
- 対応: `common/path.rs` のテストを `host()` ヘルパーでホスト描画に修正（`.` と `..` の語彙的解決という本来の意図を全ホストで検証し続ける）。関数の挙動は変えていない。
- 確認: 同じ入力で `path_clean("a/./b/../c")` は Windows では `"a\c"` となり、`-p mold-common --lib` は **22 passed; 0 failed**。

### 2) 同じ `clean_path` を使う `--repro` の tar エントリ名（実バグ）

- `common/tar.rs::encode_path` は POSIX 形式の tar にホストの区切り文字を書いていた。Windows では `--repro` の `.repro.tar` に `out.repro\sub\x.obj` のような名前が入り、解凍側が名前を復元できない。
- 修正: Windows では区切りを `/` に置換（`\` は Windows のファイル名に現れないので安全）。Unix では名前中の `\` をそのまま残す。PAX の長さ計算と `hdrcharset=BINARY` 判定は実際に書くバイト列に対して行う。
- 回帰テスト: `entry_paths_use_posix_separators`（`Path::new("sub").join("x.obj")` から ` path=out.repro/sub/x.obj` になる／`.` と `..` の解決／PAX レコード先頭の長さが実長と一致）。
- `common/` の変更なので既存バックエンドのテストも実行: `-p mold-elf --lib` **13 passed**、`-p mold-macho --lib` **13 passed**（Windows で）。

### 1C — 最小 PE32+ ライターと `mold-link` の入口（状態: 完了）

合格条件: `answer.obj` を `/ENTRY:answer` でリンクし、PE ヘッダーと `.text` を構造検査できる。→ 満たした。

変更ファイル:
- `Cargo.toml` / `Cargo.lock` — `members` に `"link"`、`workspace.dependencies` に `mold-coff`（`mold-link` が初めて使う）。
- `coff/coff.rs` — `U64` を追加。`DataDirectory`(8) と `OptionalHeader64`(240) を `FileRecord` + `const assert` で定義。
- `coff/consts.rs` — サブsystem種、`IMAGE_DLLCHARACTERISTICS_*`、`IMAGE_NUMBEROF_DIRECTORY_ENTRIES`、`DOS_STUB_SIZE`、既定値 `DEFAULT_IMAGE_BASE = 0x1_4000_0000` / `DEFAULT_SECTION_ALIGNMENT = 4096` / `DEFAULT_FILE_ALIGNMENT = 512`。
- `coff/writer.rs` — `build(&Options, &mut [OutputSection]) -> Result<Vec<u8>, WriteError>`。
  - エントリーは `EntryRef { section, offset }`（セクション番号と内側のオフセット）で受け取る。RVA は `build` が割り当てるので、配置前のアドレスを呼び出し側が書き込めない。実際に RVA を先に渡す設計にしたとき `AddressOfEntryPoint` が 0 になり、できた .exe は起動時アクセス違反 `0xC0000005` を返した（テストが捕まえた）。
  - メモリ側 `SectionAlignment` とファイル側 `FileAlignment` の二つのアドレス空間に配置し、`SizeOfImage` / `SizeOfHeaders` / `SizeOfCode` / `SizeOfInitializedData` / `BaseOfCode` を算出。
  - コードセクションのパディングは `0xcc`（int3）。参照出力と同じバイト列になった。
  - 画像のセクションヘッダーにアラインメントビットを持たせない（オブジェクト側の `IMAGE_SCN_ALIGN_*` はマスクして落とす）。
  - 拒否: 8文字を超えるセクション名（長名はオブジェクト側の機能）、0または2の冪でない整列、`SectionAlignment < FileAlignment`、画像に無いセクション名／セクション長を超えるエントリー。
- `link/main.rs`（`mold-link`）— `link.exe` 形式のオプション解析、`MappedFile` で読み `reader::parse` へ、名前の同じセクションを連結して配置、`/ENTRY:<symbol>` を `EntryRef` に解決、`writer::build` の結果を `common::output_file::OutputFile`（一時ファイル→リネーム）で書く。
  - 受け付けるのは `/MACHINE:X64|AMD64`、`/SUBSYSTEM:CONSOLE|WINDOWS`、`/ENTRY:`、`/NODEFAULTLIB`、`/FIXED[:YES|:NO]`、`/NOLOGO`、`/OUT:` と位置引数。`-` も `/` も可。
  - 段階の境目は名前を挙げて拒否: 未知のオプション（`/DEFAULTLIB` など）、`@file`（段階3）、`.lib`/アーカイブ（段階2）、`/FIXED:NO`（ASLR とベース再配置は段階2）、**再配置のある入力**（段階1D）。
  - 単体テスト3件: オプションの読み取り、`/FIXED:NO` の扱い、未対応の拒否。

検証コマンドと結果:

```powershell
cargo fmt --check -p mold-common -p mold-coff -p mold-link            # exit 0
cargo clippy --locked -p mold-coff -p mold-link --all-targets          # 新規 crate の警告なし
cargo test --locked -p mold-coff -p mold-link                          # 11 passed / 3 passed
cargo test --locked -p mold-common -p mold-elf -p mold-macho --lib     # 22 / 13 / 13 passed
cargo check --locked --workspace --all-targets                         # Finished, exit 0

$llvm = 'C:\Program Files\LLVM\bin'
$mold = 'C:\Users\taill\source\mold\target\debug\mold-link.exe'
& $mold /MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:answer /NODEFAULTLIB /FIXED /OUT:mold.exe answer.obj
& "$llvm\lld-link.exe" /MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:answer /NODEFAULTLIB /FIXED /OUT:ref.exe answer.obj
& "$llvm\llvm-readobj.exe" --file-headers --section-headers mold.exe
& "$llvm\llvm-readobj.exe" --file-headers --section-headers ref.exe
& .\mold.exe; $LASTEXITCODE    # 42
```

実測:
- `llvm-readobj --file-headers --section-headers` の**項目差は 0**。両者同じ: Machine AMD64、Magic 0x20B、SectionCount 1、OptionalHeaderSize 240、AddressOfEntryPoint 0x1000、BaseOfCode 0x1000、ImageBase 0x140000000、SectionAlignment 4096、FileAlignment 512、SizeOfImage 8192、SizeOfHeaders 512、Subsystem CUI、`.text` の VirtualSize 0x6・VirtualAddress 0x1000・PointerToRawData 0x200。
- サイズ 1024 B、`.text@0x200` のバイト列 `b8 2a 00 00 00 c3 cc cc cc cc cc cc` も参照と一致。
- ヘッダー全体のバイト差は 122 バイトだが、原因は DOS スタブの違い（`e_lfanew` が自前 0x40 対 LLD 0x78）にともなうヘッダー位置のずれ、`TimeDateStamp`（自前は決定出力のため 0）、リンカーバージョン、セクションのアラインメントビット。AGENTS.md はバイト一致を要求しない。
- **ネイティブ実行で `mold.exe` の終了コード 42**（1E の条件を先行確認）。
- 失敗系はすべて exit 1、しかも**既存の出力は壊れない**（存在しない入力を与えても既存の `ref.exe` は 1024 B のまま）。

### 1D — 複数オブジェクト間の外部シンボル解決と `IMAGE_REL_AMD64_REL32` の適用（状態: 完了）

合格条件: 2つの `.obj` をリンクし、分岐先が `answer` の位置と一致する。`answer.obj` を省くと未解決シンボルで失敗する。→ 満たした。

変更ファイル:
- `coff/relocate.rs`（新規）— `Site`（出力セクション番号・セクション内のオフセット・型）と `Target`（同じ形の到達点）を受け取る `apply`。`REL32` と `REL32_1..5` のみ適用する。**基準はフィールドの直後**（`site + 4`、`REL32_n` はさらに `n` 進める）で、**加数はフィールドに既に入っている値**（COFF の x64 相対型には addend フィールドが無い）。`ADDR32NB` はベース再配置（段階2）待ち、`SECTION`/`SECREL` はアンワインド・デバッグ情報側の consumers 待ちと明示。フィールドがセクションを超える場合と、変位が 32 ビットに収まらない場合はエラー。テスト5件（基準・加数・`REL32_3` の偏り・別セクション対象・未対応/範囲外）。
- `coff/reader.rs` — `Object::symbol_at(record_index)` を追加。テストで `symbol_at(7) == answer`（生索引）、`symbol_at(1)`（補助レコード）は None、`symbol_at(8)`（範囲外）は None を確認。
- `coff/writer.rs` — `build` を `place`（RVA とファイルオフセットの割り当て、`Layout { entry_rva, size_of_image, size_of_headers, file_len }`）と `write`（ヘッダーと内容の直列化）に分割。配置 → 再配置 → 出力 の順を構造で強制する（`build` は両者を順に呼ぶだけ）。
- `link/main.rs` — `collect_definitions`（`IMAGE_SYM_CLASS_EXTERNAL` かつ定義済みのみ。**セクション定義の `.text`/`.data`/`.bss` は static なので名前空間に入れない**。重複定義は両方のファイル名を挙げて失敗）、`definition_of`（同じオブジェクト内の定義は配置から、未定義は名前で検索）、`apply_relocations`（サイトの生成 → `relocate::apply`）。

COFF 特有の罠（次の人のために）: 再配置の `SymbolTableIndex` は**補助レコードを数えた生索引**で、補助レコードを畳んだ論理シンボル配列を直接索引すると壊れる。実際に `entry.obj` では `answer` の生索引が 7 なのに論理シンボルは 5 個で、最初に直接索引したとき `index out of bounds: the len is 5 but the index is 7` で panic した。`symbol_at`（生索引 → シンボル、`partition_point` で範囲照合）で解決した。

検証コマンドと実測:

```powershell
$mold = 'C:\Users\taill\source\mold\target\debug\mold-link.exe'
& $mold /MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:entry /NODEFAULTLIB /FIXED /OUT:mold.exe entry.obj answer.obj
& "$llvm\llvm-objdump.exe" -d mold.exe
& .\mold.exe; $LASTEXITCODE
```

- 自前の出力: `140001000: e9 0b 00 00 00  jmp 0x140001010`、`0x140001010` に `movl $0x2a, %eax` と `retq`（= `answer`）。**分岐先が `answer` の位置と一致**。変位 `0xb` = 0x1010 − 0x1005。
- 参照（lld-link）: `answer` は `0x140001008`、変位 `+3`。配置は LLD と一致させない方針なので差は許容（AGENTS.md もバイト一致を要求しない）。自前はコードチャンクを 16 バイト境界に寄せている。
- **ネイティブ実行で `mold.exe` の終了コード 42**（参照も 42）。
- `answer.obj` を省く: `mold: fatal: entry.obj(.text): undefined symbol: answer`、exit 1、**出力ファイルは作られない**（lld-link も exit 1）。
- 入力順を逆転（`answer.obj entry.obj`）: exit 0、実行して 42。名前解決は入力順に依存しない。
- 重複定義（`answer.obj` とコピー `dup.obj`）: `mold-link: dup.obj: answer is defined by both answer.obj and dup.obj`、exit 1。
- テスト: `mold-coff` **16 passed**（reader 8 / writer 3 / relocate 5）、`mold-link` **3 passed**、`mold-common` 22・`mold-elf` 13・`mold-macho` 13 passed。`cargo fmt --check` と `cargo clippy --locked -p mold-coff -p mold-link --all-targets` は新規 crate に警告なし。`cargo check --locked --workspace --all-targets` exit 0。

### 1E — 段階1の統合検証（状態: 完了。**段階1（1A〜1E）完了**）

AGENTS.md の完了チェックを、ネイティブ Windows 上で実行するテストとして固定した。mold の shell テストsuite（`tests/elf/*.sh`）は bash と ELF ツールチェーンを要するので Windows では動かせず、COFF 側は Rust の統合テストにした（bash 依存なし、`cargo test` で走る）。

新規: `link/tests/stage1.rs`（`[[test]]` 自動検出。`CARGO_BIN_EXE_mold-link` で自前のバイナリを呼ぶ）

| テスト | 確認内容 |
| --- | --- |
| `stage_one_links_where_lld_links` | 同一入力で `mold-link` と `lld-link` を呼び、ローダーが見る項目（Machine / Magic / Subsystem / ImageBase / SectionAlignment / FileAlignment / SizeOfHeaders / SizeOfImage / AddressOfEntryPoint / セクション数）が一致することを比較。`.text` が実行可能フラグを持つことを確認。さらに**各画像内で** `jmp` の変位を追って `b8 2a 00 00 00 c3`（`answer`）に着地することを検証（配置が違っても成立する検査）。`llvm-readobj --file-headers --section-headers` が `IMAGE_FILE_MACHINE_AMD64` / `Magic: 0x20B` / `IMAGE_SUBSYSTEM_WINDOWS_CUI` を報告することも確認。Windows では**両方の実行終了コード 42** を検証 |
| `a_missing_object_names_the_symbol_it_leaves_undefined` | `answer.obj` を省くと非0終了、stderr に `undefined symbol: answer`、**出力ファイルは残らない** |

- ツール解決: `MOLD_COFF_CLANG` / `MOLD_COFF_LLD_LINK` / `MOLD_COFF_READOBJ`、無ければ PATH 上の `clang` / `lld-link` / `llvm-readobj`。見つからない場合は skip を印刷して通す（mold のランナーがツールチェーン欠如のターゲットを skip するのと同じ）。**skip が見えないと誤解を招く**ので、検証実行時は `Select-String skipped` で確認する（実際、PATH に LLVM が無い状態で走った実行では reader テストが内部 skip していて、後に見た不具合を検出できていなかった）。
- 結果: `cargo test --locked -p mold-common -p mold-coff -p mold-link -p mold-elf -p mold-macho --lib --test stage1` → **22 / 16 / 3+2 / 13 / 13 passed、0 failed、skipped 表記なし**。`cargo fmt --check`（common, coff, link, cli）と `cargo clippy --locked -p mold-coff -p mold-link --all-targets` はクリーン、`git diff --check` もクリーン。
- 既知の配置差（一致させない）: 自前 `answer` RVA `0x1010`（コードチャンクを 16 バイト境界に寄せる）対 LLD `0x1008`。テストは配置非依存の検査にしている。

### このテストが捕まえた2件（テスト自体の実装ミス）

1. 2つのテストが同じ一時ディレクトリ（`mold-link-stage1-<pid>`）を使い、片方の `Drop` がもう片方の入力 `.obj` を消していた → 連名（pid + 連番）にして解消。
2. `Object::symbol_at` が**補助レコードの索引を親シンボルに寛容に解決**していた（`entry.obj` の record 1 は `.text` の aux）。COFF では索引はシンボル開始レコードだけを指すので、`sym.index == record_index` の厳密判定に修正。寛容なままなら、壊れたオブジェクトの aux バイトをシンボルとして読み、存在しない名前とセクションを捏造するところだった。

### release ビルド（未確認だった項目の解消）

```powershell
cargo build --release --locked -p mold -p mold-link    # 1m27s, exit 0
```
- `target\release\mold.exe` 32,546,816 B、`mold-link.exe` 560,640 B。`mold --version` → `mold 3.0.0 (331ac663668dc0b1f4949403854613b9b1913025; compatible with GNU ld)`。**既存の CLI は無傷**。
- 修正: `cli/build.rs` は ICF を `-Wl,--icf=all` で探していたが、MSVC では link.exe がその表記を「無効なオプション」として無視し LNK4044 を出す（探针は成功と読むので毎回警告が出ていた）。MSVC ターゲットでは追加しないよう条件を追加。実測で **rustc が MSVC リリースビルドで既に `/OPT:REF,ICF` を link.exe に渡している**ことを確認したので、機能を失ってもいない。再ビルドで警告は消えた。

### PATH の件（解消済み）

- `LLVM.LLVM` 23.1.6 の MSI は PATH を登録していなかった（HKLM/HKCU ともに無し）。原因はインストーラの既定動作で、「add to PATH」機能が入らないため。
- 対応: `HKCU\Environment` の Path に `C:\Program Files\LLVM\bin` を追記 → `SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, "Environment")` を発行 → DSH を再起動。.NET の `SetEnvironmentVariable` はブロードキャストしないので、**アプリを再起動しただけでは古い環境が残り続ける**（Explorer のキャッシュを使うため）。ここがはまりどころ。
- 確認（再起動後のセッションで、環境変数の設定も PATH の組み立ても一切せずに実行）: `clang` / `lld-link` / `llvm-readobj` / `llvm-objdump` が素の名前で解決、AGENTS.md の 1A 再現ブロックがそのままで exit 0、`cargo test --locked --workspace --lib` と `-p mold-link --test stage1` が全件 pass・skip 表記なし。

## 段階0: リンク単体の計測（状態: 完了）

スクリプト: `tools/coff-stage0.ps1`（コミット済み。成果物と中間物は `target/bench/stage0/` に置くので git 対象外）。

```powershell
pwsh -NoProfile -File tools/coff-stage0.ps1 -Units 300 -Functions 30 -Reps 3
# オブジェクトを作り直さずに再計測だけ:  -SkipGenerate
```

固定した入力（マニフェスト）:

- AMD64 COFF オブジェクト 300 個、各ユニット 30 関数。生成は `clang --target=x86_64-pc-windows-msvc -c -O1`（clang 23.1.6）。ユニットは 1 本ずつ前ユニットの関数を呼ぶ鎖になっており、クロスオブジェクトの未定義外部シンボルと `REL32` 再配置が実際に発生する。ユニット 0 に `main` がある（CRT スタートアップが要求するため）。オブジェクト合計 1,580,388 B。
- リンカへの引数は **clang ドライバが実際に出すコマンドラインから採った**（`-defaultlib:libcmt -defaultlib:oldnames`、`-libpath:` 5 本＝MSVC / Windows SDK / compiler-rt、オブジェクト 300 本、計 305 引数）。計測側が制御する `/OUT`・`/DEBUG*`・`/INCREMENTAL*`・`/NOLOGO` だけを差し替え、**両リンカには同一の応答ファイル**を渡した。link.exe には `vcvars64.bat` が作る環境（INCLUDE/LIB）を与える。
- 環境: ネイティブ Windows（WSL 経由なし）。`link.exe` 14.50.35717、`lld-link` 23.1.6。

実測（各構成 3 回。`first_ms` は 1 回目＝キャッシュが冷たい側、`best_ms`/`median_ms` はそれ以降）:

| 構成 | first ms | best ms | median ms | image | PDB |
| --- | --- | --- | --- | --- | --- |
| link.exe `/INCREMENTAL:NO /DEBUG:NONE` | 353.9 | 339.1 | 353.9 | 721,920 | 0 |
| link.exe `/INCREMENTAL:NO /DEBUG` | 392.3 | 392.3 | 401.6 | 1,107,968 | 7,704,576 |
| lld-link `/INCREMENTAL:NO /DEBUG:NONE` | 58.4 | **56.1** | 62.4 | 725,504 | 0 |
| lld-link `/INCREMENTAL:NO /DEBUG` | 109.0 | **105.1** | 109.0 | 1,114,112 | 7,798,784 |
| link.exe `/INCREMENTAL /DEBUG` (pass 1) | 409.8 | 409.8 | 409.8 | 1,526,784 | 8,876,032 |
| link.exe `/INCREMENTAL /DEBUG` (pass 2..) | 309.4 | 309.0 | 313.6 | 1,526,784 | 13,350,912 |

読み取り（段階2以降の合格線）:

- 超えるべき基準は link.exe ではなく **lld-link**。この入力で lld-link は link.exe の約 6.0 倍（PDB なし: 339 → 56 ms）、約 3.7 倍（PDB あり: 392 → 105 ms）。`mold-link` は同じ機能設定で **56 ms（PDB なし）／105 ms（PDB あり）** を下回ることが目標になる。
- lld-link にとって PDB 書き出しは 56 → 105 ms（+88%）。段階4の PDB 生成が安ければ、そこが最も分かりやすい勝ち筋。
- link.exe の増分リンクは「入力を変えずに再リンク」でも 410 → 309 ms（約 25%）で、PDB は 8.9 → 13.4 MB に膨らむ。`link.exe` に留まる動機にはならない。
- 計測した `bench.exe` は実行できて exit 0（数字は動く成果物に対するもの）。

この計測の留保:

- コーパスは合成。ユニット間の参照は 1 本ずつの鎖だけで、実プロジェクトのような密な参照グラフ・テンプレートの多様性・大きな `.data`/`.rdata`・多数の DLL インポートは無い。実プロジェクトを基準にする場合は `-Work` を変えて同じ手順で測れる。
- プロセス単体の wall time だけで、工程別（解析／解決／配置／再配置／出力）の時間は測っていない。段階4で比較するなら工程別の計測を足す。
- 3 回とも同じ実行セッションで回すので FS キャッシュは温かい。コールドスタートは `first_ms` に部分的に現れる（例: link.exe PDB なし 353.9 vs 339.1）。
- 再実行（`-SkipGenerate`）では lld-link が 63.9 ms（PDB なし）／112.6 ms（PDB あり）、link.exe が 336.8 ms／387.7 ms。上の表とは 10〜15% 違う。**比較は同じ実行内で取った組で読む**（この回は lld は link.exe の約 5.3 倍／約 3.4 倍）。

### 段階0の回の小さな手当て（`/HELP` と PATH）

- `mold-link` に `/HELP`・`/?`・`-h`・`--help` と `/VERSION`・`--version` を追加（それまでは未知オプション扱いのメッセージ出ていた）。usage には段階1の範囲と**まだやらない範囲**（`.lib`/アーカイブ、`@file`、ASLR/ベース再配置、IAT、COMDAT、アンワインド、PDB）を書いた。テスト1件追加。
- User PATH の末尾に残っていた空エントリ（`;`）を除去し `WM_SETTINGCHANGE` を再ブロードキャスト。`C:\Program Files\LLVM\bin` の登録はそのまま（このセッションの環境は次回起動時に反映される）。

## 段階2: SDK と CRT

### 2A — 静的 `.lib`（COFF アーカイブ）の読み出しとメンバ選択（状態: 完了）

新規: `coff/archive.rs`（コンテナ読み出し専用）、`link/tests/archive.rs`、`link/tests/common/mod.rs`（統合テスト共通の手当て: ツール解決・一時ディレクトリ・リンカ実行・画像読み返し・パターン検索。stage1.rs もこれを使うようにした）、`tests/coff/fixtures/archive/{entry.s,hidden.s,decoy.s,user.s}`。

実装:
- `coff/archive.rs` は `!<arch>` / `!<thin>` の**MSVC 系譜**だけを扱う。メンバ名は `/` 終端、長い名前は `//` 文字列表への `/オフセット`（MSVC の `lib.exe` は `/` 終端、`llvm-ar` は NUL 終端。**両方**読む）、索引メンバ（`/`）は読まない。メンバが必要かどうかの判断は**メンバ自身のシンボル表**から行うので、アーカイブ工具が書いた索引と食い違う余地がない。索引は計測後の高速化として置く（`archive.rs` 冒頭に明記）。
- メンバの分類: COFF オブジェクト（AMD64/i386/ARM64 の機械番号を持つ）／インポートライブラリのスタブ（`IMAGE_FILE_LIBRARY` 設定）／ディレクティブ（`/DEFAULTLIB`、`/LINKER`）やパス文字列（どちらもでない）。ディレクティブのようなテキストをファイルヘッダとして読むと機械番号を捏造してしまうため、機械番号の whitelist で弾く。
- `link/main.rs`: 入力は `!<arch>` ならアーカイブとして読み、**メンバは候補**として保持する。`select_members` が `link.exe` の規則どおりに、今未解決の名前を定義するメンバだけを順に取り込む（①メンバは高々1回取られる ②取ったメンバが新たな必要を作るので取り込むまで質問を繰り返す ③名前はソート順、ライブラリはコマンドライン順で走査するので、採用と出力順はハッシュ順やスレッド順に依存しない——AGENTS.md の 4 に対応）。`/ENTRY` のシンボルもライブラリに尋ねる。
- インポートライブラリの名前は `Library::imports` に控えておき、未解決の時に「`kernel32.lib` is offered only as an import; an import address table comes in a later stage-2 step」という形で**未対応の入力と対象が分かる**診断にする（段階1Until の「アーカイブは段階2で読む」拒否は削除）。

自分のテストが先に捕まえた不具合（実データで壊れる類のもの）:
- `archive.rs` の `decimal` が**ヘッダの数値フィールドの前置空白を飛ばさなかった**。`lib.exe` はサイズを右寄せで書くため、全メンバのサイズが 0 と読まれ、**アーカイブの中の定義がすべて消える**ところだった。実アーカイブを触る前に気づいた形跡がない（テストは左寄せだけを作っていた）。専用回帰テスト `a_right_aligned_size_is_still_a_size` を追加して固定。
- テストの `decoy.s` を素の `.byte` にしたため、`call decoy` した画像が実行時にクラッシュ（0xC0000005）。マーカーを即値に埋めた命令（`movabsq $0xdeadbeefcafebabe, %rax`）に直し、探すバイト列は `be ba fe ca ef be ad de`（リトルエンディアン符号）として固定。
- メンバが増えても画像サイズは変わらなかった（FileAlignment 512 のブロックに収まる）。サイズ比較は良い検査でないので、**マーカーの有無**だけを見る形にした。

検証（`cargo test --locked -p mold-link` と実機 e2e、いずれもネイティブ Windows・PATH 上の `clang`/`llvm-ar`/`lld-link`）:
- `llvm-ar rcs parts.lib a-quite-long-member-name.obj decoy.obj`（長いメンバ名で `//` 文字列表を通す）
- `mold-link entry.obj parts.lib` → exit 0、**mold.exe の終了コード 42**、decoy マーカー **無し**（未参照のメンバは取らない）
- `mold-link user.obj parts.lib` → exit 0、**42**、decoy マーカー **有り**（必要になったメンバは取る）
- `lld-link` が同一入力で**同じ2つの判定**（無し／有り）をし、ローダーが見る項目は一致
- 2つの `.lib`（`first.lib` に decoy、`second.lib` に hidden）で、後から書いたライブラリが未解決を埋められることを確認（exit 42）。`first.lib` だけの時は `entry.obj(.text): undefined symbol: answer` で失敗し、**出力ファイルは残らない**
- `mold-coff` 22（archive 6 を含む）／`mold-link` 4 + 統合 4／`mold-common` 22／`mold-elf` 13／`mold-macho` 13 — 全 pass、skip 表記なし
- `cargo check --locked --workspace --all-targets` exit 0、`cargo build --release --locked -p mold -p mold-link` exit 0（`mold --version` は `mold 3.0.0 (e53e55b6a…; compatible with GNU ld)` のまま無傷）、`cargo fmt --check` と `cargo clippy --locked -p mold-coff -p mold-link --all-targets` クリーン、`git diff --check` クリーン

```powershell
# 再実行
cargo test --locked -p mold-coff -p mold-link
cargo test --locked -p mold-link --test archive -- --nocapture
```

- `mold-link` の usage も実際の範囲に合わせて更新（`.lib` は読む、読むのはアーカイブまででインポートライブラリと IAT はまだ、と明記）。




### 2B-i — インポートライブラリの読み取りと診断（状態: 完了）

新規: `coff/import.rs`、`coff/examples/inspect-import.rs`（診断用の例。`cargo check --all-targets` でビルドされ、実行は手動）。`link/tests/common/mod.rs` に `write_import_library`（SDK のパスに依存しない合成 `.lib`）。`link/tests/archive.rs` に診断の統合テスト1件。

**実物で確定した形式**（Windows SDK 10.0.26100.0 の `kernel32.lib`）:

- 1399 メンバ。うち **3 がオブジェクト**（`.debug$S` だけを持つメタデータ）、**1396 がインポートスタブ**。
- インポートメンバ = 20 バイトのヘッダ + `Sleep\0` + `KERNEL32.dll\0`。ヘッダはオブジェクトのファイルヘッダと同形で、**セクション数の位置に `0xffff`** が入る（LLVM の `coff_file_header::isImportLibrary()` と同じ識別子）。`OrdinalHint` は DLL のエクスポート名テーブルの hint（Sleep は 1480）。`SizeOfData` は名前の合計長。
- `TypeInfo` の下位2ビットは LLVM の定義では import type（0 = ordinal）だが、Sleep のメンバは `0x0004`（→ 0）で**名前を持っている**。lld も名前で読むので、うちも名前で判定し、名前が空のメンバだけ ordinal として扱う。
- `__imp_Sleep` という名前は**メンバ中には存在しない**。ツールが見せる `Sleep` と `__imp_Sleep` はリンカが合成する。よって解決・診断とも両方の綴りを受け付ける。

捕まえた実バグ（2A の自分のコード）:

- 2A の分類は `IMAGE_FILE_LIBRARY` 特徴フラグを見ていたが、**MSVC の kernel32.lib はメンバにそのフラグを設定していない**。結果、1399 メンバがすべて「オブジェクトでもインポートでもない」として**黙って無視**され、診断はただの `undefined symbol: Sleep` になっていた。識別子を `0xffff` に修正し、特徴フラグは互換フォールバックとして残した（専用テスト `a_library_characteristic_also_names_a_stub`）。原因は「実 `.lib` を一度も読んだことがなかった」こと。
- import メンバの名前収集も壊れていた（`reader::parse` でシンボル表を読もうとしていたが、インポートメンバにシンボル表は無い）。`Library::imports` は常に空だった。

検証:

```powershell
cargo run -p mold-coff --example inspect-import -- 'C:\Program Files (x86)\Windows Kits\10\Lib\10.0.26100.0\um\x64\kernel32.lib' Sleep
# → kernel32.lib: 1399 members, 3 objects, 1396 import stubs + Sleep メンバ 39 バイトの 16 進ダンプ

mold-link /MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:entry /NODEFAULTLIB /FIXED /OUT:sleep.exe needs_sleep.obj <kernel32.lib>
# → exit 1、出力なし、
# mold: fatal: mold-link: Sleep is offered as an import from KERNEL32.dll by C:\...\kernel32.lib;
#           an import address table comes in a later stage-2 step
```

同じ入力の参照（`lld-link`）は exit 0、`ref.exe` は 42 で終了。lld が書く構造＝次回の目標形:

```
Import { Name: KERNEL32.dll, ImportLookupTableRVA: 0x2028, ImportAddressTableRVA: 0x2038, Symbol: Sleep (1480) }
```

（ILT と IAT は別配列、8 バイトのエントリ + null。オブジェクト側の再配置は `0x7 IMAGE_REL_AMD64_REL32 Sleep (7)` で、plain 名前を指す → lld は thunk 解决的な扱いをする）

テスト: `mold-coff` 28（archive 7 + import 5 + reader 8 + writer 3 + relocate 5）、`mold-link` 4 + 統合 5（archive 3 + stage1 2）— 全 pass、skip 無し。`cargo check --locked --workspace --all-targets`・`cargo clippy -p mold-coff -p mold-link --all-targets`・`cargo fmt --check`・`cargo build --release --locked -p mold -p mold-link`・`git diff --check` いずれも clean。

### 2B-ii — インポートの書き出し（IAT・thunk・`ADDR32NB`）（状態: 完了）

新規: `tests/coff/fixtures/imports/{plain.s,pointer.s,table.s}`、`link/tests/import.rs`（統合テスト3件）。変更: `coff/import.rs`（`Dll`/`Entry`/`Plan`/`plan()`）、`coff/writer.rs`（`DirectoryRef` と `Options.imports`、place 時の範囲検査）、`coff/relocate.rs`（`ADDR32NB` と `is_relative`）、`coff/reader.rs`（長い名前の解決）、`link/main.rs`（インポート充足、thunk、定義表、後置きのパッチ）、`link/tests/common/mod.rs`（`Loaded` に import directory と `offset_of`/`section_bytes`、`kernel32_lib()` 検索、`work()` がフィクスチャ目録を名前順に）。

実装の形:
- `select_members` が、メンバでは埋まらない名前をインポートで満たす。DLL 名（小文字化）と名前の順で `BTreeMap` に集約するので、**採用と出力順がハッシュ順に依存しない**（AGENTS.md 4）。`/ENTRY` も同じ経路で満たせる。
- `coff::import::plan` が `.rdata` に追記するバイト列を組み立てる: import directory（DLL ごと 20 バイト + null）、DLL ごとに ILT（8 バイト × 数 + null）と IAT（同じ構成、**別配列**：ローダが上書きする方を共有しない）、DLL 名、hint/name エントリ。ブロック内の相対オフセットだけで表し、`Fixup { at, width, target }` で後から RVA を書く。
- plain 名前（`Sleep`）が**相対参照**（`REL32*`）で要求された時は thunk を `.text` に書く（`ff 25 disp32`、`jmp qword ptr [rip + disp]`、次の命令位置からの変位）。`__imp_` 綴りでは不要なので書かない（誰も頼っていないコードを画像に入れない）。
- 定義: `__imp_Sleep` → IAT のスロット、`Sleep` → thunk。名前はこちらが合成するので `import_defs: HashMap<Vec<u8>, Definition>` として分け、`definition_of` がオブジェクト定義の後に参照する。
- `ADDR32NB` は「対象の RVA（イメージベースを含まない）＋フィールドに残っていた加数」。`/FIXED:NO` のベース再配置が揃えば、そのフィールドに対して正しく動く形になっている。

テストが捕まえた**2つの実バグ**（実インポートに触ったことで出た）:
1. **長いシンボル名の読み間違い**（`coff/reader.rs`）。COFF の長い名前は `Name[0..4]=0` と `Name[4..8]=文字列表オフセット`（バイナリ）だが、実装は「8バイト全部が 0」のときだけ長名と見なし、しかもオフセットを **`Value` フィールド**から読んでいた。結果 `__imp_Sleep`（11文字）は**空名**になり、その空名が `.idata` を持つメンバを誤って引き寄せて `undefined symbol: .idata$4` が出ていた。1A〜1E の名前は全て 8 文字以内だったので通っていた。修正 + 回帰テスト（`longname.s`、42文字の名前、範囲外オフセットの拒否）。
2. **`ADDR32NB` 適用でループが終わっていた**（`coff/relocate.rs`）。`return apply_addr32nb(...)` と書いていたため、最初の `ADDR32NB` の**後にある全再配置が未適用**だった（`table.s` の 2 つ目の RVA フィールドが 0 のまま）。`apply_addr32nb(...)?; continue;` に修正し、`an_addr32nb_does_not_stop_the_relocations_after_it` で固定。
3. （テスト側のバグ）lld 画像の RVA を**自画像のセクション表**で解決していた（`loaded.offset_of` → `reference_loaded.offset_of`）。

検証（実 SDK の `kernel32.lib`、`MOLD_COFF_KERNEL32` で差し替え可、無ければ skip）:
| 入力 | 要求の形 | mold-link | 実行 | lld-link |
| --- | --- | --- | --- | --- |
| `plain.s` | `call Sleep`（plain、相対） | exit 0、thunk 付き | **42** | 42 |
| `pointer.s` | `call *__imp_Sleep(%rip)` | exit 0、thunk 無し | **42** | 42 |
| `table.s` | `.rva Sleep` / `.rva __imp_Sleep`（`ADDR32NB`） | exit 0 | **42** | 42 |
- `llvm-readobj --coff-imports` の報告は mold と lld で**一致**（1 DLL 1 名: ILT 0x2028 / IAT 0x2038 / `Sleep (1480)`。2 名: ILT 0x2028 / IAT 0x2040 / `GetCurrentProcessId (578)`, `Sleep (1480)`、名前順も一致）。
- thunk の検証: `ff 25` を `.text` で探し、`thunk_rva + 6 + disp == IAT の RVA` を確認。`pointer` 側は `ff 25` が**存在しない**ことを確認。
- `table` の `ADDR32NB` フィールド: 1 つ目 = thunk の RVA、2 つ目 = IAT スロットの RVA（= directory の address）であることを画像から読み出して確認。
- 2A までの挙動変更: インポートを要求すると**リンクは成功**し、import directory に DLL 名を記録する（実行時にローダが失敗するのは lld と同じ挙動）。`link/tests/archive.rs` の該当テストは新しい期待値に更新した。
- テスト総数: `mold-coff` **34**（reader 9 / archive 7 / import 7 / writer 4 / relocate 7）、`mold-link` 4 + 統合 **8**（stage1 2 / archive 3 / import 3）、`mold-common` 22、`mold-elf` 13、`mold-macho` 13 — 全 pass、skip 無し（`MOLD_COFF_KERNEL32` 未指定時は import テストだけ skip する設計）。
- `cargo check --locked --workspace --all-targets`・`cargo clippy -p mold-coff -p mold-link --all-targets`（新規警告ゼロ）・`cargo fmt --check`・`cargo build --release -p mold -p mold-link`（`mold-link.exe` 613,376 B）・`git diff --check` clean。

```powershell
cargo test --locked -p mold-coff -p mold-link
cargo run -p mold-coff --example inspect-import -- 'C:\Program Files (x86)\Windows Kits\10\Lib\10.0.26100.0\um\x64\kernel32.lib' Sleep
```

## 未確認事項

- mold 本体（`elf`/`macho`）の shell テストsuite は Windows で実行していない（bash と ELF ツールチェーンが必要。このセッションから WSL は `Wsl/E_ACCESSDENIED` で使えない）。ユニットテスト（13 + 13）は実行済み。
- `mold-link` は `-OUT file`（空白区切り）に未対応（`:` 形式のみ）。段階3（Cargo 対応）で見直す。
- 未解決・重複の診断は lld のような `>>> referenced by ...` 行を出さない（段階2で検討）。
- `core.autocrlf = true` で `.gitattributes` が無い。新規ファイルは LF で作成済み、既存の `common/path.rs`・`common/tar.rs` の作業ツリーは CRLF。コミット時はインデックス側で LF に正規化される（`git diff --check` はクリーン）。
- 段階2の残り。**`/DEFAULTLIB` ディレクティブメンバと `.drectve` セクションは読まない**（CRT の既定ライブラリが自動で入らないため、段階0のコーパス（`malloc`/`free`）はまだリンクできない）。COMDAT 選択（`$` 付きセクション名と選択型、`/OPT:ICF`）、弱外部シンボル、x64 アンワインド（`.pdata`/`.xdata`/`UNWIND_INFO`）、ベース再配置と ASLR（`/FIXED:NO`）も未実装。
- インポートで未確認のもの: **複数の DLL からのインポートは単体テストのみ**（実機 e2eは kernel32 の 1〜2 名前）。ordinal のみのインポートは名前で解決できないので未対応。delay load、`/EXPORT`、バインド済み IAT は対象外。`ADDR32NB` を書いた字段がベース再配置で正しく直るかは `/FIXED:NO` 実装までの未確認（今は固定ベースなので再配置レコード自体を書かない）。
- `TypeInfo` のビット意味が実物と噛み合わない件（上記）。名前で判定するので動作には影響しないが、ordinal 専用メンバの判定条件は実入力で確認していない。
- アーカイブの**索引メンバ（`/`）は読んでいない**。メンバ自身のシンボル表で判断するので実装上は不要だが、大きな `.lib`（CRT・SDK）では全メンバを parse するコストが効くはず。段階0の計測系で測ってから索引を使う判断を残す（`archive.rs` 冒頭に同じ趣旨のコメント）。
- 薄いアーカイブ（`!<thin>`）は読み出すだけ。実入力で確認していない。
- 段階0は合成コーパスで実測済み。**実プロジェクトを基準にした計測は未実施**（対象の指定待ち）。

## 次の1件

- **2B-ii: インポートの書き出し（IAT）**。`Library::imports` を解決に繋ぎ、`.rdata` に import directory（DLL ごと 20 バイト + null）、ILT（8 バイト + null）、IAT（8 バイト）、hint/name エントリ、DLL 名を書いて `DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT]` を埋める。plain 名前（`Sleep`）は thunk（`jmp [__imp_Sleep]`）へ、`__imp_` 名前は IAT のスロットへ。`IMAGE_REL_AMD64_ADDR32NB` を `coff/relocate.rs` で開く（今の拒否がそこ）。
  - 合格条件: `needs_sleep` のような入力で `mold-link` の exe が実際に 42 で終わり、`llvm-readobj --coff-imports` が lld と同じ `Import { Name, ImportLookupTableRVA, ImportAddressTableRVA, Symbol }` を報告する。その上で段階0コーパス（`malloc`/`free`）がリンクできるかを見る。
  - 足場: `coff/import.rs`（読み取り済み）、`archive.rs` の `is_import`、`link/main.rs` の `Library::imports` と診断、`coff/writer.rs` の DataDirectory 配列。
- **2C: `.drectve` と既定ライブラリ**。オブジェクトの `.drectve` セクション（`/DEFAULTLIB:"msvcrt.lib"` など）とアーカイブの `/DEFAULTLIB` ディレクティブメンバを読み、`/NODEFAULTLIB` が無い時に SDK/CRT の `.lib` を探索パスから引数として扱う。
  - 合格条件: 段階0のコーパス（`malloc`/`free` を呼ぶ 300 オブジェクト、`msvcrt`/`kernel32` をインポート）が `mold-link` でリンクでき、`bench.exe` が exit 0 で動く。そこから lld-link（56 ms / 105 ms）と同じ入力・同じ機能設定で時間を比べる。
  - 足場: `coff/archive.rs` のディレクティブ分類（いまは飛ばす）、`link/main.rs` の `read_inputs`/`select_members`、`parse_args` の `/DEFAULTLIB` 拒否（ここを開く）。
- 段階2の読み取り・インポート書き出し（2A, 2B-i, 2B-ii）はコミット済み。次は 2C を単位にコミットする。




