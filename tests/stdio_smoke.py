"""Exercise the actual Rust binary using MCP over stdio."""
from contextlib import contextmanager
import base64
import ctypes
import difflib
import hashlib
import json
import os
import secrets
import stat
import struct
import zlib
from pathlib import Path
from queue import Empty, Full, Queue
import subprocess
import sys
from threading import Thread

VERSION = "2025-11-25"
TIMEOUT = 10
MAX_LINE = 1048576
NO_PERMISSIONS = dict.fromkeys((
    "file_reads", "file_writes", "command_execution", "owner_approval",
    "broker", "broker_read", "network_listener",
), False)


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


def read_stdout(stdout, messages):
    try:
        while line := stdout.readline(MAX_LINE + 1):
            require(len(line) <= MAX_LINE and line.endswith(b"\n"),
                    "invalid stdout framing")
            messages.put(json.loads(line), timeout=TIMEOUT)
    except Full:
        return
    except (ValueError, OSError, AssertionError) as error:
        messages.put(error, timeout=TIMEOUT)
    finally:
        try:
            messages.put(None, timeout=TIMEOUT)
        except Full:
            pass


def check_read_cases(send, fixture):
    ids = iter(range(20, 100))

    def read(path, **arguments):
        return send("tools/call", next(ids), {
            "name": "read_text_file", "arguments": {"path": str(path), **arguments},
        })

    def expect(path, data, **arguments):
        reply = read(path, **arguments)
        require("result" in reply and reply["result"].get("isError") is not True, "read failed")
        require(reply["result"]["structuredContent"] == {
            "content": data.decode("utf-8"),
            "bytes": len(data),
            "sha256": hashlib.sha256(data).hexdigest(),
        }, "content, byte count or hash differed")

    def deny(path, **arguments):
        reply = read(path, **arguments)
        require("error" in reply or (reply["result"].get("isError") is True
                and "structuredContent" not in reply["result"]), "refused read returned data or success")

    data = fixture.data
    expect(fixture.normal, data, max_bytes=len(data))
    expect(fixture.empty, b"")
    expect(fixture.max, b"x" * 65536)
    for path in (fixture.outside, fixture.protected, fixture.folded_secret, fixture.invalid, fixture.hardlink,
                 fixture.directory, fixture.junction / fixture.outside.name, fixture.normal.name, str(fixture.normal) + ":other",
                 str(fixture.normal.parent) + "\\..\\ReadA\\" + fixture.normal.name,
                 str(fixture.normal.parent / fixture.normal.name.upper())):
        deny(path)
    for cap in (0, 65537, True, None, len(data) - 1):
        deny(fixture.normal, max_bytes=cap)
    deny(fixture.normal, read_root=str(fixture.outside.parent))
    with fixture.normal.open("r+b"):
        deny(fixture.normal)
    expect(fixture.normal, data)


def check_page_cases(send, fixture):
    ids = iter(range(100, 160))

    def page(path, **options):
        return send("tools/call", next(ids), {
            "name": "read_text_page", "arguments": {"path": str(path), **options},
        })

    def expect(path, source, content, expected_offset, next_offset, **options):
        reply = page(path, **options)
        require("result" in reply and reply["result"].get("isError") is not True,
                "page failed")
        require(reply["result"]["structuredContent"] == {
            "content": content, "offset": expected_offset, "next_offset": next_offset,
            "total_bytes": len(source), "sha256": hashlib.sha256(source).hexdigest(),
            "truncated": next_offset < len(source),
        }, "page content, offsets or digest differed")

    def deny(path, **options):
        reply = page(path, **options)
        require("error" in reply or (reply["result"].get("isError") is True
                and "structuredContent" not in reply["result"]), "refused page returned data or success")

    data = "A🍎Z".encode()
    expect(fixture.page_utf8, data, "A", 0, 1, max_bytes=3)
    expect(fixture.page_utf8, data, "🍎", 1, 5, offset=1, max_bytes=4)
    expect(fixture.page_utf8, data, "Z", 5, 6, offset=5)
    expect(fixture.page_utf8, data, "", 6, 6, offset=6)
    expect(fixture.empty, b"", "", 0, 0)
    expect(fixture.page_max, b"x" * (4 * 1024 * 1024), "xx", 65535, 65537,
           offset=65535, max_bytes=2)
    for options in ({"offset": 1, "max_bytes": 3}, {"offset": 2}, {"offset": 7},
                    {"offset": 4 * 1024 * 1024 + 1}, {"offset": True}, {"offset": -1},
                    {"max_bytes": 0}, {"max_bytes": 65537}, {"max_bytes": True}):
        deny(fixture.page_utf8, **options)
    for path in (fixture.invalid_tail, fixture.page_over, fixture.hardlink, fixture.protected,
                 fixture.junction / fixture.outside.name):
        deny(path, max_bytes=1)
    with fixture.page_utf8.open("r+b"):
        deny(fixture.page_utf8, max_bytes=1)


def call_read_tool(send, request_id, tool, path, **options):
    return send("tools/call", request_id, {
        "name": tool, "arguments": {"path": str(path), **options},
    })


def assert_denied_read(reply):
    require("error" in reply or (reply["result"].get("isError") is True
            and "structuredContent" not in reply["result"]), "refused read returned data or success")


def check_hash_cases(send, fixture):
    ids = iter(range(160, 200))
    aligned_ns = 1700000000123456700
    os.utime(fixture.invalid, ns=(aligned_ns, aligned_ns))
    require(fixture.invalid.stat().st_mtime_ns == aligned_ns, "fixture lost 100 ns mtime precision")
    for path in (fixture.invalid, fixture.empty, fixture.normal, fixture.page_max):
        reply = call_read_tool(send, next(ids), "sha256_file", path)
        data = path.read_bytes()
        require(reply.get("result", {}).get("structuredContent") == {
            "sha256": hashlib.sha256(data).hexdigest(),
            "size_bytes": len(data), "modified_ns": path.stat().st_mtime_ns,
        }, "hash, length or verified mtime differed")
    for path in (fixture.outside, fixture.protected, fixture.hardlink,
                 fixture.junction / fixture.outside.name):
        assert_denied_read(call_read_tool(send, next(ids), "sha256_file", path))
    with fixture.normal.open("r+b"):
        assert_denied_read(call_read_tool(send, next(ids), "sha256_file", fixture.normal))


def check_lines_cases(send, fixture):
    ids = iter(range(200, 240))
    line_tool = "read_text_lines"

    def expect(path, start, maximum, count):
        reply = call_read_tool(send, next(ids), line_tool, path, start_line=start, max_lines=maximum)
        data = path.read_bytes()
        reference = data.decode("utf-8").splitlines(keepends=True)
        next_line = start + count
        require(reply.get("result", {}).get("structuredContent") == {
            "lines": [{"line": i + 1, "text": reference[i]} for i in range(start - 1, next_line - 1)],
            "start_line": start, "next_line": next_line, "total_lines": len(reference),
            "sha256": hashlib.sha256(data).hexdigest(), "truncated": next_line <= len(reference),
        }, "line selection, count, endings or digest differed")

    expect(fixture.lines, 1, 100, 13)
    expect(fixture.lines, 2, 2, 2)
    expect(fixture.lines, 14, 1, 0)
    expect(fixture.line_budget, 1, 50, 1)
    expect(fixture.line_budget, 2, 50, 1)
    expect(fixture.empty, 1, 50, 0)
    for options in ({"start_line": 15}, {"start_line": 0}, {"start_line": 1000001},
                    {"start_line": True}, {"max_lines": 101}, {"max_lines": 0}):
        assert_denied_read(call_read_tool(send, next(ids), line_tool, fixture.lines, **options))
    for path in (fixture.invalid_tail, fixture.page_over, fixture.hardlink,
                 fixture.junction / fixture.outside.name, fixture.line_over):
        assert_denied_read(call_read_tool(send, next(ids), line_tool, path))
    with fixture.lines.open("r+b"):
        assert_denied_read(call_read_tool(send, next(ids), line_tool, fixture.lines))


def check_info_cases(send, fixture, python_reference=None):
    ids = iter(range(250, 290))
    roots = [str(root) for root in fixture.roots]

    for path in (fixture.directory, fixture.roots[0], fixture.normal, fixture.invalid_tail,
                 fixture.empty, fixture.page_max, fixture.page_over):
        result = call_read_tool(send, next(ids), "path_info", path)
        require(result.get("result", {}).get("isError") is not True, "metadata returned error")
        result = result.get("result", {}).get("structuredContent")
        info = path.stat()
        file = stat.S_ISREG(info.st_mode)
        expected = {
            "type": "file" if file else "directory",
            "size_bytes": info.st_size if file else None,
            "modified_ns": info.st_mtime_ns,
            "sha256": hashlib.sha256(path.read_bytes()).hexdigest()
            if file and info.st_size <= 4 * 1024 * 1024 else None,
        }
        require(result == expected, "metadata or digest differed")
        if python_reference is not None:
            require(result == python_reference.path_info(str(path), roots), "Python path_info differed")

    for path in (fixture.outside, fixture.protected, fixture.hardlink, fixture.normal.name,
                 fixture.junction, fixture.junction / fixture.outside.name):
        assert_denied_read(call_read_tool(send, next(ids), "path_info", path))
    with fixture.normal.open("r+b"):
        assert_denied_read(call_read_tool(send, next(ids), "path_info", fixture.normal))


