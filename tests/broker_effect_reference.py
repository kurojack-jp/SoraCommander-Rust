"""Generate offline command/stop wire fixtures using the Python adapter and fake Broker."""
import json
import struct
from unittest.mock import patch
from sora_commander_next import broker_host
from sora_commander_next.host import Host
from sora_commander_next.mcp_adapter import build_server

CALL, REQUEST, PENDING, SESSION = "a" * 32, "1" * 32, "2" * 32, "3" * 48


def vectors():
    timeout = {
        "status": "TIMED_OUT", "reason": "CLOSED", "pending_id": PENDING,
        "approval_state": "EXPIRED", "request_id": REQUEST, "stage": "FIRST_GUI",
        "launch_outcome": "NOT_STARTED", "auto_retry": False,
        "required_action": "REPORT_AND_WAIT", "session_id": None,
    }
    cases = [
        ("deny", "run_command_wait", {"status": "DENIED"}, None, None, None),
        ("pending", "run_command_wait", {"status": "PENDING", "pending_id": PENDING}, 0.125, None, None),
        ("close", "run_command_wait", timeout, None, None, None),
        ("expire", "run_command_wait", dict(timeout, reason="EXPIRED"), None, None, None),
        ("different-request", "run_command_wait", {"status": "RUNNING", "request_id": "4" * 32}, None, None, None),
        ("bad-timeout", "run_command_wait", dict(timeout, launch_outcome="UNKNOWN"), None, None, None),
        ("unavailable", "run_command_wait", {}, None, "before-send", None),
        ("unconfirmed", "run_command_wait", {}, None, "unconfirmed", None),
        ("stop-still-running", "stop_process_wait", {"status": "RUNNING", "session_id": SESSION,
             "stop_request_status": "STOPPING"}, 0.0, None, None),
        ("stop-exited", "stop_process_wait", {"status": "EXITED", "session_id": SESSION, "exit_code": 1,
             "stop_request_status": "OK"}, None, None, None),
        ("stop-lost", "stop_process_wait", {}, 90.0, "unconfirmed", None),
        ("stop-mismatched-exchange", "stop_process_wait", {"status": "EXITED", "session_id": SESSION},
             None, None, "b" * 32),
    ]
    for name, action, result, wait, fault, wrong_call in cases:
        packets = []
        reply = broker_host.encode_frame(dict(v=1, action=action, call_id=wrong_call or CALL, result=result))

        class FixtureTransport:
            def request(self, raw):
                packets.append(raw)
                broker_host.decode_frame(raw)
                if fault == "before-send":
                    raise broker_host.BrokerUnavailable("synthetic")
                if fault == "unconfirmed":
                    raise EOFError("synthetic")
                return reply

        client = broker_host.BrokerHost(FixtureTransport())
        # The MCP adapter is the authority for default and optional fields.
        # Both effect methods are replaced before invoking a registered tool.
        host = Host()
        host.run_command_wait = client.run_command_wait
        host.stop_process_wait = client.stop_process_wait
        callbacks = {tool.name: tool.fn for tool in build_server(host)._tool_manager.list_tools()}
        args = {} if wait is None else {"wait_seconds": wait}
        if action == "run_command_wait":
            args.update(executable=r"D:\Synthetic\sample.exe", argv=["--synthetic", "\u65e5\u672c"],
                        cwd=r"D:\Synthetic", request_id=REQUEST)
        else:
            args["session_id"] = SESSION
        with patch.object(broker_host, "token_hex", return_value=CALL):
            observed = callbacks[action](**args)
        assert len(packets) == 1

        def frame(raw):
            return (struct.pack("<I", len(raw)) + raw).hex()

        yield {"case": name, "action": action, "request": frame(packets[0]),
               "reply": frame(reply) if fault is None else None, "expected": observed,
               "wait_seconds": 50.0 if wait is None else wait, "fault": fault}


if __name__ == "__main__":
    print(json.dumps(list(vectors()), indent=2, ensure_ascii=True, sort_keys=True))
