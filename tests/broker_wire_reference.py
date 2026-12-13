"""Write deterministic vectors from the Python Broker client, using memory only."""
import json
import struct
from unittest.mock import patch

from sora_commander_next import broker_host

CALL = "a" * 32
ORIGINAL = "1" * 32


def vectors():
    timeout = {
        "status": "TIMED_OUT", "pending_id": ORIGINAL, "stage": "FIRST_GUI",
        "reason": "CLOSED", "approval_state": "EXPIRED", "launch_outcome": "NOT_STARTED",
        "auto_retry": False, "required_action": "REPORT_AND_WAIT", "session_id": None,
    }
    cases = [
        ("unknown", "request_status", {"status": "UNKNOWN", "request_id": ORIGINAL}, {}),
        ("unicode", "request_status", {"status": "ERROR", "label": "\u65e5\U0001f512\x7f\n"}, {}),
        ("no-answer", "review_status", timeout, {}),
        ("mismatched-call", "request_status", {"status": "UNKNOWN"}, {"call_id": "b" * 32}),
        ("mismatched-action", "request_status", {"status": "UNKNOWN"}, {"action": "review_status"}),
        ("version", "request_status", {"status": "UNKNOWN"}, {"v": 2}),
        ("mismatched-request", "request_status", {"status": "UNKNOWN", "request_id": "2" * 32}, {}),
        ("mismatched-pending", "review_status", dict(timeout, pending_id="2" * 32), {}),
        ("invalid-timeout", "review_status", dict(timeout, auto_retry=True), {}),
        ("forbidden-status", "request_status", {"status": "COMMITTED_WRITE"}, {}),
    ]
    session = "3" * 48
    for name, action, result, override, original, arguments in [
        *((name, action, result, override, ORIGINAL, {}) for name, action, result, override in cases),
        ("output-page", "read_process_output", {"status": "RUNNING", "session_id": session,
                    "stdout": "\u65e5\u672c", "stderr": "", "next_offset": 64}, {}, session, {"offset": 58}),
        ("output-session-mismatch", "read_process_output", {"status": "RUNNING", "session_id": "4" * 48},
            {"call_id": "b" * 32}, session, {"offset": 0}),
        ("wait-process", "await_process_output", {"status": "RUNNING", "session_id": session},
            {}, session, {"wait_seconds": 90.0}),
        ("wait-command", "await_command_result", {"status": "PENDING", "pending_id": ORIGINAL},
            {}, ORIGINAL, {"wait_seconds": 0.0}),
        ("fractional-wait", "await_process_output", {"status": "RUNNING", "session_id": session,
            "elapsed_seconds": 0.125}, {}, session, {"wait_seconds": 0.125}),
        ("tiny-fractional-wait", "await_command_result", {"status": "PENDING", "pending_id": ORIGINAL},
            {}, ORIGINAL, {"wait_seconds": 1e-7}),
        ("negative-zero-wait", "await_command_result", {"status": "PENDING", "pending_id": ORIGINAL},
            {}, ORIGINAL, {"wait_seconds": -0.0}),
    ]:
        result_envelope = dict(v=1, action=action, call_id=CALL, result=result)
        result_envelope.update(override)
        reply = broker_host.encode_frame(result_envelope)
        sent = []

        class MemoryTransport:
            def request(self, raw):
                sent.append(raw)
                broker_host.decode_frame(raw)
                return reply

        with patch.object(broker_host, "token_hex", return_value=CALL):
            observed = getattr(broker_host.BrokerHost(MemoryTransport()), action)(original, **arguments)
        assert len(sent) == 1

        def framed(raw):
            return (struct.pack("<I", len(raw)) + raw).hex()

        yield {"case": name, "action": action, "request": framed(sent[0]), "reply": framed(reply),
               "expected": observed, **({"original": original, **arguments} if arguments else {})}


if __name__ == "__main__":
    print(json.dumps(list(vectors()), indent=2, ensure_ascii=True, sort_keys=True))