READ_TOOL_NAMES = (
    "read_text_file", "read_text_page", "read_text_lines", "sha256_file", "path_info",
    "list_folder", "list_folder_page", "find_files", "search_code", "read_many_text_files", "read_text_chunk", "read_image_file", "compare_text_files", "git_head", "git_log", "git_snapshot", "git_show", "git_diff",
)


def check_directory_cases(send, fixture, python_reference):
    roots = [str(root) for root in fixture.roots]
    ids = iter(range(300, 360))
    a, b = fixture.roots

    def query(tool, path, **options):
        reply = call_read_tool(send, next(ids), tool, path, **options)
        require(reply.get("result", {}).get("isError") is not True, f"{tool} returned error")
        result = reply.get("result", {}).get("structuredContent")
        require(isinstance(result, dict), f"{tool} returned no record")
        if python_reference is not None:
            expected = getattr(python_reference, tool)(str(path), roots, **options)
            require(result == expected, f"{tool} differed from Python")
        return result

    a_list = query("list_folder", a)
    names = {entry["name"] for entry in a_list["entries"]}
    require("日本語.txt" in names and not ({"prod.env", "hardlink.txt"} & names),
            "listing visibility differed")
    limited = query("list_folder", a, limit=2)
    require(len(limited["entries"]) == 2 and limited["truncated"]
            and limited["omitted_entries"] == a_list["omitted_entries"], "listing limits differed")
    nested = query("list_folder", b, depth=1)
    require(nested["omitted_entries"] >= 2
            and any(row.get("path") == "ListNested/Nested-File.txt" for row in nested["entries"])
            and not any(row.get("name") in {"Jump", "build"} for row in nested["entries"]),
            "recursive listing exposed ignored entries or missed descendants")
    page = query("list_folder_page", a, offset=1, limit=2)
    require(page["next_offset"] == 3 and page["truncated"], "directory page cursor differed")
    end = query("list_folder_page", fixture.bulk, offset=359, limit=2)
    require(end["total_entries"] == end["next_offset"] == 360
            and len(end["entries"]) == 1 and not end["truncated"], "multi-buffer directory page differed")
    empty = query("list_folder_page", fixture.directory)
    require(empty["entries"] == [] and empty["total_entries"] == 0, "empty directory differed")
    found = query("find_files", a, name=".TXT", max_results=2, depth=0)
    require(found["count"] == 2 and found["truncated"], "filename result limit differed")
    one = query("find_files", b, name="nested-file", depth=1)
    require(one["matches"] == [{"path": "ListNested/Nested-File.txt", "type": "file"}],
            "filename search missed case-insensitive match")
    for tool in ("list_folder", "list_folder_page", "find_files"):
        args = {"name": "example"} if tool == "find_files" else {}
        for path in (fixture.outside.parent, fixture.normal, fixture.junction):
            assert_denied_read(call_read_tool(send, next(ids), tool, path, **args))
    for options in ({"offset": True}, {"offset": 9999}, {"limit": 201}):
        assert_denied_read(call_read_tool(send, next(ids), "list_folder_page", a, **options))
    assert_denied_read(call_read_tool(send, next(ids), "list_folder", b, depth=5))
    assert_denied_read(call_read_tool(send, next(ids), "find_files", b, name="", depth=0))


def check_search_cases(send, fixture, python_reference):
    ids = iter(range(370, 400))
    cases = (
        (fixture.search_root, {"text": "STRASSE"}, 2, False),
        (fixture.search_root, {"text": "STRASSE", "max_results": 1}, 1, True),
        (fixture.search_root, {"text": "σΣ"}, 1, False),
        (fixture.search_budget, {"text": "absent"}, 0, True),
    )
    for path, options, count, truncated in cases:
        reply = call_read_tool(send, next(ids), "search_code", path, **options)
        result = reply.get("result", {}).get("structuredContent")
        require(isinstance(result, dict) and result["count"] == count
                and result["truncated"] is truncated, "search count or boundary differed")
        if python_reference is not None:
            expected = python_reference.search_code(str(path), [str(r) for r in fixture.roots], **options)
            require(result == expected, "source search differed from Python")
        if path == fixture.search_budget:
            require(result["scanned_files"] == 12, "12 MiB search bound was not enforced")
        else:
            require(result["skipped_large"] == 1 or truncated,
                    "source search did not report the size refusal")
    for path in (fixture.outside.parent, fixture.junction, fixture.normal):
        assert_denied_read(call_read_tool(send, next(ids), "search_code", path, text="value"))
    for options in ({"text": ""}, {"text": "a\nb"}, {"text": "x", "depth": 13}):
        assert_denied_read(call_read_tool(send, next(ids), "search_code", fixture.search_root, **options))


def check_bulk_chunk_cases(send, fixture, python_reference):
    ids = iter(range(400, 440))
    roots = [str(path) for path in fixture.roots]

    def bulk(paths, **options):
        return send("tools/call", next(ids), {
            "name": "read_many_text_files",
            "arguments": {"paths": [str(path) for path in paths], **options},
        })

    paths = [str(fixture.normal), str(fixture.empty)]
    result = bulk(paths).get("result", {}).get("structuredContent")
    require(isinstance(result, dict) and result["count"] == 2
            and [entry["path"] for entry in result["files"]] == paths, "bulk file order differed")
    if python_reference is not None:
        require(result == python_reference.read_many_text_files(paths, roots), "bulk read differed from Python")
    for invalid in ([], [fixture.normal] * 2, [fixture.normal, fixture.outside],
                    [fixture.normal, fixture.hardlink], [fixture.normal, fixture.page_max]):
        assert_denied_read(bulk(invalid))
    assert_denied_read(bulk(paths, max_bytes_per_file=True))

    for path, offset, cap, content, start, end in (
        (fixture.page_utf8, -1, 4, "Z", 5, 6),
        (fixture.page_utf8, 0, 4, "A", 0, 1),
        (fixture.page_utf8, 1, 4, "🍎", 1, 5),
        (fixture.page_utf8, 6, 4, "", 6, 6),
        (fixture.page_max, -1, 4, "xxxx", 4 * 1024 * 1024 - 4, 4 * 1024 * 1024),
    ):
        options = {"offset": offset, "max_bytes": cap}
        reply = call_read_tool(send, next(ids), "read_text_chunk", path, **options)
        data = reply.get("result", {}).get("structuredContent")
        require(isinstance(data, dict) and data["content"] == content
                and data["start_offset"] == start and data["next_offset"] == end,
                "chunk content or offsets differed")
        if python_reference is not None:
            require(data == python_reference.read_text_chunk(str(path), roots, **options),
                    "chunk differed from Python")
    for path, options in (
        (fixture.page_utf8, {"offset": 2}), (fixture.page_utf8, {"offset": 7}),
        (fixture.page_utf8, {"max_bytes": 3}), (fixture.invalid_tail, {}),
        (fixture.outside, {}), (fixture.junction / fixture.outside.name, {}),
    ):
        assert_denied_read(call_read_tool(send, next(ids), "read_text_chunk", path, **options))


def png_bytes(width=1, height=1, animated=False):
    def pack(kind, content):
        return struct.pack(">I", len(content)) + kind + content + struct.pack(
            ">I", zlib.crc32(kind + content))
    return (
        b"\x89PNG\r\n\x1a\n"
        + pack(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0))
        + (pack(b"acTL", struct.pack(">II", 1, 0)) if animated else b"")
        + pack(b"IDAT", zlib.compress(b"\x00\x00"))
        + pack(b"IEND", b"")
    )


def jpeg_bytes():
    def segment(marker, payload):
        return b"\xff" + bytes([marker]) + struct.pack(">H", len(payload) + 2) + payload
    # A 1x1 grayscale baseline image. One code for DC zero and one for AC EOB.
    single_code = b"\x01" + b"\x00" * 16
    return (
        b"\xff\xd8" + segment(0xdb, b"\x00" + b"\x01" * 64)
        + segment(0xc0, b"\x08\x00\x01\x00\x01\x01\x01\x11\x00")
        + segment(0xc4, b"\x00" + single_code + b"\x10" + single_code)
        + segment(0xda, b"\x01\x01\x00\x00\x3f\x00")
        + b"\x3f\xff\xd9"
    )


def check_image_cases(send, fixture, python_reference):
    ids = iter(range(450, 500))
    for path, mime in ((fixture.png, "image/png"), (fixture.jpeg, "image/jpeg")):
        reply = call_read_tool(send, next(ids), "read_image_file", path)
        result = reply.get("result", {})
        blocks = result.get("content", [])
        require(result.get("isError") is not True and len(blocks) == 2
                and blocks[0]["type"] == "text" and blocks[1]["type"] == "image",
                "image blocks not returned in order")
        raw = path.read_bytes()
        meta = json.loads(blocks[0]["text"])
        require(blocks[1]["mimeType"] == mime and base64.b64decode(blocks[1]["data"], validate=True) == raw
                and meta["width"] == meta["height"] == 1
                and meta["bytes"] == len(raw) and meta["sha256"] == hashlib.sha256(raw).hexdigest(),
                "image bytes or metadata differed")
        if python_reference:
            from sora_commander_next.image_reads import read_image
            require((meta, raw, mime) == read_image(str(path), [str(p) for p in fixture.roots]),
                    "image response differed from Python")
    for path, code in (
        (fixture.bad_jpeg, "NOT_IMAGE"), (fixture.bad_png, "NOT_IMAGE"),
        (fixture.animated, "NOT_IMAGE"), (fixture.big_axis, "IMAGE_DIMENSIONS_EXCEEDED"),
        (fixture.big_area, "IMAGE_DIMENSIONS_EXCEEDED"), (fixture.page_over, "IMAGE_TOO_LARGE"),
        (fixture.outside, "PATH_NOT_ALLOWED"), (fixture.hardlink, "PATH_NOT_ALLOWED"),
        (fixture.junction / fixture.outside.name, "PATH_NOT_ALLOWED"),
    ):
        reply = call_read_tool(send, next(ids), "read_image_file", path)
        result = reply.get("result", {})
        require(result.get("structuredContent") == {"status": "ERROR", "error": code}
                and all(block["type"] != "image" for block in result.get("content", [])),
                "image refusal returned unexpected code or image data")


