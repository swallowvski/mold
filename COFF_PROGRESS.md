# mold COFF/PE 実装 進捗記録

## 基点

- リポジトリ: `C:/Users/taill/source/mold`（`git rev-parse --show-toplevel` の表示）
- ブランチ: `main`
- 基点コミット: `331ac663668dc0b1f4949403854613b9b1913025`（"Fix CI"）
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

### この回の小さな手当て

- `mold-link` に `/HELP`・`/?`・`-h`・`--help` と `/VERSION`・`--version` を追加（それまでは未知オプション扱いのメッセージ出ていた）。usage には段階1の範囲と**まだやらない範囲**（`.lib`/アーカイブ、`@file`、ASLR/ベース再配置、IAT、COMDAT、アンワインド、PDB）を書いた。テスト1件追加。
- User PATH の末尾に残っていた空エントリ（`;`）を除去し `WM_SETTINGCHANGE` を再ブロードキャスト。`C:\Program Files\LLVM\bin` の登録はそのまま（このセッションの環境は次回起動時に反映される）。

## 未確認事項

- mold 本体（`elf`/`macho`）の shell テストsuite は Windows で実行していない（bash と ELF ツールチェーンが必要。このセッションから WSL は `Wsl/E_ACCESSDENIED` で使えない）。ユニットテスト（13 + 13）は実行済み。
- `mold-link` は `-OUT file`（空白区切り）に未対応（`:` 形式のみ）。段階3（Cargo 対応）で見直す。
- 未解決・重複の診断は lld のような `>>> referenced by ...` 行を出さない（段階2で検討）。
- `core.autocrlf = true` で `.gitattributes` が無い。新規ファイルは LF で作成済み、既存の `common/path.rs`・`common/tar.rs` の作業ツリーは CRLF。コミット時はインデックス側で LF に正規化される（`git diff --check` はクリーン）。
- 段階0は合成コーパスで実測済み。**実プロジェクトを基準にした計測は未実施**（対象の指定待ち）。

## 次の1件

- **段階2: SDK と CRT**。静的／インポート `.lib`、IAT と `__imp_` シンボル、`.drectve` と `/DEFAULTLIB`、COMDAT 選択と弱外部シンボル、x64 アンワインド情報（`.pdata`/`.xdata`/`UNWIND_INFO`）、ベース再配置と ASLR（`/FIXED:NO` を開く）。
  - 受け入れには段階0のコーパスがそのまま使える。`mold-link` が CRT 付き 300 オブジェクトをリンクできて `bench.exe` が動き、lld-link の 56 ms（PDB なし）／105 ms（PDB あり）と時間を比べる。
  - 足場になる現状の拒否箇所: `link/main.rs` の `read_inputs` にある `!<arch>` 拒否、`parse_args` の `/DEFAULTLIB` 拒否と `/FIXED:NO` 拒否、`coff/relocate.rs` の `ADDR32NB` 拒否。
- 段階1（1A〜1E）と段階0はコミット済み。次は段階2の作業単位でコミットする。




