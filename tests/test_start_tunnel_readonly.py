"""Windows-only T1 protocol and launcher checks; never start a real tunnel."""
import ctypes
import json
import os
from pathlib import Path
import queue
import re
import shutil
import stat
import subprocess
import threading
import unittest
import uuid

CHECKOUT = Path(__file__).resolve().parents[1]
HOST = CHECKOUT / "target" / "debug" / "sora-commander-rust.exe"
BATCH = CHECKOUT / "tools" / "start-tunnel-readonly.cmd"
COMMAND_BATCH = CHECKOUT / "tools" / "start-tunnel-command.cmd"
SCREEN_BATCH = CHECKOUT / "tools" / "start-tunnel-screen.cmd"
WINDOW_ACTION_BATCH = CHECKOUT / "tools" / "start-tunnel-window-action.cmd"
UNIFIED_BATCH = CHECKOUT / "tools" / "start-tunnel-unified.cmd"
SCREEN_TEST_APP = "Synthetic.DoesNotExist_0123456789abc"
RUST = CHECKOUT / "src" / "tunnel_launch.rs"
CMD = Path(os.environ["SystemRoot"]) / "System32" / "cmd.exe"
VERSION = "2025-11-25"
ENV_NAMES = (
    "USERPROFILE", "SystemRoot", "WINDIR", "SystemDrive", "ProgramFiles", "ProgramFiles(x86)",
    "ProgramW6432", "ProgramData", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP",
)
STUB = r"""
use std::{env, fs, io::Write};
fn main() {
    let args: Vec<_> = env::args().skip(1).map(|arg| format!("{arg:?}")).collect();
    let mut out = fs::OpenOptions::new().write(true).create_new(true)
        .open(env::var_os("SCN_T1_OUTPUT").unwrap()).unwrap();
    write!(out, "[{}]", args.join(",")).unwrap();
    std::process::exit(23);
}
"""


def split_mcp_command(line):
    """One argv element per nonempty unquoted field, with the client escape rules."""
    args, word, quote, escaped, started = [], [], None, False, False
    for ch in line:
        if escaped:
            word.append(ch)
            escaped = False
        elif ch == "\\" and quote != "'":
            escaped = True
            started = True
        elif quote:
            if ch == quote:
                quote = None
            else:
                word.append(ch)
        elif ch in "\"'":
            quote = ch
            started = True
        elif ch.isspace():
            if started:
                args.append("".join(word))
                word, started = [], False
        else:
            word.append(ch)
            started = True
    if escaped or quote:
        raise ValueError("unterminated MCP command")
    if started:
        args.append("".join(word))
    return args