def check_diff_cases(send, fixture, python_reference):
    ids = iter(range(500, 650))
    roots = [str(path) for path in fixture.roots]
    repeated_left = "old\n" + "repeat\n" * 197 + "tail-old\n"
    repeated_right = "new\n" + "repeat\n" * 198 + "tail-new\n"
    common = lambda n: "".join(f"same{i}\n" for i in range(n))
    cases = [
        ("", "", 3), ("", "one\n", 0), ("one\n", "", 0), ("one", "two", 3),
        ("a\nx\na\ny\n", "a\ny\na\nx\n", 3), ("a\ny\na\nx\n", "a\nx\na\ny\n", 0),
        (repeated_left, repeated_right, 3), (repeated_right, repeated_left, 8),
        ("old\n" + common(6) + "x\n", "new\n" + common(6) + "y\n", 3),
        ("old\n" + common(7) + "x\n", "new\n" + common(7) + "y\n", 3),
        ("一行\r\n二行\r末尾", "一行\n次\u2028末尾", 3),
        ("変" * 9000, "更" * 9000, 0),
        ("x" * 32768, "x" * 32768, 3),
    ]
    for index, (before, after, context) in enumerate(cases):
        args = {"before_path": str(fixture.file(fixture.diff_root / f"B{index}.txt", before.encode())),
                "after_path": str(fixture.file(fixture.diff_root / f"A{index}.txt", after.encode())),
                "context_lines": context}
        reply = send("tools/call", next(ids), {"name": "compare_text_files", "arguments": args})
        result = reply.get("result", {}).get("structuredContent")
        diff = "".join(difflib.unified_diff(before.splitlines(keepends=True),
                    after.splitlines(keepends=True), fromfile="before", tofile="after", n=context))
        expected = {
            "before_sha256": hashlib.sha256(before.encode()).hexdigest(),
            "after_sha256": hashlib.sha256(after.encode()).hexdigest(),
            "changed": before != after, "diff": diff[:16384], "diff_truncated": len(diff) > 16384,
        }
        require(result == expected, f"unified diff case {index} differed")
        if python_reference is not None:
            require(result == python_reference.compare_text_files(
                args["before_path"], args["after_path"], roots, context_lines=context),
                f"unified diff case {index} differed from Python tool")

    for left, right, context in (
        (fixture.normal, fixture.outside, 3), (fixture.outside, fixture.normal, 3),
        (fixture.normal, fixture.hardlink, 3), (fixture.normal, fixture.invalid, 3),
        (fixture.normal, fixture.page_max, 3), (fixture.normal, fixture.normal, 9),
        (fixture.normal, fixture.normal, True),
        (fixture.normal, fixture.junction / fixture.outside.name, 3),
    ):
        assert_denied_read(send("tools/call", next(ids), {
            "name": "compare_text_files", "arguments": {
                "before_path": str(left), "after_path": str(right), "context_lines": context,
            },
        }))


def check_diagnostics(tools, diagnostic, status, fixture):
    rows = sorted(
        ({"name": tool["name"], "input_schema": tool["inputSchema"]} for tool in tools),
        key=lambda tool: tool["name"],
    )
    expected_digest = hashlib.sha256(json.dumps(
        rows, sort_keys=True, ensure_ascii=True, separators=(",", ":"), allow_nan=False,
    ).encode("ascii")).hexdigest()
    catalog = diagnostic("tool_catalog", 25)
    config = diagnostic("get_config", 26)
    count = len(fixture.roots) if fixture else 0
    require(catalog == {
        "status": "LOCAL_REGISTRATION_SNAPSHOT",
        "registered_tool_count": len(rows),
        "registered_tool_names": [row["name"] for row in rows],
        "tool_schema_sha256": expected_digest,
        "installed_distribution_version": "0.1.3",
        "read_roots_configured": count > 0,
        "edit_pilot_attached": False,
        "chatgpt_tool_visibility": "UNVERIFIED",
        "protected_broker_acceptance": "NOT_ESTABLISHED_BY_CATALOG",
    }, "catalog differed from SDK registration")
    require(all(status[key] == catalog[key] for key in (
        "registered_tool_count", "tool_schema_sha256", "chatgpt_tool_visibility",
    )) and status["tool_catalog_scope"] == catalog["status"], "status differed from tool_catalog")
    require(config == {
        "devOnly": True, "rootsConfigured": False, "rootCount": 0,
        "protectedBrokerAcceptance": False,
        "readRootsConfigured": count > 0, "readRootCount": count,
    }, "config leaked input or did not reflect startup policy")


def check_git_head_cases(send, fixture):
    ids = iter(range(650, 720))

    def repo(name, head, loose=None, packed=None, extra=None):
        worktree = fixture.mkdir(fixture.git_fixtures / name)
        git = fixture.mkdir(worktree / ".git")
        if name == "Release 試験":
            attrs = git.lstat().st_file_attributes | stat.FILE_ATTRIBUTE_HIDDEN
            kernel = ctypes.WinDLL("kernel32", use_last_error=True)
            if not kernel.SetFileAttributesW(ctypes.c_wchar_p(str(git)), attrs):
                raise ctypes.WinError(ctypes.get_last_error())
        fixture.mkdir(git / "objects")
        refs = fixture.mkdir(git / "refs")
        heads = fixture.mkdir(refs / "heads")
        fixture.file(git / "HEAD", head)
        fixture.file(git / "config", b"[include]\npath = SYNTHETIC_DO_NOT_READ_CONFIG\n")
        if loose is not None:
            topic = fixture.mkdir(heads / "feature")
            fixture.file(topic / "topic", loose)
        if packed is not None:
            fixture.file(git / "packed-refs", packed)
        if extra is not None:
            fixture.file(git / extra, b"synthetic unsupported indirection")
        return worktree

    branch = b"ref: refs/heads/feature/topic\n"
    sha1 = b"a" * 40
    sha256 = b"b" * 64
    pack = b"# pack-refs\n" + sha1 + b" refs/heads/feature/topic\n"
    for root, state, expected, named in (
        (repo("Release 試験", branch, loose=sha256 + b"\n", packed=pack), "ATTACHED", sha256, True),
        (repo("Packed", branch, packed=pack), "ATTACHED", sha1, True),
        (repo("Detached", sha1 + b"\n"), "DETACHED", sha1, False),
        (repo("Unresolved", branch), "UNRESOLVED", None, True),
    ):
        reply = call_read_tool(send, next(ids), "git_head", root)
        result = reply.get("result", {}).get("structuredContent")
        require(result == {
            "state": state, "branch": "feature/topic" if named else None,
            "reference": "refs/heads/feature/topic" if named else None,
            "head": expected.decode() if expected is not None else None, "object_verified": False,
        }, "Git reference observation differed")
        assert_denied_read(call_read_tool(send, next(ids), "read_text_file", root / ".git" / "HEAD"))

    redirect = fixture.mkdir(fixture.git_fixtures / "Redirect")
    fixture.file(redirect / ".git", b"gitdir: SYNTHETIC_DO_NOT_FOLLOW\n")
    for root in (redirect, repo("Common", branch, extra="commondir"),
                 repo("OtherStore", branch, extra="gitdir"),
                 repo("InvalidRef", b"ref: refs/heads/.invalid\n"),
                 repo("Malformed", b"bad\n"), repo("Busy", branch, loose=b"a" * 1025),
                 fixture.outside.parent, fixture.junction):
        assert_denied_read(call_read_tool(send, next(ids), "git_head", root))


