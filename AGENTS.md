# mold の Windows PE/COFF 対応

## 目標

Rust版moldのフォークに、Windows x64上で動くPE/COFFリンカーを追加する。最初の実用目標は、`x86_64-pc-windows-msvc` のCargoプロジェクトから `link.exe` 互換の引数で `.exe` を生成できること。性能の基準は、同じ入力と機能設定での `lld-link.exe`。

段階0の計測は対象プロジェクトが決まった時点で実施できる。後続段階の設計は、次の実入力で要求される動作に合わせて決める。

## クローン直後の最初の依頼

「フォークしてクローンしたので始めて」は着手の指示。以下の確認から1Aの保存までを初回の1件とする。

1. クローン内で `git rev-parse --show-toplevel` を実行し、表示されたルートで作業する。`git branch --show-current`、`git rev-parse HEAD`、`git status --short --untracked-files=all` を確認する。基点はコミットIDで記録する。既にコミットされたCOFF実装もあるので、作業ツリーがクリーンでも `Cargo.toml` のメンバーとテスト配置を確認する。既存の実装や進捗があれば、次節の再開手順へ進む。
2. 新規ならルートに `COFF_PROGRESS.md` を作り、基点・環境・「1A 途中」・合格条件を記入する。1Aで使うのはアセンブラ、参照リンカー、COFF検査ツール。Windows PowerShellなら `Get-Command clang,lld-link,llvm-readobj -CommandType Application` で所在を確認する。PATHにないツールは既設のLLVMの場所も確認する。1AはRustのビルドを必要としない。
3. 同種テストの配置に合わせ、配置例 `tests/coff/fixtures/rel32/` に `entry.s` と `answer.s` を作る。いずれも `.text` を指定し、前者は公開ラベル `entry` から `jmp answer`、後者は公開ラベル `answer` で `movl $42, %eax` と `ret` を実行する。PowerShellからソースを書く場合は単一引用符のヒア文字列を使い、アセンブリ中の `$42` をそのまま保存する。
4. 次の例はリポジトリ直下から実行する。`$fixture` は実際の配置に合わせる。各外部コマンドの終了コードを確認し、失敗した工程で診断を記録する。

```powershell
$fixture = (Resolve-Path 'tests/coff/fixtures/rel32').Path
$out = New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString()))
Push-Location $out.FullName
try {
    clang --target=x86_64-pc-windows-msvc -c (Join-Path $fixture 'entry.s') -o entry.obj
    if ($LASTEXITCODE -ne 0) { throw 'entry.s assembly failed' }
    clang --target=x86_64-pc-windows-msvc -c (Join-Path $fixture 'answer.s') -o answer.obj
    if ($LASTEXITCODE -ne 0) { throw 'answer.s assembly failed' }
    llvm-readobj --relocations entry.obj
    if ($LASTEXITCODE -ne 0) { throw 'COFF inspection failed' }
    lld-link /MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:entry /NODEFAULTLIB /FIXED /OUT:ref.exe entry.obj answer.obj
    if ($LASTEXITCODE -ne 0) { throw 'reference link failed' }
    llvm-readobj --file-headers ref.exe
    if ($LASTEXITCODE -ne 0) { throw 'PE inspection failed' }
} finally {
    Pop-Location
}
```

**初回の終了地点**は、出力で `answer` 宛ての `IMAGE_REL_AMD64_REL32` とAMD64のPE32+を確認し、入力ソース2本・再現手順・結果を保存したところ。再現手順は進捗記録にまとめてよい。合格なら「1A 完了、次は1B」と記録して終了する。ツール不足なら作成済みの入力を保存し、「1A 保留」と不足ツール・再開コマンドを記録する。

## 1回の依頼で進める範囲

**1回の依頼につき、検証できる小タスクを1件だけ実行する。** 「実装して」「続けて」「段階1を実装して」は、次の未完了タスクを1件進める指示として扱う。そのタスクの結果をファイルに保存し、報告して応答を終える。余裕があっても、次のタスクは次回の依頼で始める。

