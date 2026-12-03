#!/usr/bin/env python3
"""Scripted Claude Code bidirectional stream-json control stub binary for tests."""

from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import threading
import time


def atomic_write(path: str, content: str) -> None:
    tmp = f"{path}.{os.getpid()}.tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        fh.write(content)
    os.replace(tmp, path)


def log_rpc(entry: dict) -> None:
    path = os.environ.get("CLAUDE_STUB_RPC_LOG_FILE")
    if not path:
        return
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(entry) + "\n")


def record_stdin_line(raw_line: str) -> None:
    path = os.environ.get("CLAUDE_STUB_STDIN_FILE")
    if not path:
        return
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(raw_line)
        if not raw_line.endswith("\n"):
            fh.write("\n")


def send_json(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def setup_signals_and_side_effects() -> None:
    if os.environ.get("CLAUDE_STUB_HANG"):
        signal.signal(signal.SIGINT, signal.SIG_IGN)
    elif os.environ.get("CLAUDE_STUB_LINGER"):
        signal.signal(signal.SIGINT, lambda *_: sys.exit(0))

    if env_file := os.environ.get("CLAUDE_STUB_ENV_FILE"):
        lines = "".join(f"{k}={v}\n" for k, v in os.environ.items())
        atomic_write(env_file, lines)

    if args_file := os.environ.get("CLAUDE_STUB_ARGS_FILE"):
        atomic_write(args_file, "".join(f"{a}\n" for a in sys.argv[1:]))

    if len(sys.argv) > 1 and sys.argv[1] == "--version":
        if delay := os.environ.get("CLAUDE_STUB_VERSION_DELAY"):
            time.sleep(float(delay))
        print("2.1.334 (Claude Code)")
        sys.exit(0)

    if stderr_file := os.environ.get("CLAUDE_STUB_STDERR_FILE"):
        with open(stderr_file, "r", encoding="utf-8") as fh:
            sys.stderr.write(fh.read())
            sys.stderr.flush()


def spawn_child_process_knobs() -> list[threading.Thread]:
    ready_threads: list[threading.Thread] = []
    if child_pid_file := os.environ.get("CLAUDE_STUB_CHILD_PID_FILE"):
        proc = subprocess.Popen(
            ["tail", "-f", "/dev/null"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        def write_pid(path: str, pid: int) -> None:
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(str(pid))

        threading.Thread(
            target=write_pid, args=(child_pid_file, proc.pid), daemon=True
        ).start()

    def wait_ready(ready_path: str) -> None:
        with open(ready_path, "r", encoding="utf-8") as fh:
            fh.read()
        os.unlink(ready_path)

    if group_fifo := os.environ.get("CLAUDE_STUB_GROUP_CHILD"):
        ready = f"{group_fifo}.ready"
        os.mkfifo(ready)
        subprocess.Popen(
            [
                "python3",
                "-c",
                "import os, sys, time; os.setpgrp(); "
                "f = open(sys.argv[1], 'w'); f.write(str(os.getpid())); f.close(); "
                "open(sys.argv[2], 'w').close(); "
                "time.sleep(600)",
                group_fifo,
                ready,
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        # Keep the stub alive through stdin EOF until the child reaches the rendezvous, without blocking RPC.
        t = threading.Thread(target=wait_ready, args=(ready,), daemon=False)
        t.start()
        ready_threads.append(t)

    if orphan_fifo := os.environ.get("CLAUDE_STUB_ORPHAN_CHILD"):
        ready = f"{orphan_fifo}.ready"
        os.mkfifo(ready)
        subprocess.Popen(
            [
                "sh",
                "-c",
                'python3 -c "import os, sys, time; os.setpgrp(); '
                'f = open(sys.argv[1], \\"w\\"); f.write(str(os.getpid())); f.close(); '
                'open(sys.argv[2], \\"w\\").close(); '
                'time.sleep(600)" "$0" "$1" '
                "< /dev/null > /dev/null 2>&1 &",
                orphan_fifo,
                ready,
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        t = threading.Thread(target=wait_ready, args=(ready,), daemon=False)
        t.start()
        ready_threads.append(t)

    return ready_threads


def read_msg() -> dict | None:
    while True:
        line = sys.stdin.readline()
        if not line:
            return None
        stripped = line.strip()
        if not stripped:
            continue
        record_stdin_line(stripped)
        msg = json.loads(stripped)
        log_rpc({"direction": "c2s", "msg": msg})
        return msg


def substitute_vars(obj: object, session_cwd: str, session_id: str) -> object:
    rendered = json.dumps(obj)
    rendered = rendered.replace("{CWD}", session_cwd).replace(
        "{SESSION_ID}", session_id
    )
    return json.loads(rendered)


def load_script_turns() -> list[dict]:
    script_file = os.environ.get("CLAUDE_STUB_SCRIPT_FILE")
    if not script_file:
        return []
    with open(script_file, "r", encoding="utf-8") as fh:
        data = json.load(fh)
    if isinstance(data, list):
        return data
    return data.get("turns", [data])


def handle_host_control_request(msg: dict, session_id: str) -> bool:
    """Handles a host->CLI control_request; returns True if the process should exit."""
    req_id = msg.get("request_id", "")
    req = msg.get("request") or {}
    subtype = req.get("subtype", "")
    if subtype == "initialize":
        send_json(
            {
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": {
                        "claude_code_version": "2.1.334",
                        "current_permission_mode": "default",
                        "sandbox_enabled": True,
                        "session_state": "idle",
                        "commands": [],
                        "models": [],
                        "session_id": session_id,
                    },
                },
            }
        )
        if os.environ.get("CLAUDE_STUB_EMIT_INIT_ON_INITIALIZE"):
            send_json(
                {
                    "type": "system",
                    "subtype": "init",
                    "session_id": session_id,
                }
            )
        return False
    if subtype == "set_permission_mode":
        send_json(
            {
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": {"mode": req.get("mode", "default")},
                },
            }
        )
        return False
    if subtype == "interrupt":
        send_json(
            {
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": {"still_queued": [], "cancelled": []},
                },
            }
        )
        return False
    if subtype == "end_session":
        send_json(
            {
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": {},
                },
            }
        )
        return True
    send_json(
        {
            "type": "control_response",
            "response": {
                "subtype": "error",
                "request_id": req_id,
                "error": f"Unsupported control request subtype: {subtype}",
                "error_code": "unsupported_request",
            },
        }
    )
    return False


def line_is_result(raw_line: bytes) -> bool:
    try:
        parsed = json.loads(raw_line.decode("utf-8"))
        return isinstance(parsed, dict) and parsed.get("type") == "result"
    except Exception:
        return False


def run_lines_turn(session_id: str) -> bool:
    """Runs one turn from CLAUDE_STUB_LINES_FILE / .claude-stub-lines.jsonl.
    Returns True if the stub should remain open for follow-up turns.
    """
    lines_file = os.environ.get("CLAUDE_STUB_LINES_FILE")
    if not lines_file and os.path.exists(".claude-stub-lines.jsonl"):
        lines_file = ".claude-stub-lines.jsonl"

    saw_result = False
    if lines_file and os.path.exists(lines_file):
        with open(lines_file, "rb") as fh:
            raw_lines = [ln.rstrip(b"\r\n") for ln in fh.read().splitlines() if ln.strip()]
        for ln in raw_lines:
            sys.stdout.buffer.write(ln + b"\n")
            if line_is_result(ln):
                saw_result = True
        sys.stdout.buffer.flush()
    elif not (os.environ.get("CLAUDE_STUB_HANG") or os.environ.get("CLAUDE_STUB_LINGER")):
        send_json(
            {
                "type": "system",
                "subtype": "init",
                "session_id": session_id,
            }
        )
        send_json({"type": "result", "is_error": False, "result": "done"})
        saw_result = True

    if said_file := os.environ.get("CLAUDE_STUB_SAID_FILE"):
        atomic_write(said_file, "")

    if os.environ.get("CLAUDE_STUB_HANG") or os.environ.get("CLAUDE_STUB_LINGER"):
        while True:
            time.sleep(1)

    return saw_result


def run_script_turn(
    turn: dict,
    turn_num: int,
    session_cwd: str,
    session_id: str,
    rev_counter: list[int],
) -> bool:
    """Runs one scripted turn; returns True to continue loop, False to exit."""
    emit_init = turn.get("emit_init", turn_num == 1)
    if emit_init:
        init_frame: dict = {
            "type": "system",
            "subtype": "init",
            "session_id": session_id,
        }
        if model := (os.environ.get("CLAUDE_STUB_MODEL") or turn.get("model")):
            init_frame["model"] = model
        send_json(init_frame)

    for line in turn.get("pre_lines", []):
        send_json(substitute_vars(line, session_cwd, session_id))

    interrupted = False
    for creq in turn.get("control_requests", []):
        rev_counter[0] += 1
        rid = creq.get("request_id") or f"srv-{rev_counter[0]}"
        rendered_req = substitute_vars(creq["request"], session_cwd, session_id)
        send_json(
            {
                "type": "control_request",
                "request_id": rid,
                "request": rendered_req,
            }
        )
        if creq.get("send_cancel_immediately"):
            send_json({"type": "control_cancel_request", "request_id": rid})
            continue
        while True:
            reply = read_msg()
            if reply is None:
                return False
            rtype = reply.get("type")
            if rtype == "control_response":
                resp = reply.get("response") or {}
                if resp.get("request_id") == rid:
                    log_rpc(
                        {
                            "direction": "reverse_rpc_reply",
                            "subtype": creq["request"].get("subtype"),
                            "reply": reply,
                        }
                    )
                    break
            elif rtype == "control_request":
                req_sub = (reply.get("request") or {}).get("subtype")
                should_exit = handle_host_control_request(reply, session_id)
                if should_exit:
                    return False
                if req_sub == "interrupt":
                    interrupted = True
                    break

    if interrupted:
        send_json(
            {"type": "result", "is_error": True, "result": "turn interrupted"}
        )
        return True

    saw_result = False
    for line in turn.get("lines", []):
        rendered = substitute_vars(line, session_cwd, session_id)
        if isinstance(rendered, dict) and rendered.get("type") == "result":
            saw_result = True
        send_json(rendered)

    if said_file := os.environ.get("CLAUDE_STUB_SAID_FILE"):
        atomic_write(said_file, "")

    if turn.get("wait_for_cancel"):
        while True:
            nxt = read_msg()
            if nxt is None:
                return False
            if nxt.get("type") == "control_request":
                req_sub = (nxt.get("request") or {}).get("subtype")
                should_exit = handle_host_control_request(nxt, session_id)
                if should_exit:
                    return False
                if req_sub == "interrupt":
                    send_json(
                        {
                            "type": "result",
                            "is_error": True,
                            "result": "turn interrupted",
                        }
                    )
                    return True

    if stderr_msg := turn.get("stderr"):
        sys.stderr.write(stderr_msg + "\n")
        sys.stderr.flush()

    outcome = turn.get("outcome")
    if outcome:
        otype = outcome.get("type")
        if otype == "crash":
            sys.exit(int(outcome.get("code", 1)))
        elif otype == "linger":
            while True:
                time.sleep(1)
        elif otype == "failed" and not saw_result:
            send_json(
                {
                    "type": "result",
                    "is_error": True,
                    "result": outcome.get("message", "failed"),
                }
            )
            saw_result = True
        elif otype == "completed" and not saw_result:
            send_json(
                {
                    "type": "result",
                    "is_error": False,
                    "result": outcome.get("summary", "ok"),
                }
            )
            saw_result = True
    elif not saw_result and not (
        os.environ.get("CLAUDE_STUB_HANG") or os.environ.get("CLAUDE_STUB_LINGER")
    ):
        send_json({"type": "result", "is_error": False, "result": "ok"})
        saw_result = True

    if os.environ.get("CLAUDE_STUB_HANG") or os.environ.get("CLAUDE_STUB_LINGER"):
        while True:
            time.sleep(1)

    return saw_result


def main() -> None:
    setup_signals_and_side_effects()
    ready_threads = spawn_child_process_knobs()

    session_id = os.environ.get("CLAUDE_STUB_SESSION_ID", "claude-contract-session")
    if "--resume" in sys.argv[1:]:
        idx = sys.argv[1:].index("--resume") + 1
        if idx < len(sys.argv) - 1:
            session_id = sys.argv[idx + 1]

    script_turns = load_script_turns()
    use_script = bool(os.environ.get("CLAUDE_STUB_SCRIPT_FILE"))
    turn_idx = 0
    session_cwd = os.getcwd()
    rev_counter = [1000]

    while True:
        msg = read_msg()
        if msg is None:
            break
        mtype = msg.get("type")
        if mtype == "control_request":
            if handle_host_control_request(msg, session_id):
                break
        elif mtype == "user":
            if exit_code := os.environ.get("CLAUDE_STUB_EXIT"):
                sys.exit(int(exit_code))
            # Wait for spawned process-knob children to rendezvous before ending or reporting the turn.
            for t in ready_threads:
                t.join()
            ready_threads.clear()
            if use_script:
                turn = (
                    script_turns[turn_idx]
                    if turn_idx < len(script_turns)
                    else {"lines": [], "outcome": {"type": "completed", "summary": "ok"}}
                )
                turn_idx += 1
                keep_alive = run_script_turn(
                    turn, turn_idx, session_cwd, session_id, rev_counter
                )
                if not keep_alive:
                    break
            else:
                turn_idx += 1
                if not run_lines_turn(session_id):
                    break


if __name__ == "__main__":
    main()