def check_git_log_cases(send, fixture, python_reference):
    ids = iter(range(730, 800))
    labels = [str(root) for root in fixture.roots]

    def repo(name, config=b"[core]\nrepositoryformatversion = 0\nbare = false\n"):
        root = fixture.mkdir(fixture.git_fixtures / f"Log-{name}")
        git = fixture.mkdir(root / ".git")
        objects = fixture.mkdir(git / "objects")
        refs = fixture.mkdir(fixture.mkdir(git / "refs") / "heads")
        fixture.mkdir(objects / "info")
        fixture.mkdir(objects / "pack")
        fixture.file(git / "config", config)
        fixture.file(git / "HEAD", b"ref: refs/heads/main\n")
        return root, git, objects, refs

    def tree():
        return b"tree 0\0"

    def envelope(subject, parents=(), offset="+0930", timestamp=1700000000, tree_id=None):
        tree_id = tree_id or hashlib.sha1(tree(), usedforsecurity=False).hexdigest()
        raw = (f"tree {tree_id}\n"
               + "".join(f"parent {parent}\n" for parent in parents)
               + f"author Fixture Author <fixture@example.invalid> {timestamp} {offset}\n"
               + "committer Fixture Committer <fixture@example.invalid> 1600000000 +0000\n\n"
               + subject).encode()
        return f"commit {len(raw)}\0".encode() + raw

    def object_file(objects, data, id=None, compressor=zlib.compress):
        id = id or hashlib.sha1(data, usedforsecurity=False).hexdigest()
        fanout = objects / id[:2]
        if not fanout.exists():
            fixture.mkdir(fanout)
        fixture.file(fanout / id[2:], compressor(data))
        return id

    root, git, objects, refs = repo("History 試験")
    object_file(objects, tree())
    first = object_file(objects, envelope("root\n", offset="-0000"))
    second = object_file(objects, envelope("日本語 subject\nnext line\n\nnote\n", [first], "-0330"))
    third = object_file(objects, envelope("tip\n", [second]))
    fixture.file(refs / "main", (third + "\n").encode())
    if python_reference is not None:
        from sora_commander_next.git_readonly import git_log as python_log
    for limit, expected_ids in ((1, [third]), (2, [third, second]), (10, [third, second, first])):
        reply = call_read_tool(send, next(ids), "git_log", root, limit=limit)
        result = reply.get("result", {}).get("structuredContent")
        require(isinstance(result, dict) and set(result) == {"content"}, "Git history result missing")
        rows = [line.split("\t", 3) for line in result["content"].splitlines()]
        require([row[0] for row in rows] == expected_ids and rows[0][1] == "Fixture Author"
                and rows[0][2].endswith("+09:30"), "Git history order or author date differed")
        if limit > 1:
            require(rows[1][2].endswith("-03:30") and rows[1][3] == "日本語 subject next line",
                    "Git subject folding or negative offset differed")
        if limit > 2:
            require(rows[2][2].endswith("Z"), "Git negative zero offset differed")
        if python_reference is not None:
            expected = python_log(str(root), labels, limit)
            require(result == expected, f"Git log differed from Python at limit {limit}: "
                    f"Rust={result['content']!r}; Python={expected['content']!r}")
    assert_denied_read(call_read_tool(send, next(ids), "git_log", root, paths=["a.txt"]))
    assert_denied_read(call_read_tool(send, next(ids), "git_log", root, limit=True))

    for name, build in (
        ("Missing", lambda objects: "a" * 40),
        ("HashMismatch", lambda objects: object_file(objects, envelope("mismatch\n"), id="b" * 40)),
        ("Merge", lambda objects: object_file(objects, envelope("merge\n", [first, second]))),
        ("Malformed", lambda objects: object_file(objects, b"commit 9999\0text")),
        ("InvalidDate", lambda objects: object_file(
            objects, envelope("invalid date\n", timestamp=253402300800))),
        ("TrailingZlib", lambda objects: object_file(objects, envelope("tail\n"),
                             compressor=lambda data: zlib.compress(data) + b"tail")),
        ("TruncatedZlib", lambda objects: object_file(objects, envelope("short\n"),
                              compressor=lambda data: zlib.compress(data)[:-3])),
        ("ExpandedLimit", lambda objects: object_file(objects, envelope("x" * (512 * 1024)))),
        ("BrokenParent", lambda objects: object_file(objects, envelope("tip\n", ["c" * 40]))),
    ):
        invalid, _, contents, refs = repo(name)
        id = build(contents)
        fixture.file(refs / "main", (id + "\n").encode())
        reply = call_read_tool(send, next(ids), "git_log", invalid, limit=2)
        try:
            assert_denied_read(reply)
        except AssertionError as error:
            raise AssertionError(f"Git log case {name}: {error}") from error

    shallow, git, contents, refs = repo("Shallow")
    id = object_file(contents, envelope("root\n"))
    fixture.file(refs / "main", (id + "\n").encode())
    fixture.file(git / "shallow", (id + "\n").encode())
    assert_denied_read(call_read_tool(send, next(ids), "git_log", shallow))
    packed, git, contents, refs = repo("PackedReplacement")
    id = object_file(contents, envelope("root\n"))
    fixture.file(refs / "main", (id + "\n").encode())
    fixture.file(git / "packed-refs", (f"{id} refs/replace/{id}\n").encode())
    assert_denied_read(call_read_tool(send, next(ids), "git_log", packed))
    assert_denied_read(call_read_tool(send, next(ids), "git_log", fixture.outside.parent))
    assert_denied_read(call_read_tool(send, next(ids), "git_snapshot", fixture.outside.parent))

    def sha1(data):
        return hashlib.sha1(data, usedforsecurity=False).digest()

    def git_index(rows):
        record = bytearray(b"DIRC" + (2).to_bytes(4, "big") + len(rows).to_bytes(4, "big"))
        for name, oid in rows:
            entry = bytearray(40)
            entry[24:28] = (0o100644).to_bytes(4, "big")
            entry.extend(bytes.fromhex(oid))
            entry.extend(len(name).to_bytes(2, "big"))
            entry.extend(name)
            entry.extend(b"\0" * (8 - len(entry) % 8))
            record.extend(entry)
        return record + sha1(record)

    def snapshot_fixture(name, *, dirty=False, protect=False):
        config = b"[core]\nrepositoryformatversion=0\nbare=false\nfilemode=false\nautocrlf=false\n"
        root, git, objects, refs = repo(name, config)
        old = object_file(objects, b"blob 4\0old\n")
        new = object_file(objects, b"blob 4\0new\n")
        tree_data = b"".join(b"100644 " + name + b"\0" + bytes.fromhex(old)
                             for name in (b"alpha.txt", b"gone.txt"))
        base = object_file(objects, f"tree {len(tree_data)}\0".encode() + tree_data)
        head = None
        for i in range(11):
            head = object_file(objects, envelope(f"snapshot {i}\n",
                               [head] if head else [], tree_id=base))
        fixture.file(refs / "main", (head + "\n").encode())
        index = [(b"alpha.txt", new if dirty else old), (b"gone.txt", old)]
        if dirty:
            index.append((b"stage-add.txt", new))
            fixture.file(root / "stage-add.txt", b"new\n")
        else:
            fixture.file(root / "gone.txt", b"old\n")
        fixture.file(git / "index", git_index(index))
        fixture.file(root / "alpha.txt", b"worktree\n" if dirty else b"old\n")
        fixture.file(root / "new file.txt", b"untracked\n")
        fixture.file(root / "ignored.tmp", b"ignored\n")
        fixture.file(fixture.mkdir(git / "info") / "exclude", b"*.tmp\n")
        if protect:
            fixture.file(root / "prod.env", b"synthetic")
        return root, head

    clean, clean_head = snapshot_fixture("SnapshotClean")
    dirty, dirty_head = snapshot_fixture("SnapshotDirty", dirty=True)
    for root, head, changed, include in (
        (clean, clean_head, False, None),
        (clean, clean_head, False, True),
        (dirty, dirty_head, True, True),
    ):
        named = {} if include is None else {"include_untracked": include}
        reply = call_read_tool(send, next(ids), "git_snapshot", root, **named)
        result = reply.get("result", {}).get("structuredContent")
        require(isinstance(result, dict), f"snapshot missing result: {reply!r}")
        header = [f"# branch.oid {head}", "# branch.head main"]
        status = result["status"].splitlines()
        require(status[:2] == header and (len(status) == (5 if changed else 2)),
                "snapshot status headers or count differed")
        if changed:
            require([line.split(" ")[1] for line in status[2:]] == ["MM", ".D", "A."],
                    f"snapshot classifications differed: {status[2:]!r}")
        require(result["untracked_count"] == 1
                and result["untracked"] == (["new file.txt"] if include else []),
                "snapshot untracked selection differed")
        require(len(result["log"].splitlines()) == 10 and result["log"].startswith(head[:7] + " "),
                "snapshot recent history differed")
        if python_reference is not None:
            from sora_commander_next.git_readonly import git_snapshot as python_snapshot
            expected = python_snapshot(str(root), labels, bool(include))
            require(result == expected, f"snapshot differed from Python: {result!r} != {expected!r}")

    protected, _ = snapshot_fixture("SnapshotProtected", protect=True)
    assert_denied_read(call_read_tool(send, next(ids), "git_snapshot", protected, include_untracked=True))
    assert_denied_read(call_read_tool(send, next(ids), "git_snapshot", clean, include_untracked="true"))
    fixture.file(clean / ".git" / "objects" / "pack" / "fake.pack", b"synthetic marker")
    assert_denied_read(call_read_tool(send, next(ids), "git_snapshot", clean))
    fixture.file(dirty / ".gitattributes", b"*.txt text\n")
    assert_denied_read(call_read_tool(send, next(ids), "git_snapshot", dirty))
    shallow_snapshot, id = snapshot_fixture("SnapshotShallow")
    fixture.file(shallow_snapshot / ".git" / "shallow", (id + "\n").encode())
    assert_denied_read(call_read_tool(send, next(ids), "git_snapshot", shallow_snapshot))

    def content_repo(label, old, new):
        config = b"[core]\nrepositoryformatversion=0\nbare=false\nfilemode=false\nautocrlf=false\n"
        root, git, objects, refs = repo(label, config)
        old_id = object_file(objects, f"blob {len(old)}\0".encode() + old)
        data = b"100644 note.txt\0" + bytes.fromhex(old_id)
        tree_id = object_file(objects, f"tree {len(data)}\0".encode() + data)
        head = object_file(objects, envelope("content\n", tree_id=tree_id))
        fixture.file(refs / "main", (head + "\n").encode())
        index = fixture.file(git / "index", git_index([(b"note.txt", old_id)]))
        fixture.file(root / "note.txt", new)
        if new == old and python_reference is not None:
            from sora_commander_next.git_readonly import fixed_git, safe_env
            git_executable = fixed_git()
            # Prepare the synthetic index up front so the reference Git diff
            # does not refresh and replace it during a read comparison.
            subprocess.run([str(git_executable), "update-index", "--refresh"], cwd=root,
                           env=safe_env(git_executable), check=True, capture_output=True)
            fixture.record(index, directory=False)
        return root, head

    original = "\u5148\u982d\nmiddle\n\u672b\u5c3e\n".encode()
    short, show_head = content_repo("Show", original, b"working copy\n")
    long_blob = b"x" * 65535 + "\u672b\u5c3e\n".encode()
    long, _ = content_repo("ShowPaged", long_blob, b"working copy\n")
    pythons = {}
    if python_reference is not None:
        from sora_commander_next.git_readonly import git_diff as python_diff, git_show as python_show
        pythons = {"git_diff": python_diff, "git_show": python_show}

    def check_content(tool, root, expected_content=None, expected_next=None, **args):
        reply = call_read_tool(send, next(ids), tool, root, **args)
        result = reply.get("result", {}).get("structuredContent")
        require(isinstance(result, dict), f"{tool} returned an error: {reply!r}")
        require(set(result) == {"content", "offset", "next_offset"}
                and result["offset"] == args.get("offset", 0)
                and result["next_offset"] == expected_next, f"{tool} page metadata differed")
        if expected_content is not None:
            require(result["content"] == expected_content, f"{tool} page content differed")
        if tool in pythons:
            expected = pythons[tool](str(root), labels, **args)
            require(result == expected, f"{tool} differed from Python at {args.get('offset', 0)} "
                                         f"(bytes Rust={len(result['content'].encode())}, "
                                         f"Python={len(expected['content'].encode())})")
        return result["content"]

    check_content("git_show", short, original.decode(), rev="HEAD", file="note.txt")
    check_content("git_show", short, original[7:].decode(), rev=show_head, file="note.txt", offset=7)
    check_content("git_show", long, "x" * 65535, 65535, rev="HEAD", file="note.txt")
    check_content("git_show", long, long_blob[65535:].decode(),
                  rev="HEAD", file="note.txt", offset=65535)
    assert_denied_read(call_read_tool(send, next(ids), "git_show", short, rev="HEAD", file="../outside.txt"))
    assert_denied_read(call_read_tool(send, next(ids), "git_show", short, rev="HEAD", file="prod.env"))
    assert_denied_read(call_read_tool(send, next(ids), "git_show", short, rev="HEAD~1", file="note.txt"))

    old, new = b"one\ntwo\n", b"red\ngreen\nblue\n"
    no_change, _ = content_repo("DiffClean", old, old)
    change, _ = content_repo("DiffChanged", old, new)
    check_content("git_diff", no_change, "")
    patch = check_content("git_diff", change)
    require("@@ -1,2 +1,3 @@\n-one\n-two\n+red\n+green\n+blue\n" in patch,
            "git_diff hunk differed")
    check_content("git_diff", change, patch[16:], offset=16)
    check_content("git_diff", change, " note.txt | 5 +++--\n 1 file changed, 3 insertions(+), 2 deletions(-)\n",
                  stat_only=True)
    ambiguous, _ = content_repo("DiffShared", old, b"one\nchanged\n")
    assert_denied_read(call_read_tool(send, next(ids), "git_diff", ambiguous))
    assert_denied_read(call_read_tool(send, next(ids), "git_diff", change, base="main"))
    for tool in ("git_show", "git_diff"):
        args = {"rev": "HEAD", "file": "note.txt"} if tool == "git_show" else {}
        assert_denied_read(call_read_tool(send, next(ids), tool, fixture.outside.parent, **args))




