# 導入手順

[README に戻る](README.ja.md) · [English](INSTALL.md)

Sora Commander は、ソースから自分でビルドして使います。ビルド済みの EXE やインストーラーは配布していません。

## 必要なもの

- Windows 11（x64）。自分のアカウントでサインインし、**管理者ではない**普通の PowerShell を使います。
- [Rust](https://rustup.rs/) の安定版（MSVC 版）。作者が試したのは 1.100.0 です。
- Visual Studio Build Tools の「C++ によるデスクトップ開発」。リンカーと、SQLite のビルドに使います。
- PowerShell 7（`pwsh.exe`）。ChatGPT に頼むコマンドの実行にも使います。
- Git for Windows。ソースの入手と、`--git-local-read` を使うときに要ります。
- Python 3.13（テストを動かすときだけ）。

ChatGPT から使う場合は、さらに OpenAI の `tunnel-client` と、カスタム MCP サーバーをつなげられる ChatGPT のプランが要ります。

## AI に導入を任せる（任意）

次の文を、Windows PC でコマンドを実行できる AI のコーディングアシスタントに貼ってください。自分でやるべき操作の手前で止まります。

```text
次の手順に従って、この Windows 11 の PC に Sora Commander (Rust) を導入してください。
https://github.com/kurojack-jp/SoraCommander-Rust/blob/main/INSTALL.ja.md

- 管理者ではない PowerShell を使う。空白を含まないフォルダ（例: C:\Work\SoraCommander）に clone する。
- Rust（MSVC 版）、Visual Studio Build Tools の「C++ によるデスクトップ開発」、PowerShell 7、Git が
  あるか確かめ、なければ入れ方を私に伝える。何かをインストールする前に必ず私に聞く。
- `cargo build --locked` を実行する。--release は付けない。
- 許可するフォルダと見せるアプリを私に聞いてから、%USERPROFILE%\.config\sora-commander に
  設定ファイルを書く。API キーをチャットに貼るよう求めない。INSTALL.ja.md にある、入力を隠す
  Read-Host のコマンドを私が自分で実行するように伝える。
- `.\tools\start-tunnel-unified.cmd --check` を実行し、結果を私に見せる。
- そこで止まる。起動、START UNIFIED の入力、ChatGPT への接続、承認窓への回答はすべて私が行う。
  「承認」を押したり、承認窓に答えたりしない。
```

## 1. ビルドする

**空白を含まないフォルダ**に置いてください。起動用のファイルは、空白のあるパスを断ります。AppData や Program Files の中も使えません。

```powershell
git clone https://github.com/kurojack-jp/SoraCommander-Rust.git C:\Work\SoraCommander
cd C:\Work\SoraCommander
cargo build --locked
```

`target\debug` に次の2つができます。起動用のファイルはこの場所を使うので、`--release` は付けないでください。

| ファイル | 役目 |
| --- | --- |
| `sora-commander-rust.exe` | MCP サーバー（Host）。ファイルを読み、依頼を Broker に渡す |
| `sora-commander-broker.exe` | Broker。承認窓を出し、承認されたコマンドや操作だけを行う |

## 2. 見せるフォルダを決める

設定は `%USERPROFILE%\.config\sora-commander` に、UTF-8 のテキストで置きます。フォルダがなければ作ります。

```powershell
New-Item -ItemType Directory -Force "$env:USERPROFILE\.config\sora-commander"
```

**許可したフォルダの中のファイルは、承認窓なしで読まれ、ChatGPT に送られます。** `.env` や `credentials` のような名前は断りますが、判断は名前だけです。`appsettings.json` や `config.yaml` に書いたパスワードは読まれます。そういうファイルのあるフォルダは許可しないでください。

### Broker が使うフォルダ：`allowed-roots.txt`

```text
# コマンドの作業場所とファイル操作を許可するフォルダ
C:\Work\ProjectOne
# 読むだけのフォルダ
read: C:\Work\ReferenceNotes
```

- 合計16件まで。引用符や環境変数は使えません。
- ファイルがないときは、このソースのフォルダだけが対象になります。
- ドライブのルート、Windows、Program Files、ProgramData、AppData、ユーザープロファイル自体は断ります。
- 読み込むのは起動時の1回だけです。変えたら、Broker とトンネルの両方を起動し直してください。

設定は次のコマンドで確かめられます。何も起動しません。

```powershell
.\tools\start-owner-readonly.cmd --check
```

### 承認窓の言語：`language.txt`（任意）

`ja` か `en` の1語を書きます。ないときは Windows の表示言語に合わせます。

## 3. Broker を起動する

コマンドの実行と画面操作には Broker が要ります。読み取りとスクリーンショットだけなら、この手順は飛ばせます。**統合起動（手順5）を使う場合も、ここでは起動しません。** 統合起動が専用の Broker を先に立ち上げます。

```powershell
.\target\debug\sora-commander-broker.exe --owner-settings C:\Work\SoraCommander
```

`[READY]` と出たら、この窓は開いたままにします。止めるときは、この窓で Ctrl+C を押します。

## 4. トンネルを用意する

1. OpenAI の[Secure MCP Tunnel のガイド](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels)に従って、トンネルと、トンネル用の API キーを作ります。
2. [tunnel-client v0.0.22](https://github.com/openai/tunnel-client/releases/tag/v0.0.22) の `tunnel-client-runtime-v0.0.22-windows-amd64.zip` を入手し、好きな場所に展開します。名前に `cloudflared` が付くものは別物です。Sora Commander は、中の `tunnel-client-runtime.exe` の SHA-256 を確かめ、違うファイルなら起動しません。ほかの版は使えません。
3. 次の設定ファイルを `%USERPROFILE%\.config\sora-commander` に置きます。

| ファイル | 中身 |
| --- | --- |
| `tunnel-rust-client.txt` | `client: C:\Tools\tunnel-client\tunnel-client-runtime.exe`（置いた場所の絶対パスを1行） |
| `tunnel-rust-id.txt` | トンネルの ID（`tunnel_` で始まる1行） |
| `tunnel-rust.key` | API キーだけ（1行） |
| `tunnel-rust-roots.txt` | ChatGPT に読ませるフォルダ。`read: C:\Work\ProjectOne` の形で1行に1つ、1〜16件 |
| `tunnel-rust-command-roots.txt` | コマンドの作業場所（コマンド用・統合起動で必須）。`run: C:\Work\ProjectOne` の形。`allowed-roots.txt` でも許可しておく |
| `tunnel-rust-screen-app.txt` | 見せるアプリ（撮影用・画面操作用・統合起動で必須）。`app: <パッケージ ファミリ名>` を1行 |

キーは平文で保存されます。チャット、コマンドライン、Issue には貼らないでください。PowerShell 7 なら、画面に出さずに書けます。

```powershell
$key = Read-Host -MaskInput 'API key'; [IO.File]::WriteAllText("$env:USERPROFILE\.config\sora-commander\tunnel-rust.key", $key); Remove-Variable key
```

パッケージ ファミリ名は次のコマンドで調べられます。画面用の機能で選べるのは、この名前を持つアプリだけです。

```powershell
Get-AppxPackage | Select-Object Name, PackageFamilyName
```

## 5. トンネルを起動する

使い方に合わせて1つだけ選びます。まず `--check` を付けて点検します。点検では何も起動しません。

| 起動ファイル | ChatGPT ができること | Broker | 打つ言葉 |
| --- | --- | --- | --- |
| `tools\start-tunnel-readonly.cmd` | フォルダの読み取り | 要らない | `START` |
| `tools\start-tunnel-command.cmd` | 読み取りと、承認つきのコマンド | 要る | `START COMMANDS` |
| `tools\start-tunnel-screen.cmd` | 読み取りと、アプリ1つのスクリーンショット | 要らない | `START SCREEN` |
| `tools\start-tunnel-window-action.cmd` | 上に加えて、承認つきの「押す・スクロール・文字入れ」 | 要る | `START WINDOW ACTIONS` |
| `tools\start-tunnel-unified.cmd` | 読み取り・コマンド・アプリ1つの撮影と操作 | 自動で先に起動 | `START UNIFIED` |

```powershell
.\tools\start-tunnel-readonly.cmd --check
```

```powershell
.\tools\start-tunnel-readonly.cmd
```

対象のフォルダやアプリが表示されます。内容を確かめ、合っていれば表の言葉を打ちます。ほかの入力なら起動せずに終わります。止めるときは Ctrl+C を1回押します。

`start-tunnel-window-action.cmd` を使う場合は、`tunnel-rust-screen-app.txt` を置いてから、Broker を次のように手動で起動します。統合起動でもこの設定ファイルは必要ですが、次のコマンドは実行しません。

```powershell
$env:SORA_NEXT_WINDOW_ACTION_PILOT = '1'
.\target\debug\sora-commander-broker.exe --owner-settings C:\Work\SoraCommander
```

### 4つの機能をまとめて使う（統合起動・普段使い）

管理者ではない PowerShell を使います。既存の Broker とトンネルは先に自分で止めてください。起動中の別の Broker を流用したり、勝手に止めたりはしません。手順4の設定がすべて必要です。読み取り先とコマンドの作業場所は別々に指定し、後者は `allowed-roots.txt` でも許可します。

```powershell
.\tools\start-tunnel-unified.cmd --check
```

点検だけでは Broker もトンネルも起動せず、実際の接続や承認窓の動作までは確かめません。対象が合っていれば次を実行し、表示を再確認して `START UNIFIED` と打ちます。

```powershell
.\tools\start-tunnel-unified.cmd
```

自分でビルドした同じフォルダの Broker を使います。Broker の接続先と対象アプリが一致したらトンネルを開きます。撮影はその後、都度の確認なしで行えます。窓に見える秘密は先に隠してください。コマンドと画面操作は**1件ずつ**、従来の承認窓で確認します。アプリによっては入力だけで自動保存されます。

停止は起動した窓で **Ctrl+C を1回**。両方の停止を確認したときだけ `[STOPPED]` を表示します。`[HOLD]` なら残ったプロセスと元のリクエストの状態を確認し、結果不明の操作は再送しないでください。作者の PC で、読み取り、コマンドの承認と拒否、撮影、1つのアプリでのクリック・スクロール・文字入れ（後ろにある窓も）、一括停止を確かめています（2026年12月）。ほかのアプリや環境は未確認です。

## 6. ChatGPT につなぐ（Web 版）

登録は **Web の ChatGPT**（chatgpt.com）で行います。ChatGPT のデスクトップアプリの「MCP」タブは、PC 上で直接起動する形（STDIO）か URL（HTTP）だけでトンネルを選べないので、ここでは使いません。画面の名前や場所は変わることがあるので、OpenAI の[カスタム MCP サーバーの案内](https://help.openai.com/en/articles/12584461)も確かめてください。

1. **先に手順5でトンネルを起動し、窓を開いたままにします。** 起動していないと、作成のときに「rate limit」などの表示で断られることがあります。
2. chatgpt.com で「設定」→「アプリ」（または「コネクタ」）を開き、作成を選びます。作成が見当たらないときは、「詳細設定」の開発者モード（またはカスタム MCP サーバーの作成）をオンにします。
3. 次のように入れて作成します。

| 項目 | 入れるもの |
| --- | --- |
| 名前 | 好きな名前（例：`Sora Commander`） |
| アイコン（任意） | PNG だけ、**10 KB 以下**、256×256 px 以上が推奨。大きな絵は 128×128 に縮めて色数を減らし、256×256 に戻すと収まりやすいです |
| 接続 | Tunnel。候補から、`tunnel-rust-id.txt` と同じ ID のトンネルを選びます |

4. 新しいチャットでこのアプリを選び、`ping` と `status` を頼みます。どちらも `"status": "OK"` なら接続できています。

前に試験用のアプリを作っていた場合は、同じトンネルにつながるので、確かめた後に削除しておくと迷いません。

`status` の `remote_ready: false` は、製品としての受け入れ確認をしていないという意味で、故障ではありません。

使える機能と操作ごとの承認の要否は `status` の `capabilities` に表示されます。
`permissions.owner_approval` は旧互換の固定値です。
`availability` の `NOT_CHECKED` は未確認を意味し、未接続を意味するものではありません。

## 止めた後・起動し直した後

統合起動では、コマンドと画面操作の1件ごとに、小さな結果票を残します。

- コマンドの結果票は、リクエスト ID、最終結果、時刻だけです。コマンドの中身、出力、パス、終了コードは残しません。対話式に入力するコマンドは対象外です。
- 画面操作の結果票は、操作 ID、最終結果、あれば短い理由コード、時刻だけです。入れた文字、位置、画像、アプリ名は残しません。

保存は7日間、それぞれ256件までです。

統合起動を止めて起動し直した後は、ChatGPT か dots に、元のリクエスト ID で `request_status` を、画面操作なら元の操作 ID で `window_action_status` を頼みます。

- `"status": "RECORDED"` と `source: RECEIPT` が返れば、結果が残っています。コマンドは `recorded_outcome`（`COMPLETED`、`CANCELLED`、`DENIED` など）、画面操作は `recorded_status`（`SENT`、`DENIED` など）を見ます。
- `UNKNOWN` と `receipt: NOT_FOUND` は、結果票が無いという意味です。何も実行されなかった証拠には**なりません**。
- 結果票は前回の起動の記録で、今の窓の状態ではありません。やり直しもしませんし、再送の許可にもなりません。`origin_verified: false` は、どのクライアントが頼んだかは確かめていないという意味です。

作者の PC で、完了したコマンド、実行中に Ctrl+C で止めたコマンド、送った画面操作、拒否した画面操作の結果を、起動し直した後に確かめています（2026年12月）。ほかの起動ファイルでは結果票を残しません。

## 困ったとき

| 表示 | 対応 |
| --- | --- |
| `This is an administrator console` | 管理者ではない PowerShell で開き直す |
| `The folder path contains a space` | 空白を含まないフォルダへ移す |
| `The tunnel client setting is missing or unreadable` | `tunnel-rust-client.txt` を作る |
| `The pinned tunnel client file could not be verified` | パスと、v0.0.22 の runtime 版かどうかを確かめる |
| `A tunnel client is already running or the loopback port is in use` | 動いているトンネルか、8080 番を使うプログラムを止める |
| `Start the local Owner Broker first` | 手順3の Broker を先に起動する |
| `A listed folder could not be admitted exactly as written` | 大文字と小文字まで実際の名前に合わせる。リンクは使えない |
| コマンドが承認窓の前に断られる | ハードリンクが2つ以上ある EXE は断ります。Windows PowerShell や `cmd.exe` の代わりに、PowerShell 7 の `pwsh.exe` をフルパスで使う |
| 頼んでいない承認窓が出た | **拒否**を押す |

### 結果が分からないコマンド

コマンドの実行中に Broker が突然止まると、同じコマンドは断られ続けます。二重に実行しないためです。まず、そのコマンドが何をしたかを自分で確かめてください。Broker を止めてから、次のコマンドで記録を見て、解除します。

```powershell
.\target\debug\sora-commander-broker.exe --list-unknown
```

```powershell
.\target\debug\sora-commander-broker.exe --resolve-unknown '一覧に出たID'
```