class TunnelLauncher(unittest.TestCase):
    def setUp(self):
        self.assertTrue(HOST.is_file(), "build the debug Host first")
        self.rustc = shutil.which("rustc")
        self.assertIsNotNone(self.rustc, "rustc is required")
        # Resolve the installed compiler before replacing USERPROFILE. A
        # rustup shim has no default toolchain in the synthetic profile.
        if rustup := shutil.which("rustup"):
            probe = subprocess.run([rustup, "which", "rustc"], cwd=CHECKOUT,
                                   stdin=subprocess.DEVNULL, capture_output=True,
                                   text=True, encoding="utf-8", errors="replace", timeout=15)
            self.assertEqual(probe.returncode, 0, "installed rustc could not be resolved")
            self.rustc = probe.stdout.strip()
            self.assertTrue(Path(self.rustc).is_file(), "installed compiler not found")
        self.base = CHECKOUT / "target" / ("t1-python-" + uuid.uuid4().hex)
        self.files = set()
        self.dirs = []
        self.dir(self.base)
        self.addCleanup(self.cleanup_fixture)
        self.profile = self.dir(self.base / "profile space")
        self.scratch = self.dir(self.base / "scratch")
        self.env = os.environ.copy()
        self.env.update(USERPROFILE=str(self.profile), TEMP=str(self.scratch), TMP=str(self.scratch),
                        LOCALAPPDATA=str(self.profile / "AppData" / "Local"),
                        APPDATA=str(self.profile / "AppData" / "Roaming"))

    def dir(self, path):
        if not path.parent.exists():
            self.dir(path.parent)
        path.mkdir()
        self.dirs.append(path)
        return path

    def file(self, path, data=None):
        self.files.add(path)
        if data is not None:
            path.write_bytes(data)
        return path

    def cleanup_fixture(self):
        def ordinary(path, directory):
            attrs = path.lstat().st_file_attributes
            self.assertFalse(attrs & stat.FILE_ATTRIBUTE_REPARSE_POINT, "linked fixture")
            self.assertEqual(bool(attrs & stat.FILE_ATTRIBUTE_DIRECTORY), directory)
        for path in self.files:
            try:
                ordinary(path, False)
            except FileNotFoundError:
                continue
            path.unlink()
        for path in reversed(self.dirs):
            ordinary(path, True)
            path.rmdir()

    def command(self, args, *, env=None, cwd=None, timeout=30):
        return subprocess.run(args, cwd=cwd or self.base, env=env or self.env, stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, encoding="utf-8", errors="replace",
                              timeout=timeout, check=False)

    def batch(self, path, flag=""):
        self.assertTrue(re.fullmatch(r"[a-zA-Z]:[a-zA-Z0-9_.\\:-]+", str(path)), "fixture path must be simple")
        return self.command(f'"{CMD}" /d /s /c ""{path}" {flag}"')

    def expect_blocked(self, result, default, label):
        self.assertIn(result.returncode, {default, 3}, result.stdout + result.stderr)
        self.assertEqual(len(result.stdout.strip().splitlines()), 1, result.stdout)
        self.assertTrue(result.stdout.startswith("[HOLD] "), result.stdout)
        self.assertNotIn(str(self.profile), result.stdout + result.stderr)
        detail = result.stdout.strip()
        print(f"{label}: exit {result.returncode}: {detail}")

    def test_real_batch_rejects_bad_argument(self):
        result = self.batch(BATCH, "--not-a-launch-mode")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("Usage:", result.stderr)

    def test_real_command_batch_rejects_bad_argument(self):
        result = self.batch(COMMAND_BATCH, "--not-a-launch-mode")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("Usage: start-tunnel-command.cmd [--check]", result.stderr)

    def test_real_screen_batch_rejects_bad_argument(self):
        result = self.batch(SCREEN_BATCH, "--not-a-launch-mode")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("Usage: start-tunnel-screen.cmd [--check]", result.stderr)

    def test_copied_unified_batch_forwards_only_fixed_modes(self):
        self.check_copied_batch(UNIFIED_BATCH, "--start-tunnel-unified", "--check-tunnel-unified")
        launcher = self.base / "checkout" / "tools" / UNIFIED_BATCH.name
        for extra in ("--start", "--check --check", "--dev-broker-read", '""', '--check ""'):
            result = self.batch(launcher, extra)
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertIn("Usage: start-tunnel-unified.cmd [--check]", result.stderr)
            self.assertFalse((self.base / "argv.json").exists())

    def test_copied_screen_batch_forwards_modes_and_exit_code(self):
        self.check_copied_batch(SCREEN_BATCH, "--start-tunnel-screen", "--check-tunnel-screen")

    def test_copied_batch_forwards_modes_and_exit_code(self):
        self.check_copied_batch(BATCH, "--start-tunnel-readonly", "--check-tunnel-launch")

    def test_copied_command_batch_forwards_modes_and_exit_code(self):
        self.check_copied_batch(COMMAND_BATCH, "--start-tunnel-command", "--check-tunnel-command")

    def check_copied_batch(self, batch, start, check):
        synthetic = self.dir(self.base / "checkout")
        bin_dir = self.dir(synthetic / "target" / "debug")
        scripts = self.dir(synthetic / "tools")
        launcher = self.file(scripts / batch.name, batch.read_bytes())
        executable = self.file(bin_dir / HOST.name)
        self.file(executable.with_suffix(".pdb"))
        source = self.file(self.base / "fake-host.rs", STUB.encode("ascii"))
        record = self.file(self.base / "argv.json")
        result = self.command([self.rustc, str(source), "--crate-name", "t1_fake_host", "-o", str(executable)], timeout=90)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.env["SCN_T1_OUTPUT"] = str(record)
        for flag, mode in [("", start), ("--check", check)]:
            result = self.batch(launcher, flag)
            self.assertEqual(result.returncode, 23, result.stdout + result.stderr)
            self.assertEqual(json.loads(record.read_text(encoding="utf-8")), [mode, str(synthetic)])
            self.assertFalse(record.lstat().st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT)
            record.unlink()

    def test_production_entry_points_hold_without_owner_settings_and_reject_a_copy(self):
        self.check_production_entry_points("--check-tunnel-launch", "--start-tunnel-readonly")

    def test_production_command_entry_points_hold_with_synthetic_profile(self):
        self.check_production_entry_points("--check-tunnel-command", "--start-tunnel-command")

    def test_production_screen_entry_points_hold_with_synthetic_profile(self):
        self.check_production_entry_points("--check-tunnel-screen", "--start-tunnel-screen")

    def check_production_entry_points(self, check, start):
        source = RUST.read_text(encoding="utf-8")
        self.assertRegex(source, r'(?m)^const CLIENT_SHA256: Option<&str> = Some\("[0-9a-f]{64}"\);$')
        # Without any Owner settings the real modes must stop at the missing client setting.
        self.assertFalse((self.profile / ".config").exists(), "not safe to run the start mode")
        elevated = bool(ctypes.windll.shell32.IsUserAnAdmin())
        print(f"Real Host test console elevated: {elevated}")
        expected = 10
        synthetic = self.dir(self.base / "checkout")
        folder = self.dir(synthetic / "target" / "debug")
        copied = self.file(folder / HOST.name)
        shutil.copyfile(HOST, copied)
        for mode in (check, start):
            for checkout, normal_code, label in ((CHECKOUT, expected, mode),
                                                   (synthetic, 16, mode + " copy")):
                result = self.command([str(HOST), mode, str(checkout)])
                if elevated:
                    self.assertEqual(result.returncode, 19, result.stdout + result.stderr)
                    self.assertEqual(result.stdout.splitlines(), [
                        "[HOLD] This is an administrator console. Open a normal PowerShell window and try again."
                    ])
                self.expect_blocked(result, 19 if elevated else normal_code, label)

    def test_fake_parent_stdio_and_read_root(self):
        self.check_fake_parent(False)

    def test_fake_parent_command_catalog_without_calling_a_tool(self):
        self.check_fake_parent(True)

    def test_fake_parent_screen_catalog_without_calling_a_tool(self):
        self.check_fake_parent(False, screen_mode=True)

    def check_fake_parent(self, command_mode, screen_mode=False):
        synthetic = self.dir(self.base / "checkout")
        docs = self.dir(synthetic / "docs")
        spaced = self.dir(synthetic / "two words")
        first = self.file(docs / "sample.txt", b"synthetic first")
        second = self.file(spaced / "sample.txt", b"synthetic second")
        outside = self.file(synthetic / "outside.txt", b"synthetic outside")
        source = RUST.read_text(encoding="utf-8")
        host_template = re.search(r'(?m)^const MCP_COMMAND_HOST: &str = r#"([^\n]*)"#;$', source)
        root_template = re.search(r'(?m)^const MCP_COMMAND_ROOT: &str = r#"([^\n]*)"#;$', source)
        self.assertIsNotNone(host_template)
        self.assertIsNotNone(root_template)
        command = host_template[1].replace("{checkout}", synthetic.as_posix())
        expected_args = [(synthetic / "target" / "debug" / HOST.name).as_posix()]
        if command_mode:
            flags = re.search(r'(?m)^\s*mcp_flags: "( --tunnel-command [^"]+)",$', source)
            command_template = re.search(r'(?m)^\s*argument: r#"([^\n]*)"#,$', source)
            self.assertIsNotNone(flags)
            self.assertIsNotNone(command_template)
            command += flags[1]
            expected_args.extend(("--tunnel-command", "--dev-broker-read", "--dev-broker-effects"))
        if screen_mode:
            prefix = re.search(r'(?m)^\s*args_prefix: "( --tunnel-screen --screen-app )",$', source)
            self.assertIsNotNone(prefix)
            command += prefix[1] + SCREEN_TEST_APP
            expected_args.extend(("--tunnel-screen", "--screen-app", SCREEN_TEST_APP))
        command += "".join(root_template[1].replace("{root}", p.as_posix()) for p in (docs, spaced))
        expected_args.extend(("--read-root", docs.as_posix(), "--read-root", spaced.as_posix()))
        if command_mode:
            command += command_template[1].replace("{root}", spaced.as_posix())
            expected_args.extend(("--command-check-root", spaced.as_posix()))
        args = split_mcp_command(command)
        self.assertEqual(args, expected_args)
        self.assertEqual(split_mcp_command(r'''one "two three" 'literal\slash' escaped\ value'''),
                         ["one", "two three", r"literal\slash", "escaped value"])
        args[0] = str(HOST)
        upper_env = {key.upper(): value for key, value in self.env.items()}
        env = {key: upper_env[key.upper()] for key in ENV_NAMES if key.upper() in upper_env}
        with subprocess.Popen(args, cwd=synthetic, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True, encoding="utf-8") as child:
            messages = queue.Queue()
            def reader():
                for line in child.stdout:
                    messages.put(line)
                messages.put(None)
            threading.Thread(target=reader, daemon=True).start()
            n = 0
            def request(method, params=None, notification=False):
                nonlocal n
                body = {"jsonrpc": "2.0", "method": method}
                if params is not None:
                    body["params"] = params
                if not notification:
                    n += 1
                    body["id"] = n
                child.stdin.write(json.dumps(body) + "\n")
                child.stdin.flush()
                if notification:
                    return None
                line = messages.get(timeout=15)
                self.assertIsNotNone(line, "Host closed stdout before reply")
                reply = json.loads(line)
                self.assertEqual(reply["id"], n)
                return reply
            try:
                hello = request("initialize", {
                    "protocolVersion": VERSION, "capabilities": {},
                    "clientInfo": {"name": "synthetic-fake-parent", "version": "1"},
                })
                self.assertIn("tools", hello["result"]["capabilities"])
                request("notifications/initialized", notification=True)
                tools = request("tools/list")["result"]["tools"]
                if command_mode:
                    expected = set("""
                        activity compare_text_files find_files get_config git_diff git_head git_log git_show
                        git_snapshot list_folder list_folder_page list_sessions list_tasks path_info ping
                        previous_output previous_sessions read_image_file read_many_text_files read_text_chunk
                        read_text_file read_text_lines read_text_page recovery_overview request_status review_status
                        search_code sha256_file status tool_catalog run_command read_process_output
                        await_process_output await_command_result
                    """.split())
                    self.assertEqual(len(tools), 34)
                    self.assertEqual({t["name"] for t in tools}, expected)
                    for tool in tools:
                        if tool["name"] == "run_command":
                            self.assertNotIn("annotations", tool)
                        else:
                            self.assertEqual(tool["annotations"], {"readOnlyHint": True})
                elif screen_mode:
                    expected = set("""
                        activity compare_text_files find_files get_config git_diff git_head git_log git_show
                        git_snapshot list_folder list_folder_page list_sessions list_tasks path_info ping
                        previous_output previous_sessions read_image_file read_many_text_files read_text_chunk
                        read_text_file read_text_lines read_text_page recovery_overview request_status review_status
                        search_code sha256_file status tool_catalog capture_window
                    """.split())
                    self.assertEqual(len(tools), 31)
                    self.assertEqual({t["name"] for t in tools}, expected)
                    self.assertTrue(all(t.get("annotations") == {"readOnlyHint": True} for t in tools))
                else:
                    self.assertEqual(len(tools), 30)
                    self.assertTrue(all(t.get("annotations") == {"readOnlyHint": True} for t in tools))
                    read = lambda p: request("tools/call", {
                        "name": "read_text_file", "arguments": {"path": str(p)},
                    })
                    config = request("tools/call", {"name": "get_config", "arguments": {}})
                    self.assertEqual(config["result"]["structuredContent"]["readRootCount"], 2)
                    self.assertEqual(read(first)["result"]["structuredContent"]["content"], "synthetic first")
                    self.assertEqual(read(second)["result"]["structuredContent"]["content"], "synthetic second")
                    refused = read(outside)
                    self.assertTrue("error" in refused or refused["result"].get("isError") is True)
                    self.assertNotIn("synthetic outside", json.dumps(refused))
            finally:
                child.stdin.close()
                try:
                    code = child.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    child.kill()  # Only this synthetic stdio Host started by the test.
                    child.wait(timeout=10)
                    raise
            self.assertEqual(code, 0, child.stderr.read())


    def test_real_window_action_batch_rejects_bad_argument(self):
        result = self.batch(WINDOW_ACTION_BATCH, "--not-a-launch-mode")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("Usage: start-tunnel-window-action.cmd [--check]", result.stderr)

    def test_copied_window_action_batch_forwards_modes_and_exit_code(self):
        self.check_copied_batch(WINDOW_ACTION_BATCH, "--start-tunnel-window-action", "--check-tunnel-window-action")

    def test_production_window_action_entry_points_reject_synthetic_checkout(self):
        synthetic = self.dir(self.base / "checkout")
        folder = self.dir(synthetic / "target" / "debug")
        copied = self.file(folder / HOST.name)
        shutil.copyfile(HOST, copied)
        self.assertFalse((self.profile / ".config").exists())
        elevated = bool(ctypes.windll.shell32.IsUserAnAdmin())
        for mode in ("--check-tunnel-window-action", "--start-tunnel-window-action"):
            result = self.command([str(HOST), mode, str(synthetic)])
            self.assertEqual(result.returncode, 19 if elevated else 16, result.stdout + result.stderr)
            self.expect_blocked(result, 19 if elevated else 16, mode)

    def test_fake_parent_window_action_catalog_without_calling_a_tool(self):
        root = self.dir(self.base / "synthetic read root")
        source = RUST.read_text(encoding="utf-8")
        host = re.search(r'(?m)^const MCP_COMMAND_HOST: &str = r#"([^\n]*)"#;$', source)
        read_root = re.search(r'(?m)^const MCP_COMMAND_ROOT: &str = r#"([^\n]*)"#;$', source)
        prefix = re.search(r'(?m)^\s*args_prefix: "( --tunnel-window-action --screen-app )",$', source)
        self.assertIsNotNone(host)
        self.assertIsNotNone(read_root)
        self.assertIsNotNone(prefix)
        command = host[1].replace("{checkout}", CHECKOUT.as_posix()) + prefix[1] + SCREEN_TEST_APP
        command += read_root[1].replace("{root}", root.as_posix())
        args = split_mcp_command(command)
        self.assertEqual(args, [HOST.as_posix(), "--tunnel-window-action", "--screen-app", SCREEN_TEST_APP,
                                "--read-root", root.as_posix()])
        args[0] = str(HOST)
        incoming = [
            {"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":VERSION,"capabilities":{},"clientInfo":{"name":"synthetic-fake-parent","version":"1"}}},
            {"jsonrpc":"2.0","method":"notifications/initialized"},
            {"jsonrpc":"2.0","id":2,"method":"tools/list"},
        ]
        env = {key: self.env[key] for key in ENV_NAMES if key in self.env}
        with subprocess.Popen(args, cwd=self.base, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True, encoding="utf-8") as child:
            messages = queue.Queue()
            def reader():
                for line in child.stdout:
                    messages.put(line)
                messages.put(None)
            threading.Thread(target=reader, daemon=True).start()
            try:
                for message in incoming:
                    child.stdin.write(json.dumps(message) + "\n")
                    child.stdin.flush()
                    if "id" not in message:
                        continue
                    line = messages.get(timeout=15)
                    self.assertIsNotNone(line, "Host closed stdout before reply")
                    reply = json.loads(line)
                    self.assertEqual(reply["id"], message["id"])
                tools = reply["result"]["tools"]
                expected = set("""
                    activity compare_text_files find_files get_config git_diff git_head git_log git_show
                    git_snapshot list_folder list_folder_page list_sessions list_tasks path_info ping
                    previous_output previous_sessions read_image_file read_many_text_files read_text_chunk
                    read_text_file read_text_lines read_text_page recovery_overview request_status review_status
                    search_code sha256_file status tool_catalog capture_window request_window_action window_action_status
                """.split())
                self.assertEqual(len(tools), 33)
                self.assertEqual({tool["name"] for tool in tools}, expected)
                for tool in tools:
                    if tool["name"] == "request_window_action":
                        self.assertNotIn("annotations", tool)
                    else:
                        self.assertEqual(tool["annotations"], {"readOnlyHint": True})
            finally:
                child.stdin.close()
                try:
                    code = child.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    child.kill()  # Only this synthetic stdio Host started by the test.
                    child.wait(timeout=10)
                    raise
            self.assertEqual(code, 0, child.stderr.read())


if __name__ == "__main__":
    unittest.main(verbosity=2)