def check_changed_root(send, fixture):
    fixture.replace_root()
    for request_id, tool in enumerate(
            ("read_text_file", "read_text_page", "read_text_lines", "sha256_file", "path_info"), 240):
        assert_denied_read(call_read_tool(send, request_id, tool, fixture.normal))
    assert_denied_read(call_read_tool(send, 245, "path_info", fixture.roots[0]))
    assert_denied_read(call_read_tool(send, 247, "list_folder", fixture.roots[0]))
    reply = call_read_tool(send, 246, "read_text_file", fixture.empty)
    require(reply.get("result", {}).get("structuredContent", {}).get("content") == "",
            "independent root stopped responding after other root changed")


def plain(path, *, directory):
    info = path.lstat()
    require(not (info.st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT)
            and (stat.S_ISDIR(info.st_mode) if directory else stat.S_ISREG(info.st_mode)),
            "unexpected linked or nonordinary test path")
    return info.st_dev, info.st_ino


class ReadFixture:
    data = "一行目\r\nsecond\n".encode()

    def __init__(self, executable):
        self.base = executable.parents[1]  # project target/ from target/debug/exe
        test_target = Path(__file__).resolve(strict=True).parents[1] / "target"
        require(self.base == test_target, "use this project's Cargo target directory")
        plain(self.base, directory=True)
        self.path = self.base / ("scn-rust-read-fixture-" + secrets.token_hex(16))
        self.entries = {}

    def record(self, path, *, directory):
        require(path.is_relative_to(self.path), "fixture path escaped its root")
        self.entries[path] = (directory, plain(path, directory=directory))
        return path

    def mkdir(self, path):
        path.mkdir()
        return self.record(path, directory=True)

    def file(self, path, data):
        with path.open("xb") as writer:
            writer.write(data)
        return self.record(path, directory=False)

    def __enter__(self):
        self.mkdir(self.path)
        try:
            a, b, outside = [self.mkdir(self.path / key) for key in ("ReadA", "ReadB", "ReadA-Sibling")]
            self.roots = (a, b)
            self.normal = self.file(a / "日本語.txt", self.data)
            self.empty = self.file(b / "empty.txt", b"")
            self.max = self.file(a / "max.txt", b"x" * 65536)
            self.outside = self.file(outside / "outside.txt", b"outside the authorized scope")
            self.protected = self.file(a / "prod.env", b"only synthetic data here")
            self.folded_secret = self.file(a / "sample.ſqlite", b"synthetic Unicode-folded name")
            self.invalid = self.file(a / "invalid.txt", b"\xff")
            self.page_utf8 = self.file(a / "page.txt", "A🍎Z".encode())
            self.invalid_tail = self.file(a / "invalid-tail.txt", b"prefix\xff")
            self.page_max = self.file(a / "page-max.txt", b"x" * (4 * 1024 * 1024))
            self.page_over = self.file(a / "page-over.txt", b"x" * (4 * 1024 * 1024 + 1))
            self.lines = self.file(a / "lines.txt", "A\r\nB\rC\n\x0b\x0c\x1c\x1d\x1e\x85🍎\u2028D\u2029E\nF".encode())
            self.line_budget = self.file(a / "line-budget.txt", b"x\n" + b"y" * 16384)
            self.line_over = self.file(a / "line-over.txt", b"y" * 16385)
            nested = self.mkdir(b / "ListNested")
            self.file(nested / "Nested-File.txt", b"synthetic navigation")
            self.mkdir(b / "build")
            self.bulk = self.mkdir(a / "Bulk")
            for index in range(360):
                self.file(self.bulk / (f"entry-{index:03d}-" + "y" * 86 + ".txt"), b"")
            self.search_root = self.mkdir(b / "SearchExamples")
            self.file(self.search_root / "A.rs", ("x" * 90 + "Straße\nΣς\rStraße " + "a" * 180).encode())
            self.file(self.search_root / "B.rs", b"\xff")
            self.file(self.search_root / "C.rs", b"z" * (1024 * 1024 + 1))
            self.file(self.search_root / "D.bin", b"strasse")
            self.file(self.search_root / "prod.env", b"strasse")
            self.search_budget = self.mkdir(b / "SearchBudget")
            megabyte = b"f" * (1024 * 1024)
            for index in range(13):
                self.file(self.search_budget / f"{index:02d}.rs", megabyte)
            self.png = self.file(a / "photo-png.bin", png_bytes())
            self.jpeg = self.file(a / "photo-jpeg.bin", jpeg_bytes())
            self.bad_jpeg = self.file(a / "bad-jpeg.bin", jpeg_bytes()[:-2])
            self.bad_png = self.file(a / "bad-png.bin", png_bytes() + b"trailing")
            self.animated = self.file(a / "animated.bin", png_bytes(animated=True))
            self.big_axis = self.file(a / "big-axis.bin", png_bytes(width=8193))
            self.big_area = self.file(a / "big-area.bin", png_bytes(width=4096, height=4096))
            self.diff_root = self.mkdir(a / "Compare")
            self.git_fixtures = self.mkdir(a / "GitExamples")
            self.directory = self.mkdir(a / "Folder")
            origin = self.file(a / "origin.txt", b"synthetic linked content")
            self.hardlink = a / "hardlink.txt"
            os.link(origin, self.hardlink)
            self.record(self.hardlink, directory=False)
            return self
        except PermissionError:
            raise
        except (OSError, AssertionError):
            self.cleanup()
            raise

    def replace_root(self):
        victim = self.roots[0]
        moved = self.path / "MovedA"
        require(not moved.exists() and plain(victim, directory=True) == self.entries[victim][1],
                "root fixture changed")
        victim.rename(moved)
        self.entries = {
            moved / path.relative_to(victim) if path.is_relative_to(victim) else path: entry
            for path, entry in self.entries.items()
        }
        self.mkdir(victim)
        self.file(self.normal, b"replacement root must not grant access")

    def cleanup(self):
        # Inspect the complete tree and compare its assigned identities before removal.
        pending = [self.path]
        current = {}
        while pending:
            path = pending.pop()
            require(path in self.entries, "unexpected object in test fixture")
            directory, expected_id = self.entries[path]
            require(plain(path, directory=directory) == expected_id, "fixture identity changed")
            current[path] = directory
            if directory:
                pending.extend(path.iterdir())
        require(current.keys() == self.entries.keys(), "fixture set changed")
        for path in sorted(current, key=lambda p: len(p.parts), reverse=True):
            require(plain(path, directory=current[path]) == self.entries[path][1],
                    "fixture identity changed before cleanup")
            if current[path]:
                path.rmdir()
            else:
                path.unlink()

    def __exit__(self, error_type, _error, _trace):
        if error_type is None or not issubclass(error_type, PermissionError):
            self.cleanup()


