# Sora Commander（Rust 版）

[English](README.md) | 日本語

ChatGPT から自分の Windows PC を使うための MCP サーバーです。許可したフォルダを読み、コマンドの実行やアプリの操作は、PC の承認窓で**承認**を押したときだけ行います。[Python 版](https://github.com/kurojack-jp/SoraCommander)の後継で、Rust で書き直しました。

いつもの ChatGPT のチャットに加えて、同じアプリを使う ChatGPT の常駐エージェント **dots** からも、PC の画面にあるアプリを操作できます。「あのアプリの設定を開いて○○を検索して」と頼むと、ChatGPT が窓のスクリーンショットを見て押す場所を選び、PC に承認窓を出します。**承認**を押すまで、何も押されません。作者の PC では、dots からアプリの設定の検索（押す・文字入れ）ができました。アプリのチャット欄でのやり取りは、欄に表示される文字が変わるため失敗します。中身が自分で変わる欄には、まだ対応していません。

> **開発者向けのプレビューです。** 作者の PC と試験用の VM でしか確かめていません。AI に PC を操作させるソフトなので、承認窓の中身を読んで判断できる人だけが使ってください。

## できること

| ChatGPT の依頼 | 動き |
| --- | --- |
| 許可したフォルダのファイルを読む・探す | 承認窓なしで行う |
| コマンドを実行する | 承認窓が出る。承認したときだけ1回実行する |
| 選んだアプリ1つのスクリーンショットを撮る | トンネルが動いている間は、承認窓なしで撮る |
| そのアプリで、押す・スクロール・文字を入れる | 1回ごとに承認窓が出る |
| 許可していないフォルダや、保護された名前のファイルを読む | 断る |

- 承認は PC の前でしかできません。離れた場所から承認する方法はありません。
- 結果が分からなくなった依頼は、自動でやり直しません。
- 確認できないことがあれば、実行せずに止まります。

## 始め方

[導入手順](INSTALL.ja.md)を見てください。ビルド、フォルダの許可、トンネル、ChatGPT への接続の順に進めます。

## 安全のために知っておくこと

- **許可したフォルダの中身は ChatGPT に送られます。** パスワードやキーのあるフォルダは許可しないでください。保護は名前で判断するので、`config.yaml` などに書いた秘密は防げません。
- **承認したコマンドは、あなたの Windows の権限で動きます。** ほかのフォルダにも届きます。出力は ChatGPT に送られます。
- **スクリーンショットに写ったものは、すべて ChatGPT に送られます。** 秘密かどうかは見分けられません。
- 同じ Windows アカウントで動くほかのプログラムからは守れません。トンネルのキーは平文で保存されます。
- 覚えのない承認窓は、拒否してください。

## 含まれないもの・確かめていないこと

- ビルド済みの EXE、インストーラー、署名、自動起動、自動更新
- Muse との接続、VM の画面操作、Obsidian や Codex の補助機能
- 画面操作は、作者の PC では1つのアプリでだけ確かめました（表示倍率 100%・125%・150%）。試験用の VM では、メモ帳への文字入れとメニューのクリックも確かめました。メモ帳の本文のスクロールには対応していません。175% の表示倍率、ほかのモニター、自動保存する入力欄は未確認です。
- `status` の `remote_ready=false` は、製品としての受け入れ確認をしていないという意味です。

## ローカルの MCP クライアントで使う

トンネルを使わず、標準入出力の MCP サーバーとして起動することもできます。クライアントに EXE の絶対パスと引数を設定します。

```powershell
.\target\debug\sora-commander-rust.exe --read-root 'C:\Work\ProjectOne'
```

`--read-root` は16件まで指定できます。大文字と小文字まで、実際の名前に合わせてください。指定しないと、ファイルを読むツールは出ません。使えるツールの一覧は `tool_catalog` で見られます。

ほかのフラグは、どれも最初はオフです。フラグの重複や、前提の不足があると起動しません。

| フラグ | 追加されるもの | 前提 |
| --- | --- | --- |
| `--owner-settings <フォルダ>` | `allowed-roots.txt` と `tasks.json` から、フォルダとタスクを読む | `--read-root`・`--preview-root`・`--command-check-root` とは一緒に使えない |
| `--task-presets <ファイル>` | `list_tasks` のタスク定義。パスと引数はクライアントに見える | ファイルが `--read-root` の中にある |
| `--preview-root <フォルダ>` | 編集と新規作成のプレビュー（書き込まない） | — |
| `--process-list` | 実行中のプロセスの PID と EXE 名 | — |
| `--git-local-read` | インストール済みの Git で `git_log`・`git_show`・`git_snapshot`・`git_diff` を広げる | `--read-root` |
| `--git-remote-read` | 認証なしの HTTPS で `git_remote_check` | `--read-root` |
| `--dev-broker-read` | `request_status`、`review_status` | Broker |
| `--dev-broker-effects` | `run_command` | `--dev-broker-read`、`--command-check-root <フォルダ>` |
| `--dev-broker-wait-task` | `run_command_wait`、`run_task` | `--dev-broker-effects` |
| `--dev-broker-stop` | `stop_process`、`stop_process_wait` | `--dev-broker-effects` |
| `--dev-broker-files` | `create_directory`、`create_file`、`move_file`、`request_source_patch_dev` | `--dev-broker-effects` |
| `--dev-broker-source-review` | `request_source_create`、`request_source_patch` と、その状態確認・取り消し | `--dev-broker-effects`、Broker 側で `SORA_NEXT_SOURCE_REVIEW_PILOT=1` |
| `--dev-broker-interactive` | 数式専用の Python REPL と `send_input` | `--dev-broker-effects`、Broker 側で `SORA_NEXT_INTERACTIVE_PILOT=1` と `SORA_NEXT_INTERACTIVE_PYTHON` |
| `--dev-broker-edit-observe` | `edit_review_status`、`await_edit_result` | `--dev-broker-read` |
| `--dev-broker-disposable-review` | 使い捨てフォルダでのテキスト編集・作成 | `--dev-broker-effects`、`--dev-broker-edit-observe` |
| `--dev-broker-ogf` | `ogf_cue`（作者の別プロジェクト OGF への合図。一般には使わない） | `--dev-broker-effects`、`--dev-broker-wait-task` と専用の設定 |
| `--dev-effect-preflight` | 実行はせず、事前確認だけを返す | 上の実行用・Git 用のフラグとは一緒に使えない |

## テスト

```powershell
cargo test --locked
```

```powershell
py -3.13 -B tests/stdio_smoke.py target/debug/sora-commander-rust.exe
```

## ライセンス

コードは [AGPL-3.0](LICENSE) です。**Sora Commander** の名前とキャラクターの絵は対象外です。[NOTICE.md](NOTICE.md) を見てください。