1. 最初に `git status --short`、作業ツリーとステージ済みの差分、ルートの `COFF_PROGRESS.md` を確認する。初回で実装がなければ1Aから始める。既存の実装があり再開位置が不明な場合は、下の引継ぎ手順を使う。記録と実際の差分が食い違う場合は、現在のコードとテスト結果を基に記録を直し、再開位置を決める。
2. 指定がなければ、進捗ファイルにある「次の1件」を選ぶ。前回が途中ならそのタスクを再開する。着手時に、今回のID・合格条件・状態「途中」を `COFF_PROGRESS.md` に保存する。検証結果が出た時点でも記録を更新する。選んだタスクが大きい場合は、先に検証可能な単位へ分け、そのうち1件だけ実行する。
3. コードとテストを作業ツリーに保存し、その回の合格条件を確認する。途中で前提不足が判明した場合も、保存できる変更と確認結果を残す。未実行・失敗した検証は明記し、合格条件を満たしたタスクだけを完了にする。
4. 応答を終える前に `COFF_PROGRESS.md` を作成または更新する。**完了済みのタスクID、今回のタスクIDと状態（完了・途中・保留）、変更ファイル、実行コマンドと結果、未確認事項、次の1件**を記録する。途中なら次の1件に再開箇所を書く。保留なら必要な環境や入力と再開コマンドを書く。変更と進捗はローカルの作業ツリーに保存する。Gitコミットは依頼された回に、その回の差分だけを対象に行う。

## 作業途中のフォークを受け取ったとき

- 受け渡すものは、フォークの基点コミットと、そこから現在の状態を再現できるソース・テスト・設定・進捗記録。手軽な方法は、変更済み・未追跡のファイルを含むソースツリーのコピー。パッチで渡す場合は、基点以降のコミット、ステージ済み・未ステージの変更、未追跡のソースやテストまで含める。通常の `git diff` だけでは未追跡ファイルは渡らない。
- 受け取った担当者は `git status --short --untracked-files=all` と基点からの差分を確認する。コピーにGit履歴がなければ、分かる範囲の基点と現物のファイル一覧で進める。前任者の変更を一括で削除・巻き戻しせず、どの機能・テストに属するかを確認する。
- 実装があるのに記録がない、複数段階の実装が混在する、完了記録とテストが食い違う場合は、**再開位置の特定をその回の1件**とする。既存コードに対応する合格条件を選び、新しい一時ディレクトリで現在のソースから入力と出力を作り直す。参照用の `lld-link` と今回ビルドした `mold-link` の実行パス・出力を区別する。以前作られた `.exe` が動くだけでは、現在のコードの検証は済んでいない。
- `COFF_PROGRESS.md` に、基点、確認した実装とファイル、検証環境（Windowsネイティブ・WSL等）、再現コマンド、期待値・実測値、最初の失敗または未確認の条件を残す。テストが示すところまでを完了とし、その先に既に書かれたコードも明記する。次の1件には、失敗を再現した入力と直す箇所、または不足している検証を指定する。

## 保守時の修正

不具合を引き継いだ回は、問題の入力を最小化し、修正前に失敗を再現する。同じ入力で修正後の結果を確認し、該当する回帰テストとして残す。作業対象が `common/` なら、その処理を利用する既存バックエンドの関連テストも実行し、実行環境が足りない場合は対象とコマンドを記録する。

## 作業の進め方

1. `git status --short` と `git rev-parse HEAD` で作業ツリーと基点を確認する。既存のユーザー変更を保持する。`Cargo.toml`、`rust-toolchain.toml`、既存のCIとテストの実行方法、編集先を対象とする追加の `AGENTS.md` を読む。
2. `elf/` と、存在する場合は `macho/` のエントリーポイント、`common/` の入出力・エンディアン処理・診断を確認する。確認した構成に沿って `coff/` に独立したバックエンドを置く。段階1ではワークスペースに追加する `mold-link` バイナリを入口にし、既存ターゲットのビルドとCLIの動作を保つ。共通化は具体的に再利用できる処理に限る。
3. リンクの処理を、入力解析、シンボル解決、配置、再配置と出力に分ける。配置済みのRVA、ファイルオフセット、仮想アドレスは区別する。入力バイト列を範囲検査し、未対応の入力やオプションは原因と対象ファイルが分かるエラーにする。リンクに失敗した場合は既存の出力を壊さない。
4. まず再現できる小さな入力で正しさを確認する。段階1で必要な処理を素直に実装し、計測して負荷の大きい工程から並列化する。シンボルの採用と出力の並び順は、将来のスレッド実行順に依存させない。

## 段階1の実装要件

次の表は実行順と各回の合格条件を示す。段階全体の完了チェックは、最後の統合検証で行う。

| ID | その回に作るもの | その回の合格条件 |
| --- | --- | --- |
| 1A | アセンブリ入力2本と参照出力の再現手順 | 入力をCOFFにアセンブルし、`entry.obj` の `REL32` を確認して `lld-link` で参照PEを生成できる。 |
| 1B | `coff/` のワークスペース登録と最小COFFリーダー | フィクスチャから `.text`、シンボル、再配置レコードを読み出せる。切り詰めた入力を診断付きで拒否できる。 |
| 1C | 最小PE32+ライターと `mold-link` の入口 | `answer.obj` を `/ENTRY:answer` でリンクし、PEヘッダーと `.text` を構造検査できる。 |
| 1D | 複数オブジェクト間の外部シンボル解決と `REL32` の適用 | 2つの `.obj` をリンクし、分岐先が `answer` の位置と一致する。`answer.obj` を省くと未解決シンボルで失敗する。 |
| 1E | 段階1の統合検証 | 下の完了チェックで参照出力と自前の出力を確認し、ネイティブWindows上で両方が終了コード `42` を返す。 |