def junction_identity(path, target):
    info = path.lstat()
    require(info.st_reparse_tag == stat.IO_REPARSE_TAG_MOUNT_POINT and path.is_junction(),
            "synthetic junction type changed")
    require(Path(os.readlink(path).removeprefix("\\\\?\\")) == target,
            "synthetic junction target changed")
    return info.st_dev, info.st_ino


@contextmanager
def test_junction(fixture):
    # Both names are children of this test's uniquely created fixture only.
    parent = fixture.roots[1]
    target = fixture.outside.parent
    link = parent / "Jump"
    for path in (fixture.path, parent, target):
        require(path.is_relative_to(fixture.path)
                and plain(path, directory=True) == fixture.entries[path][1],
                "synthetic junction directories changed")
    try:
        link.lstat()
    except FileNotFoundError:
        pass
    else:
        raise AssertionError("synthetic junction already exists")
    ps = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
    argv = [str(ps), "-NoProfile", "-NonInteractive", "-Command",
            "$ErrorActionPreference='Stop'; "
            "New-Item -ItemType Junction -Path $env:SCN_TEST_JUNCTION "
            "-Target $env:SCN_TEST_JUNCTION_TARGET | Out-Null"]
    env = dict(os.environ, SCN_TEST_JUNCTION=str(link), SCN_TEST_JUNCTION_TARGET=str(target))
    try:
        result = subprocess.run(argv, env=env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=TIMEOUT,
                                creationflags=subprocess.CREATE_NO_WINDOW)
    except subprocess.TimeoutExpired as error:
        raise PermissionError("junction creation timed out; fixture preserved") from error
    if result.returncode:
        message = result.stderr[:768].decode("utf-8", errors="replace").strip()
        # Any partial junction is unknown after a failed creation. Leave evidence.
        raise PermissionError(f"junction creation stopped (exit {result.returncode}): {message}")
    try:
        identity = junction_identity(link, target)
    except (OSError, AssertionError) as error:
        raise PermissionError("created junction could not be verified; fixture preserved") from error
    try:
        yield link
    except PermissionError:
        raise
    finally:
        if not isinstance(sys.exception(), PermissionError):
            for path in (fixture.path, parent, target):
                require(plain(path, directory=True) == fixture.entries[path][1],
                        "synthetic junction directories changed during test")
            require(junction_identity(link, target) == identity, "synthetic junction identity changed")
            link.rmdir()  # Windows removes only this named junction.
            require(plain(target, directory=True) == fixture.entries[target][1],
                    "junction target was not preserved")


def check_invalid_root(executable, invalid):
    with subprocess.Popen([str(executable), "--read-root", str(invalid)],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as child:
        try:
            require(child.wait(timeout=TIMEOUT) != 0, "invalid root was accepted")
            require(child.stdout.read(1) == b"", "invalid root offered a protocol stream")
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=TIMEOUT)


def check_live_effect_startup_rejections(executable, command_root):
    live = "--dev-broker-effects"
    read = "--dev-broker-read"
    scope = ("--command-check-root", str(command_root))
    tunnel = subprocess.run([str(executable), "--tunnel-command"], stdin=subprocess.DEVNULL,
                            capture_output=True, timeout=TIMEOUT)
    require(tunnel.returncode == 1 and not tunnel.stdout
            and tunnel.stderr.strip() == b"Sora Commander Rust: Invalid arguments for --tunnel-command.",
            "tunnel command flag alone did not fail closed")
    screen = subprocess.run([str(executable), "--tunnel-screen"], stdin=subprocess.DEVNULL,
                            capture_output=True, timeout=TIMEOUT)
    require(screen.returncode == 1 and not screen.stdout
            and screen.stderr.strip() == b"Sora Commander Rust: Invalid arguments for --tunnel-screen.",
            "tunnel screen flag alone did not fail closed")
    window_action = subprocess.run([str(executable), "--tunnel-window-action"], stdin=subprocess.DEVNULL,
                                   capture_output=True, timeout=TIMEOUT)
    require(window_action.returncode == 1 and not window_action.stdout
            and window_action.stderr.strip() == b"Sora Commander Rust: Invalid arguments for --tunnel-window-action.",
            "tunnel window-action flag alone did not fail closed")
    for flags in ((live, *scope), (live, read), (live, read, *scope, "--dev-effect-preflight"),
                  (live, read, *scope, live)):
        result = subprocess.run([str(executable), *flags], stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=TIMEOUT)
        require(result.returncode == 1 and not result.stdout, "invalid live effect profile offered MCP")
        require(result.stderr.startswith(b"Sora Commander Rust: Expected --read-root"),
                "live effect profile did not use the invalid-arguments path")


def check_git_remote_startup_rejections(executable, read_root):
    live = "--git-remote-read"
    root = ("--read-root", str(read_root))
    for flags in ((live,), (*root, live, live), (*root, live, "--dev-effect-preflight")):
        result = subprocess.run([str(executable), *flags], stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=TIMEOUT)
        require(result.returncode == 1 and not result.stdout, "invalid Git remote profile offered MCP")
        require(result.stderr.startswith(b"Sora Commander Rust: Expected --read-root")
                and live.encode("ascii") in result.stderr,
                "Git remote profile did not use the invalid-arguments path")


def check_git_local_startup_profiles(executable, read_root):
    live = "--git-local-read"
    root = ("--read-root", str(read_root))
    for flags in ((live,), (*root, live, live), (*root, live, "--dev-effect-preflight")):
        result = subprocess.run([str(executable), *flags], stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=TIMEOUT)
        require(result.returncode == 1 and not result.stdout, "invalid local Git profile offered MCP")
        require(result.stderr.startswith(b"Sora Commander Rust: Expected --read-root")
                and live.encode("ascii") in result.stderr,
                "local Git profile did not use the invalid-arguments path")
    for extra in ((), ("--git-remote-read",)):
        with subprocess.Popen([str(executable), *root, live, *extra], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
            messages = Queue(maxsize=8)
            reader = Thread(target=read_stdout, args=(child.stdout, messages), daemon=True)
            reader.start()

            def send(method, request_id=None, params=None):
                request = {"jsonrpc": "2.0", "method": method}
                if request_id is not None:
                    request["id"] = request_id
                if params is not None:
                    request["params"] = params
                child.stdin.write(json.dumps(request).encode("utf-8") + b"\n")
                child.stdin.flush()
                if request_id is not None:
                    try:
                        reply = messages.get(timeout=TIMEOUT)
                    except Empty:
                        raise AssertionError("timed out waiting for local Git MCP profile") from None
                    if reply is None:
                        code = child.wait(timeout=TIMEOUT)
                        diagnostic = child.stderr.read(512).decode("utf-8", errors="replace").strip()
                        raise AssertionError(f"local Git MCP profile exited {code}: {diagnostic}")
                    require(isinstance(reply, dict) and reply.get("id") == request_id
                            and "result" in reply, "local Git MCP request failed")
                    return reply["result"]

            try:
                send("initialize", "init", {"protocolVersion": VERSION, "capabilities": {},
                     "clientInfo": {"name": "stdio-smoke", "version": "1"}})
                send("notifications/initialized")
                tools = {tool["name"]: tool for tool in send("tools/list", "list")["tools"]}
                require(len(tools) == 30 + bool(extra), "wrong local Git profile tool count")
                require(("git_remote_check" in tools) == bool(extra), "wrong remote Git route")
                for name in ("git_log", "git_show", "git_snapshot", "git_diff"):
                    require("fixed local Git process" in tools[name]["description"],
                            "local Git route was not activated")
                child.stdin.close()
                require(child.wait(timeout=TIMEOUT) == 0, "local Git MCP did not exit cleanly")
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=TIMEOUT)
                reader.join(timeout=TIMEOUT)


def check_wait_task_startup_rejections(executable, command_root):
    wait = "--dev-broker-wait-task"
    effects = "--dev-broker-effects"
    read = "--dev-broker-read"
    scope = ("--command-check-root", str(command_root))
    prerequisites = (read, effects, *scope)
    for flags in ((read, *scope, wait), (*prerequisites, wait, wait),
                  (*prerequisites, wait, "--dev-effect-preflight")):
        result = subprocess.run([str(executable), *flags], stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=TIMEOUT)
        require(result.returncode == 1 and not result.stdout, "invalid wait/task profile offered MCP")
        require(result.stderr.startswith(b"Sora Commander Rust: Expected --read-root"),
                "wait/task profile did not use the invalid-arguments path")


