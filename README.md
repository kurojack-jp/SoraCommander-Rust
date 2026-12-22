# Sora Commander (Rust)

English | **[日本語の説明はこちら](README.ja.md)**

**An open-source MCP server for Windows that lets ChatGPT work on your own PC: read the folders you allow, see one app window you choose, and click, scroll or type in that app, or run a command, only after you press Approve on your PC.**

You can use it from an ordinary ChatGPT chat, and from **dots**, ChatGPT's always-on agent, which uses the same apps. Ask "open the settings in that app and search for X", and ChatGPT takes a screenshot of the window, picks the spot, and asks to click. A review window appears on your PC; nothing is clicked until you press **Approve**.

It is the successor of the [Python edition](https://github.com/kurojack-jp/SoraCommander), rewritten in Rust.

> **Developer preview, source only.** It has been checked only on the author's PC and in a test VM. It lets an AI operate your PC, so use it only if you can read a review window and decide for yourself. `status` reports `remote_ready=false`: it has not been accepted for production use.

## What it does

| ChatGPT asks to | What happens |
| --- | --- |
| Read or search files in a folder you allowed | Done without a review window |
| Take a screenshot of the one app you chose | Done without a review window while the tunnel runs |
| Click, scroll or enter text in that app | A review window appears each time; done once, only if you approve |
| Run a command | A review window appears; run once, only if you approve |
| Read a folder you did not allow, or a file with a protected name | Refused |

- Approval happens only at the PC. There is no way to approve from somewhere else.
- A request whose outcome is unknown is never retried automatically.
- When something cannot be verified, it stops instead of acting.
- An action stops with `TARGET_CHANGED` if the window under the point no longer looks like the screenshot that was approved.

## Operating an app on your screen

Screen control is limited to one app you name by its package family name (`tunnel-rust-screen-app.txt`). Other windows and the rest of the desktop are not shown and cannot be touched.

- Click, scroll and text entry use UI Automation on the element under the point, not simulated mouse or keyboard input. The app is brought to the front after you approve.
- Password fields, disabled buttons and points hidden by another window are refused, even after approval.
- The Approve button in the review window accepts only real mouse or keyboard input from you. Nothing in the program can press it for you.

Verified on the author's PC (December 2026), from ChatGPT through the tunnel, with one app: opening its settings, scrolling, pressing a search button, and entering text into a search box, at 100%, 125% and 150% display scaling. At 100%, clicking, scrolling and text entry also worked while the app was behind another window. In a test VM, text entry and a menu click also worked in Windows Notepad; scrolling its text is not supported, because scrolling only works by bringing a hidden list item into view. Not yet verified: other apps, other monitors and 175% scaling. Some apps save as soon as text is entered.

From dots, on the same PC, searching in that app's settings worked (click and text entry). Talking through the app's chat box did not: the text shown in that box keeps changing, so the request stops. Boxes whose text changes on their own are not supported yet.

## Getting started

The full setup guide is [INSTALL.md](INSTALL.md) ([日本語](INSTALL.ja.md)). In short:

1. **Requirements.** Windows 11 x64, a normal (non-administrator) PowerShell, stable Rust (MSVC), Visual Studio Build Tools with "Desktop development with C++", PowerShell 7, Git for Windows. Python 3.13 only for the tests. For ChatGPT you also need OpenAI's `tunnel-client` and a ChatGPT plan that can connect custom MCP servers.
2. **Build** in a folder whose path has no spaces. The launchers use `target\debug`, so do not add `--release`.

   ```powershell
   git clone https://github.com/kurojack-jp/SoraCommander-Rust.git C:\Work\SoraCommander
   cd C:\Work\SoraCommander
   cargo build --locked
   ```

3. **Choose folders.** Settings live in `%USERPROFILE%\.config\sora-commander` as UTF-8 text. `allowed-roots.txt` lists up to 16 folders (`read: C:\Work\Notes` for read-only). Check them with `.\tools\start-owner-readonly.cmd --check`.
4. **Prepare the tunnel.** Create a tunnel and its API key by OpenAI's [Secure MCP Tunnel guide](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels). Use [tunnel-client v0.0.22](https://github.com/openai/tunnel-client/releases/tag/v0.0.22) (`tunnel-client-runtime-v0.0.22-windows-amd64.zip`); its SHA-256 is pinned and other versions are refused. Put these files in the settings folder:

   | File | Content |
   | --- | --- |
   | `tunnel-rust-client.txt` | `client: C:\Tools\tunnel-client\tunnel-client-runtime.exe` |
   | `tunnel-rust-id.txt` | The tunnel ID (`tunnel_...`) |
   | `tunnel-rust.key` | The API key only, one line (stored as plain text) |
   | `tunnel-rust-roots.txt` | Folders ChatGPT may read, `read: C:\Work\ProjectOne`, 1 to 16 lines |
   | `tunnel-rust-command-roots.txt` | Where commands run, `run: C:\Work\ProjectOne` (also allow it in `allowed-roots.txt`) |
   | `tunnel-rust-screen-app.txt` | The app to show and operate, `app: <package family name>` (see `Get-AppxPackage`) |

5. **Start everything with one launcher.** It checks the settings, starts its own Broker (the part that shows review windows), then opens the tunnel. Run the check first; it starts nothing.

   ```powershell
   .\tools\start-tunnel-unified.cmd --check
   ```

   ```powershell
   .\tools\start-tunnel-unified.cmd
   ```

   Read what it shows and type `START UNIFIED`. Press Ctrl+C once in that window to stop both the Broker and the tunnel. Smaller launchers exist for read-only, commands only, screenshots only and screen actions only; see the guide.
6. **Connect ChatGPT** in web ChatGPT (chatgpt.com), with the tunnel already running: Settings → Apps (or Connectors) → Create, connection type **Tunnel**, pick your tunnel ID. The desktop app's MCP tab cannot use a tunnel. In a new chat, select the app and ask for `ping` and `status`; both should return `"status": "OK"`. Once the app exists in ChatGPT, dots can use it too (see the dots note under "Operating an app on your screen").

If a review window appears that you did not ask for, press **Reject**.

## Know before you use it

- **Files in the folders you allow are sent to ChatGPT.** Do not allow folders that hold passwords or keys. Protection works by file name, so a secret written inside `config.yaml` is not caught.
- **Approved commands run with your Windows account.** They can reach other folders, and their output is sent to ChatGPT.
- **Everything in a screenshot is sent to ChatGPT.** It cannot tell what is secret. Hide secrets in the window first.
- It cannot protect you from other programs running under the same Windows account. The tunnel key is stored as plain text.

## Not included, not verified

- Prebuilt EXE, installer, code signing, auto-start, auto-update
- Muse connection, VM screen control, Obsidian and Codex helpers
- The limits listed under "Operating an app on your screen"

## With a local MCP client

Without a tunnel, run it as a stdio MCP server. Give your client the absolute path of the EXE and the arguments.

```powershell
.\target\debug\sora-commander-rust.exe --read-root 'C:\Work\ProjectOne'
```

`--read-root` can be given up to 16 times; match the real names, including case. Without it, the file-reading tools are not offered. `tool_catalog` lists the tools. Every other flag is off by default, and a repeated flag or a missing prerequisite stops the start. The flag table is in [README.ja.md](README.ja.md#ローカルの-mcp-クライアントで使う).

## Tests

```powershell
cargo test --locked
```

```powershell
py -3.13 -B tests/stdio_smoke.py target/debug/sora-commander-rust.exe
```

## License

The code is under [AGPL-3.0](LICENSE). The **Sora Commander** name and the character art are not covered; see [NOTICE.md](NOTICE.md).
