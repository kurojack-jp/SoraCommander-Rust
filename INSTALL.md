# Installation

[Back to README](README.md) · **[日本語の手順はこちら](INSTALL.ja.md)**

Sora Commander is source only: you build it yourself. There is no prebuilt EXE or installer.

Once it is set up, ChatGPT can read the folders you allow, see one app window you choose, and ask to click, scroll, type or run a command on your PC. You can use it from an ordinary ChatGPT chat, and also from **dots**, which uses the same ChatGPT app: dots can look at that app on your local PC and operate it for you. Every click, scroll, text entry and command still stops at a review window on your PC until you press **Approve**.

## Requirements

- Windows 11 (x64). Sign in with your own account and use a **non-administrator** PowerShell.
- [Rust](https://rustup.rs/) stable, MSVC toolchain. The author used 1.100.0.
- Visual Studio Build Tools with **Desktop development with C++**. It provides the linker, builds SQLite, and its Windows SDK `rc.exe` embeds the app icon (without `rc.exe` the build still works, with a warning and no icon).
- PowerShell 7 (`pwsh.exe`). Commands that ChatGPT asks to run also use it.
- Git for Windows, to get the source and for `--git-local-read`.
- Python 3.13, only to run the tests.

To use it from ChatGPT you also need OpenAI's `tunnel-client` and a ChatGPT plan that can connect custom MCP servers.

## Let your AI assistant set it up (optional)

Copy this into an AI coding assistant that can run commands on your Windows PC. It stops before anything only you should do.

```text
Set up Sora Commander (Rust) on this Windows 11 PC by following
https://github.com/kurojack-jp/SoraCommander-Rust/blob/main/INSTALL.md

- Use a non-administrator PowerShell. Clone into a folder with no spaces, e.g. C:\Work\SoraCommander.
- Check and, if missing, tell me how to install: Rust (MSVC), Visual Studio Build Tools
  "Desktop development with C++", PowerShell 7, Git. Ask before installing anything.
- Run `cargo build --locked`. Do not use --release.
- Ask me which folders to allow and which app to show, then write the settings files
  in %USERPROFILE%\.config\sora-commander. Never ask me to paste the API key into the chat:
  tell me to run the masked Read-Host command from INSTALL.md myself.
- Run `.\tools\start-tunnel-unified.cmd --check` and show me the result.
- Stop there. I will start the launcher, type START UNIFIED, connect ChatGPT and
  answer every review window myself. Never press Approve or answer a review window.
```

## 1. Build

Put the source in a folder **whose path has no spaces**. The launchers refuse a path with a space, and folders inside AppData or Program Files.

```powershell
git clone https://github.com/kurojack-jp/SoraCommander-Rust.git C:\Work\SoraCommander
cd C:\Work\SoraCommander
cargo build --locked
```

This makes two programs in `target\debug`. The launchers use this folder, so do not add `--release`.

| File | Role |
| --- | --- |
| `sora-commander-rust.exe` | The MCP server (Host). Reads files and passes requests to the Broker |
| `sora-commander-broker.exe` | The Broker. Shows the review window and carries out only what you approved |

## 2. Choose the folders

Settings are UTF-8 text files in `%USERPROFILE%\.config\sora-commander`. Create the folder if it does not exist.

```powershell
New-Item -ItemType Directory -Force "$env:USERPROFILE\.config\sora-commander"
```

**Files in the folders you allow are read without a review window and sent to ChatGPT.** Names such as `.env` or `credentials` are refused, but only by name. A password written inside `appsettings.json` or `config.yaml` will be read. Do not allow folders that hold such files.

### Folders for the Broker: `allowed-roots.txt`

```text
# Folders where commands may run and files may be handled
C:\Work\ProjectOne
# Read-only folders
read: C:\Work\ReferenceNotes
```

- Up to 16 entries in total. No quotes or environment variables.
- Without this file, only the source folder itself is allowed.
- Drive roots, Windows, Program Files, ProgramData, AppData and the user profile folder itself are refused.
- It is read once at startup. After a change, restart the Broker and the tunnel.

Check the settings with this command. It starts nothing.

```powershell
.\tools\start-owner-readonly.cmd --check
```

### Review window language: `language.txt` (optional)

One word, `en` or `ja`. Without it, the Windows display language is used.

## 3. Prepare the tunnel

1. Follow OpenAI's [Secure MCP Tunnel guide](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels) to create a tunnel and an API key for it.
2. Download `tunnel-client-runtime-v0.0.22-windows-amd64.zip` from [tunnel-client v0.0.22](https://github.com/openai/tunnel-client/releases/tag/v0.0.22) and unzip it anywhere. Files with `cloudflared` in the name are something else. Sora Commander checks the SHA-256 of `tunnel-client-runtime.exe` and will not start with any other file. Other versions are not supported.
3. Put these files in `%USERPROFILE%\.config\sora-commander`:

| File | Content |
| --- | --- |
| `tunnel-rust-client.txt` | `client: C:\Tools\tunnel-client\tunnel-client-runtime.exe` (one line, the absolute path where you put it) |
| `tunnel-rust-id.txt` | The tunnel ID (one line starting with `tunnel_`) |
| `tunnel-rust.key` | The API key only (one line) |
| `tunnel-rust-roots.txt` | Folders ChatGPT may read. One per line as `read: C:\Work\ProjectOne`, 1 to 16 lines |
| `tunnel-rust-command-roots.txt` | Where commands run (needed for commands and the unified launch). `run: C:\Work\ProjectOne`. Also allow it in `allowed-roots.txt` |
| `tunnel-rust-screen-app.txt` | The app to show and operate (needed for screenshots, screen actions and the unified launch). One line, `app: <package family name>` |

The key is stored as plain text. Do not paste it into a chat, a command line or an issue. In PowerShell 7 you can write it without showing it:

```powershell
$key = Read-Host -MaskInput 'API key'; [IO.File]::WriteAllText("$env:USERPROFILE\.config\sora-commander\tunnel-rust.key", $key); Remove-Variable key
```

Find the package family name with this command. Screen features can only select an app that has one.

```powershell
Get-AppxPackage | Select-Object Name, PackageFamilyName
```

## 4. Start the tunnel

### Everyday use: the unified launch

One launcher gives ChatGPT reading, commands, and screenshots and actions in your one app. It starts its own Broker first, then opens the tunnel. You do not start a Broker yourself for it.

Use a non-administrator PowerShell. Stop any Broker or tunnel you started earlier; the launcher does not reuse or stop another running Broker. All the files from step 3 are needed.

Check first. The check starts neither the Broker nor the tunnel, and does not test the real connection or the review window.

```powershell
.\tools\start-tunnel-unified.cmd --check
```

If the folders and app it shows are right, start it, read what it shows again, and type `START UNIFIED`. Any other input ends without starting.

```powershell
.\tools\start-tunnel-unified.cmd
```

- The Broker comes from the same folder you built. The tunnel opens only after the Broker and the target app match.
- Screenshots of the app are then taken without asking each time. Hide anything secret in that window first.
- Each command and each screen action is reviewed **one at a time** in the review window. Some apps save as soon as text is entered.
- It prints `[INFO] Command receipts are saved for this run (request_id and final status only).` See [After a stop or restart](#after-a-stop-or-restart).

To stop, press **Ctrl+C once** in that window. `[STOPPED]` appears only when both the Broker and the tunnel have stopped. If you see `[HOLD]`, check which processes are left and the state of the original request, and do not resend an action whose result is unknown.

Verified on the author's PC (December 2026): reading, command approve and reject, screenshots, clicking, scrolling and text entry in one app (also while it was behind another window), and stopping with one Ctrl+C. Not yet verified: other apps and environments.

### Smaller launchers

If you want less, pick one of these instead. Run each with `--check` first.

| Launcher | What ChatGPT can do | Broker | Type |
| --- | --- | --- | --- |
| `tools\start-tunnel-readonly.cmd` | Read folders | Not needed | `START` |
| `tools\start-tunnel-command.cmd` | Read, and run commands after approval | Needed | `START COMMANDS` |
| `tools\start-tunnel-screen.cmd` | Read, and take screenshots of one app | Not needed | `START SCREEN` |
| `tools\start-tunnel-window-action.cmd` | The above, plus click, scroll and text entry after approval | Needed | `START WINDOW ACTIONS` |

Where a Broker is needed, start it first in its own window and leave it open while you use the tunnel:

```powershell
.\target\debug\sora-commander-broker.exe --owner-settings C:\Work\SoraCommander
```

When it prints `[READY]`, it is running. Stop it with Ctrl+C in that window. For `start-tunnel-window-action.cmd`, start the Broker this way instead:

```powershell
$env:SORA_NEXT_WINDOW_ACTION_PILOT = '1'
.\target\debug\sora-commander-broker.exe --owner-settings C:\Work\SoraCommander
```

## 5. Connect ChatGPT (web)

Register it in **web ChatGPT** (chatgpt.com). The MCP tab of the ChatGPT desktop app only offers a local program (STDIO) or a URL (HTTP) and cannot use a tunnel. Screen names and places can change, so also check OpenAI's [guide to custom MCP servers](https://help.openai.com/en/articles/12584461).

1. **Start the tunnel first (step 4) and keep its window open.** Otherwise creation may be refused, for example with a "rate limit" message.
2. On chatgpt.com, open Settings → Apps (or Connectors) and choose Create. If there is no Create, turn on developer mode (or custom MCP server creation) under Advanced settings.
3. Fill it in and create it:

| Field | Value |
| --- | --- |
| Name | Any name, for example `Sora Commander` |
| Icon (optional) | PNG only, **10 KB or less**, 256×256 px or larger recommended. Shrinking a large picture to 128×128 with fewer colors, then back to 256×256, usually fits |
| Connection | Tunnel. Pick the tunnel whose ID matches `tunnel-rust-id.txt` |

4. In a new chat, select the app and ask for `ping` and `status`. If both return `"status": "OK"`, it is connected.

If you made a test app earlier, it connects to the same tunnel. Delete it after checking, so you do not pick the wrong one.

In `status`, `remote_ready: false` means it has not been accepted for production use; it is not a fault. `capabilities` shows what you can use and which actions need approval. `permissions.owner_approval` is a fixed value kept for compatibility. `NOT_CHECKED` in `availability` means "not checked", not "not connected".

### Using it from dots

Once the app exists in ChatGPT, dots can use it too, through the same app and the same tunnel. With the unified launch running, you can ask dots to look at your app and, for example, open its settings and search there. dots sees the screenshot and asks for each click or text entry; the review window appears on your PC as usual.

On the author's PC, dots searched in an app's settings (click and text entry) and looked up `request_status`. Talking through that app's chat box did not work, because the text in that box keeps changing and the request stops. Boxes whose text changes on their own are not supported.

## After a stop or restart

With the unified launch, each command and each screen action keeps a small receipt.

- A command receipt holds the request ID, final result and time, nothing else (no command, output, path or exit code). Commands that you type into interactively are not saved.
- A screen action receipt holds the action ID, final result, a short reason code if there is one, and the time, nothing else (no text, position, picture or app name).

Receipts are kept for 7 days, up to 256 of each kind.

After you stop and start the unified launch again, ask ChatGPT or dots for `request_status` with the original request ID, or `window_action_status` with the original action ID:

- `"status": "RECORDED"` with `source: RECEIPT` tells you what happened. The result is in `recorded_outcome` for a command (for example `COMPLETED`, `CANCELLED`, `DENIED`) and in `recorded_status` for a screen action (for example `SENT`, `DENIED`).
- `UNKNOWN` with `receipt: NOT_FOUND` means there is no receipt. It is **not** proof that nothing ran.
- A receipt is a record from an earlier run, not the current state of the window. It never re-runs anything and never allows a retry. `origin_verified: false` means it does not check which client sent the request.

Verified on the author's PC (December 2026): a completed command and a command stopped by Ctrl+C while running, a screen action that was sent and one that was denied all showed the right result after a restart. The smaller launchers do not keep receipts.

## Troubleshooting

| Message | What to do |
| --- | --- |
| `This is an administrator console` | Open a non-administrator PowerShell |
| `The folder path contains a space` | Move the source to a folder without spaces |
| `The tunnel client setting is missing or unreadable` | Create `tunnel-rust-client.txt` |
| `The pinned tunnel client file could not be verified` | Check the path, and that it is the v0.0.22 runtime |
| `A tunnel client is already running or the loopback port is in use` | Stop the running tunnel, or the program using port 8080 |
| `Start the local Owner Broker first` | Start the Broker (step 4, smaller launchers) first |
| `A listed folder could not be admitted exactly as written` | Match the real folder name, including upper and lower case. Links are not allowed |
| A command is refused before the review window | An EXE with two or more hard links is refused. Use PowerShell 7 `pwsh.exe` by full path instead of Windows PowerShell or `cmd.exe` |
| A review window appears that you did not ask for | Press **Reject** |

### A command whose result is unknown

If the Broker stops suddenly while a command is running, the same command is refused from then on, so it never runs twice. First check for yourself what the command did. Then stop the Broker, list the unknown records, and clear the one you checked:

```powershell
.\target\debug\sora-commander-broker.exe --list-unknown
```

```powershell
.\target\debug\sora-commander-broker.exe --resolve-unknown 'an ID from the list'
```