def check_stop_files_and_source_review_startup_rejections(executable, command_root):
    read = "--dev-broker-read"
    effects = "--dev-broker-effects"
    scope = ("--command-check-root", str(command_root))
    for flag in ("--dev-broker-stop", "--dev-broker-files", "--dev-broker-source-review"):
        prerequisites = (read, effects, *scope)
        for flags in ((read, *scope, flag), (*prerequisites, flag, flag),
                      (*prerequisites, flag, "--dev-effect-preflight")):
            result = subprocess.run([str(executable), *flags], stdin=subprocess.DEVNULL,
                                    capture_output=True, timeout=TIMEOUT)
            require(result.returncode == 1 and not result.stdout, "invalid stop/file/source-review profile offered MCP")
            require(result.stderr.startswith(b"Sora Commander Rust: Expected --read-root")
                    and flag.encode("ascii") in result.stderr,
                    "stop/file/source-review profile did not use the invalid-arguments path")


def check_ogf_startup_rejections(executable, command_root):
    ogf = "--dev-broker-ogf"
    wait = "--dev-broker-wait-task"
    read_and_scope = ("--dev-broker-read", "--command-check-root", str(command_root))
    effects = (*read_and_scope, "--dev-broker-effects")
    for flags in ((*read_and_scope, wait, ogf), (*effects, ogf),
                  (*effects, wait, ogf, ogf), (*effects, wait, ogf, "--dev-effect-preflight")):
        result = subprocess.run([str(executable), *flags], stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=TIMEOUT)
        require(result.returncode == 1 and not result.stdout, "invalid OGF profile offered MCP")
        require(result.stderr.startswith(b"Sora Commander Rust: Expected --read-root")
                and ogf.encode("ascii") in result.stderr,
                "OGF profile did not use the invalid-arguments path")


def check_interactive_startup_rejections(executable, command_root):
    flag = "--dev-broker-interactive"
    read_and_scope = ("--dev-broker-read", "--command-check-root", str(command_root))
    effects = (*read_and_scope, "--dev-broker-effects")
    for flags in ((flag,), (*read_and_scope, flag), (*effects, flag, flag),
                  (*effects, flag, "--dev-effect-preflight")):
        result = subprocess.run([str(executable), *flags], stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=TIMEOUT)
        require(result.returncode == 1 and not result.stdout, "invalid interactive profile offered MCP")
        require(result.stderr.startswith(b"Sora Commander Rust: Expected --read-root")
                and flag.encode("ascii") in result.stderr,
                "interactive profile did not use the invalid-arguments path")


def check_disposable_review_startup_rejections(executable, command_root):
    review = "--dev-broker-disposable-review"
    read = "--dev-broker-read"
    effects = "--dev-broker-effects"
    observe = "--dev-broker-edit-observe"
    scope = ("--command-check-root", str(command_root))
    prerequisites = (review, read, effects, observe, *scope)
    for flags in ((review, effects, observe, *scope), (review, read, observe, *scope),
                  (review, read, effects, *scope), (review, read, effects, observe),
                  (*prerequisites, "--dev-effect-preflight"),
                  (*prerequisites, "--dev-disposable-root", str(command_root)),
                  (*prerequisites, review)):
        result = subprocess.run([str(executable), *flags], stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=TIMEOUT)
        require(result.returncode == 1 and not result.stdout, "invalid disposable review profile offered MCP")
        require(result.stderr.startswith(b"Sora Commander Rust: Expected --read-root"),
                "disposable review profile did not use the invalid-arguments path")


def check_local_diagnostics(send, python_reference, raw_presets, preset_file):
    if preset_file is not None:
        # Alter only the synthetic file, after startup and before list_tasks.
        # The running process must still use its validated startup snapshot.
        preset_file.write_bytes(b"not a preset document")
    tasks = json.loads(raw_presets.decode("utf-8-sig"))["tasks"] if raw_presets else []
    wanted = {"list_tasks": {"tasks_configured": bool(tasks), "tasks": tasks},
              "list_sessions": {"sessions": [], "count": 0},
              "previous_sessions": {"sessions": [], "count": 0}}
    if python_reference is not None:
        from types import SimpleNamespace
        from sora_commander_next.host import Host
        from sora_commander_next.jobs import JobManager
        from sora_commander_next.task_presets import parse_task_presets
        presets = parse_task_presets(raw_presets) if raw_presets else []
        wanted["list_tasks"] = {"tasks_configured": bool(presets),
                                "tasks": [preset.public() for preset in presets]}
        reference = SimpleNamespace(jobs=JobManager(), _dev_interactive_jobs=None)
        for tool in ("list_sessions", "previous_sessions", "recovery_overview"):
            wanted[tool] = getattr(Host, tool)(reference)
    else:
        wanted["recovery_overview"] = None
    for i, (tool, expected) in enumerate(wanted.items(), 9100):
        reply = send("tools/call", i, {"name": tool, "arguments": {}})
        observed = reply.get("result", {}).get("structuredContent")
        require(isinstance(observed, dict), f"{tool} returned no structured result")
        if expected is None:
            require(observed["journal"] == "DISABLED" and observed["output_archive"] == "DISABLED"
                    and observed["auto_retry"] is False and observed["sessions"] == [],
                    "incorrect read-only recovery capabilities")
        else:
            require(observed == expected, f"{tool} differed from the local reference profile")


def check_local_observation(send, python_reference):
    request = "1" * 32
    session = "2" * 48
    cases = [
        ("activity", {}, "OK"),
        ("activity", {"mode": "lookup", "id": request}, "UNKNOWN"),
        ("activity", {"mode": "lookup", "id": session}, "UNKNOWN"),
        ("activity", {"mode": "lookup", "id": request, "limit": 2}, "ERROR"),
        ("request_status", {"request_id": request}, "UNKNOWN"),
        ("request_status", {"request_id": "F" * 32}, "ERROR"),
        ("review_status", {"pending_id": request}, "DENY"),
        ("previous_output", {}, "DENY"),
        ("previous_output", {"session_id": session}, "DENY"),
        ("previous_output", {"session_id": request}, "ERROR"),
    ]
    reference = None
    if python_reference is not None:
        from sora_commander_next.host import Host
        reference = Host()
    for i, (tool, args, status) in enumerate(cases, 9300):
        reply = send("tools/call", i, {"name": tool, "arguments": args})
        observed = reply.get("result", {}).get("structuredContent")
        require(isinstance(observed, dict) and observed.get("status") == status,
                f"{tool} observation status differed")
        if reference is not None:
            expected = getattr(reference, tool)(**args)
            require(observed == expected, f"{tool} observation differed from Python")


def check_preset_startup(executable, fixture, python_reference):
    root = fixture.roots[1]
    task = {"name": "synthetic-check", "description": "Synthetic preset only", "cwd": str(root),
            "executable": str(root / "example.exe"), "argv": ["one", "two"],
            "timeout": 0.01, "output_limit": 128}
    other = dict(task, name="other-check", timeout=5)
    data = b"\xef\xbb\xbf" + json.dumps({"tasks": [task, other]}).encode()
    data = data.ljust(65_536, b" ")
    configured = fixture.file(root / "task-presets.json", data)
    smoke(executable, fixture, python_reference, preset_file=configured)

    outside = fixture.file(fixture.outside.parent / "task-presets.json", data)
    oversized = fixture.file(root / "oversized-presets.json", data + b" ")
    for path in (configured, outside, oversized):
        invocation = [str(executable), "--read-root", str(root), "--task-presets", str(path)]
        result = subprocess.run(invocation, input=b"", capture_output=True, timeout=TIMEOUT)
        require(result.returncode != 0 and not result.stdout, "invalid preset startup offered MCP")
        require(str(path).encode() not in result.stderr and b"synthetic-check" not in result.stderr,
                "preset refusal exposed input details")


PREVIEW_TOOLS = {
    "preview_text_edit": {"path", "content", "expected_sha256"},
    "preview_source_create": {"path", "content"},
    "preview_source_patch": {"path", "old_text", "new_text", "expected_sha256"},
}


def check_preview_tools(send, fixture, root, python_reference):
    path = root / "example.txt"
    before = path.read_bytes()
    checksum = hashlib.sha256(before).hexdigest()
    proposed = before.decode().replace("\u65e5\u672c", "\U0001f31f")

    def call(tool, request_id, **args):
        return send("tools/call", request_id, {"name": tool, "arguments": args})

    for request_id, content in ((9400, proposed), (9401, before.decode())):
        args = {"path": str(path), "content": content, "expected_sha256": checksum}
        reply = call("preview_text_edit", request_id, **args)
        result = reply.get("result", {}).get("structuredContent")
        require(isinstance(result, dict) and result["changed"] == (request_id == 9400)
                and result["new_sha256"] == hashlib.sha256(content.encode()).hexdigest(),
                "text replacement preview differed")
        if python_reference is not None:
            from sora_commander_next.file_edits import preview_text_edit
            require(result == preview_text_edit(roots=[str(root)], **args),
                    "text preview differed from Python")

    reply = call("preview_text_edit", 9402, path=str(path), content=proposed, expected_sha256="0" * 64)
    stale = {"status": "ERROR", "error": "STALE_SHA256"}
    require(reply["result"]["structuredContent"] == stale, "stale preview was accepted")
    if python_reference is not None:
        from sora_commander_next.file_edits import StalePreviewError, preview_text_edit
        try:
            preview_text_edit(str(path), [str(root)], proposed, "0" * 64)
        except StalePreviewError:
            pass
        else:
            raise AssertionError("Python accepted the stale synthetic preview")
    for request_id, outside in (
        (9403, fixture.roots[1] / "task-presets.json"),
        (9404, root / "fixture.env"),
    ):
        reply = call("preview_text_edit", request_id, path=str(outside), content=proposed,
                     expected_sha256=hashlib.sha256(outside.read_bytes()).hexdigest())
        require(reply["result"]["structuredContent"] == {"status": "ERROR", "error": "PREVIEW_REJECTED"},
                "preview escaped its explicit scope")

    new_path = root / "new.txt"
    assert_denied_read(call("preview_source_create", 9405, path=str(new_path), content=proposed))
    assert_denied_read(call("preview_source_patch", 9406, path=str(path), old_text="one", new_text="two",
                            expected_sha256=checksum))
    require(not new_path.exists() and path.read_bytes() == before, "preview changed fixture files")