- 入力はAMD64の通常のCOFFオブジェクト。テストに必要な `.text`、COFFシンボル表・文字列表、補助レコードの読み飛ばし、オブジェクトをまたぐ外部シンボルの解決、`IMAGE_REL_AMD64_REL32` を扱う。COFFの内容で形式を識別する。`REL32` はフィールドにある加数を含め、再配置フィールド直後からの符号付き変位として計算する。
- 出力はコンソール用PE32+。`/MACHINE:X64`、`/SUBSYSTEM:CONSOLE`、`/ENTRY`、`/NODEFAULTLIB`、`/FIXED`、`/OUT` と位置引数の `.obj` を使う。固定ベースの指定はこのテスト用の範囲とし、実用版ではベース再配置とASLRを段階2で扱う。
- 二つのアセンブリ入力を用意する。一方の `entry` は別の `.obj` の `answer` へ直接 `jmp` し、`answer` は `movl $42, %eax` と `ret` を実行する。どちらのシンボルも `.globl` で公開する。`clang --target=x86_64-pc-windows-msvc -c entry.s -o entry.obj` と同様のコマンドで `answer.obj` を作る。ソースのフィクスチャを置き、生成済みの `.obj` と `.exe` はテスト実行時に作る。

### 完了チェック

1. まず参照出力を作る。次のコマンドのリンカーを、ビルドした `mold-link.exe` に置き換え、`/OUT:mold.exe` でも同じ入力をリンクする。

   ```powershell
   lld-link.exe /MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:entry /NODEFAULTLIB /FIXED /OUT:ref.exe entry.obj answer.obj
   ```

2. `llvm-readobj --relocations entry.obj` で外部シンボルへの `REL32` を確認する。両方の実行ファイルを `llvm-readobj --file-headers --sections` で検査し、AMD64、PE32+、コンソールサブシステム、有効なエントリーRVAと実行可能な `.text` を確認する。出力バイト列の一致は要求しない。
3. ネイティブWindows上で両方を実行し、終了コード `42` を確認する。PowerShellでは `(Start-Process -FilePath .\mold.exe -Wait -PassThru).ExitCode` で確認できる。`answer.obj` を省いた場合は未解決シンボルで失敗することも確認する。
4. 既存の方針に沿って対象範囲のフォーマットとテストを実行し、`git diff --check` を通す。Windowsを使えない場合も構造検査と実行可能なテストまで進める。Windows実行は未確認と報告し、再実行できるコマンドを残す。

## 後続段階

| 段階 | 合格条件 |
| --- | --- |
| 0. 計測 | 実プロジェクトのリンク入力とオプションを固定し、ネイティブWindowsで `link.exe` と `lld-link.exe` のリンク単体を計測する。PDBあり・なしをそれぞれ比較し、`link.exe` の増分リンクは別に測る。 |
| 2. SDKとCRT | 静的・インポート `.lib`、IAT、`.drectve`、COMDATと弱外部シンボル、x64のアンワインド情報、ベース再配置を実入力に合わせて実装する。SDKのAPI呼び出しとCRT付きの複数ファイルのC/C++を実行できる。 |
| 3. Cargo | レスポンスファイル、ライブラリ探索、`.rlib` と必要なCOFFの拡張を扱う。Cargoのターゲット別 `linker` の指定だけで実プロジェクトが使え、Rustのアンワインドを確認できる。 |
| 4. PDBと性能 | CodeViewからPDBを生成し、Visual Studio等でソース行と変数を確認できる。`/OPT:REF` や `/OPT:ICF` は実装した設定同士で比較する。リンク工程ごとの時間を取り、同等機能で `lld-link` を上回るか測る。 |

作業報告には、変更点、再現コマンドと実測結果、未確認の項目を書く。

## 参照資料

- [Microsoft PE/COFF仕様](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format)
- [Microsoft LINKの入力ファイルと探索規則](https://learn.microsoft.com/en-us/cpp/build/reference/link-input-files)
- [LLDのWindows対応](https://lld.llvm.org/windows_support.html) と [llvm-readobj](https://llvm.org/docs/CommandGuide/llvm-readobj.html)
- [moldの並列化設計](https://arxiv.org/abs/2608.23228) と [LLVMのPDB仕様](https://llvm.org/docs/PDB/index.html)