def smoke(executable, fixture=None, python_reference=None, preset_file=None, preview_root=None):
    invocation = [str(executable)]
    if fixture is not None:
        for root in fixture.roots:
            invocation.extend(("--read-root", str(root)))
    if preview_root is not None:
        invocation.extend(("--preview-root", str(preview_root)))
    original_presets = preset_file.read_bytes() if preset_file else None
    if preset_file is not None:
        invocation.extend(("--task-presets", str(preset_file)))
    with subprocess.Popen(invocation, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        messages = Queue(maxsize=8)
        reader = Thread(target=read_stdout, args=(child.stdout, messages), daemon=True)
        reader.start()

        def receive():
            try:
                message = messages.get(timeout=TIMEOUT)
            except Empty:
                raise AssertionError("timed out waiting for MCP stdout") from None
            if message is None and child.stdin and not child.stdin.closed:
                code = child.wait(timeout=TIMEOUT)
                diagnostic = child.stderr.read(512).decode("utf-8", errors="replace").strip()
                raise AssertionError(f"server closed before replying (exit {code}): {diagnostic}")
            if isinstance(message, Exception):
                raise AssertionError("invalid MCP stdout") from message
            return message

        def send(method, request_id=None, params=None):
            message = {"jsonrpc": "2.0", "method": method}
            if request_id is not None:
                message["id"] = request_id
            if params is not None:
                message["params"] = params
            child.stdin.write(json.dumps(message).encode("utf-8") + b"\n")
            child.stdin.flush()
            if request_id is None:
                return None
            reply = receive()
            require(isinstance(reply, dict) and reply.get("jsonrpc") == "2.0"
                    and reply.get("id") == request_id, "invalid response envelope")
            require(("result" in reply) != ("error" in reply),
                    "expected exactly one response outcome")
            return reply

        def call(name, request_id):
            return send("tools/call", request_id, {"name": name, "arguments": {}})

        def diagnostic(name, request_id):
            reply = call(name, request_id)
            require("result" in reply and reply["result"].get("isError") is not True,
                    f"tool {name} failed")
            return reply["result"]["structuredContent"]

        try:
            handshake = send("initialize", "init", {
                "protocolVersion": VERSION, "capabilities": {},
                "clientInfo": {"name": "stdio-smoke", "version": "1"},
            })["result"]
            require(handshake.get("protocolVersion") == VERSION, "unexpected MCP version")
            require("tools" in handshake["capabilities"], "missing tools capability")
            send("notifications/initialized")
            require(send("ping", 1)["result"] == {}, "protocol ping failed")

            tools = send("tools/list", 2)["result"]["tools"]
            expected_tools = {"ping", "status", "tool_catalog", "get_config", "list_tasks",
                              "list_sessions", "previous_sessions", "recovery_overview", "activity",
                              "request_status", "review_status", "previous_output"}
            if fixture is not None:
                expected_tools.update(READ_TOOL_NAMES)
            if preview_root is not None:
                expected_tools.update(PREVIEW_TOOLS)
            require(len(tools) == len(expected_tools) and {t["name"] for t in tools} == expected_tools,
                    "unexpected tool surface")
            for tool in tools:
                require(tool.get("annotations", {}).get("readOnlyHint") is True,
                        f"readOnlyHint missing for {tool['name']}")
                schema = tool["inputSchema"]
                require(schema.get("type") == "object" and set(schema.get("required", ())) == ({"path", "name"} if tool["name"] == "find_files" else {"path", "text"} if tool["name"] == "search_code" else {"paths"} if tool["name"] == "read_many_text_files" else {"before_path", "after_path"} if tool["name"] == "compare_text_files" else {"path", "rev"} if tool["name"] == "git_show" else {"request_id"} if tool["name"] == "request_status" else {"pending_id"} if tool["name"] == "review_status" else {"path"} if tool["name"] in READ_TOOL_NAMES else PREVIEW_TOOLS.get(tool["name"], set())),
                        "unexpected diagnostic input schema")
            require(diagnostic("ping", 3) == {
                "status": "OK", "scaffold": True, "remote_ready": False,
            }, "ping differs from Python")
            status = diagnostic("status", 4)
            require(status.get("implementation") == "rust"
                    and status.get("phase") == ("STDIO_READ_ONLY" if fixture else "STDIO_PROTOTYPE")
                    and status.get("remote_ready") is False, "unexpected prototype status")
            check_diagnostics(tools, diagnostic, status, fixture)
            permissions = status["permissions"]
            require(permissions.keys() == NO_PERMISSIONS.keys()
                    and permissions["broker_read"] is False
                    and all(value is (fixture is not None and name == "file_reads") for name, value in permissions.items()),
                    "status advertises unsupported permissions")

            if preview_root is None:
                check_local_diagnostics(send, python_reference, original_presets, preset_file)
                check_local_observation(send, python_reference)
            else:
                check_preview_tools(send, fixture, preview_root, python_reference)
            execution = ("run_command", "run_task", "create_file", "request_text_edit")
            if preview_root is None:
                execution += tuple(PREVIEW_TOOLS)
            forbidden = execution if fixture else (*READ_TOOL_NAMES, *execution)
            for request_id, name in enumerate(forbidden, 5):
                refused = call(name, request_id)
                require("error" in refused or refused["result"].get("isError") is True,
                        f"unregistered tool succeeded: {name}")
            require(send("ping", 19)["result"] == {}, "server stopped after denying a call")
            if fixture is not None and preset_file is None and preview_root is None:
                check_read_cases(send, fixture)
                check_page_cases(send, fixture)
                check_hash_cases(send, fixture)
                check_lines_cases(send, fixture)
                check_info_cases(send, fixture, python_reference)
                check_directory_cases(send, fixture, python_reference)
                check_search_cases(send, fixture, python_reference)
                check_bulk_chunk_cases(send, fixture, python_reference)
                check_image_cases(send, fixture, python_reference)
                check_diff_cases(send, fixture, python_reference)
                check_git_head_cases(send, fixture)
                check_git_log_cases(send, fixture, python_reference)
                check_changed_root(send, fixture)
            child.stdin.close()
            require(receive() is None, "unexpected stdout after stdin closed")
            require(child.wait(timeout=TIMEOUT) == 0, "server did not exit cleanly")
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=TIMEOUT)
            reader.join(timeout=TIMEOUT)


if __name__ == "__main__":
    if len(sys.argv) not in (2, 3) or (len(sys.argv) == 3 and sys.argv[2] != "--compare-python"):
        raise SystemExit("Usage: python -B tests/stdio_smoke.py path/to/exe [--compare-python]")
    python_reference = None
    if len(sys.argv) == 3:
        from sora_commander_next import file_reads as python_reference
    executable = Path(sys.argv[1]).resolve(strict=True)
    smoke(executable, python_reference=python_reference)
    print("PASS: default MCP diagnostics and advertised catalog fingerprint", flush=True)
    with ReadFixture(executable) as fixture:
        check_git_remote_startup_rejections(executable, fixture.roots[0])
        check_git_local_startup_profiles(executable, fixture.roots[0])
        check_live_effect_startup_rejections(executable, fixture.roots[0])
        check_wait_task_startup_rejections(executable, fixture.roots[0])
        check_ogf_startup_rejections(executable, fixture.roots[0])
        check_interactive_startup_rejections(executable, fixture.roots[0])
        check_stop_files_and_source_review_startup_rejections(executable, fixture.roots[0])
        check_disposable_review_startup_rejections(executable, fixture.roots[0])
        check_invalid_root(executable, fixture.path / "Missing")
        check_invalid_root(executable, fixture.protected)
        with test_junction(fixture) as fixture.junction:
            check_invalid_root(executable, fixture.junction)
            smoke(executable, fixture, python_reference)
        check_preset_startup(executable, fixture, python_reference)
        preview_root = fixture.mkdir(fixture.roots[1] / "Preview")
        fixture.file(preview_root / "example.txt", "one\r\n\u65e5\u672c\r\nlast".encode())
        protected = fixture.file(preview_root / "fixture.env", b"synthetic marker")
        smoke(executable, fixture, python_reference, preview_root=preview_root)
        require(protected.read_bytes() == b"synthetic marker", "protected fixture was modified")
    if python_reference is not None:
        print("PASS: 99 differential replies matched Python, including 3 text edit previews")
    print("PASS: scoped UTF-8 read, byte limits, protected paths, junction, UTF-8 pages/lines, SHA-256, held writer, root replacement, clean shutdown")
