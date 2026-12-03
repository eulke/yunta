#!/usr/bin/env python3
"""Scripted Codex App Server JSON-RPC stub binary for tests."""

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
    path = os.environ.get("CODEX_STUB_RPC_LOG_FILE")
    if not path:
        return
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(entry) + "\n")


def send_json(obj: dict) -> None:
    # Real `codex app-server` omits `"jsonrpc": "2.0"` on stdout frames.
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def setup_signals_and_side_effects() -> None:
    if os.environ.get("CODEX_STUB_HANG"):
        signal.signal(signal.SIGINT, signal.SIG_IGN)
    elif os.environ.get("CODEX_STUB_LINGER"):
        signal.signal(signal.SIGINT, lambda *_: sys.exit(0))

    if env_file := os.environ.get("CODEX_STUB_ENV_FILE"):
        lines = "".join(f"{k}={v}\n" for k, v in os.environ.items())
        atomic_write(env_file, lines)

    if args_file := os.environ.get("CODEX_STUB_ARGS_FILE"):
        atomic_write(args_file, "".join(f"{a}\n" for a in sys.argv[1:]))

    if len(sys.argv) > 1 and sys.argv[1] == "--version":
        if delay := os.environ.get("CODEX_STUB_VERSION_DELAY"):
            time.sleep(float(delay))
        print("codex-cli 0.173.0")
        sys.exit(0)

    if "app-server" in sys.argv[1:]:
        for bad in ("--ignore-user-config", "--ignore-rules"):
            if bad in sys.argv[1:]:
                sys.stderr.write(f"error: unexpected argument '{bad}' found\n")
                sys.stderr.flush()
                sys.exit(2)

    if stderr_file := os.environ.get("CODEX_STUB_STDERR_FILE"):
        with open(stderr_file, "r", encoding="utf-8") as fh:
            sys.stderr.write(fh.read())
            sys.stderr.flush()


def spawn_child_process_knobs() -> list[threading.Thread]:
    ready_threads: list[threading.Thread] = []
    if child_pid_file := os.environ.get("CODEX_STUB_CHILD_PID_FILE"):
        proc = subprocess.Popen(
            ["tail", "-f", "/dev/null"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        def write_pid(path: str, pid: int) -> None:
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(str(pid))

        threading.Thread(target=write_pid, args=(child_pid_file, proc.pid), daemon=True).start()

    def wait_ready(ready_path: str) -> None:
        with open(ready_path, "r", encoding="utf-8") as fh:
            fh.read()
        os.unlink(ready_path)

    if group_fifo := os.environ.get("CODEX_STUB_GROUP_CHILD"):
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

    if orphan_fifo := os.environ.get("CODEX_STUB_ORPHAN_CHILD"):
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


def load_lines_turn(path: str) -> dict:
    with open(path, "r", encoding="utf-8") as fh:
        raw_lines = [ln.strip() for ln in fh if ln.strip()]
    notifications = []
    client_requests = []
    outcome = None
    model = None
    saw_turn_completed = False
    for ln in raw_lines:
        item = json.loads(ln)
        kind = item.get("kind")
        if kind == "meta":
            model = item.get("model")
        elif kind == "client_request":
            client_requests.append(item)
        elif kind == "notification":
            notif = item["notification"]
            if notif.get("method") == "turn/completed":
                saw_turn_completed = True
            notifications.append(notif)
        elif kind == "outcome":
            outcome = item
        elif "method" in item:
            if item.get("method") == "turn/completed":
                saw_turn_completed = True
            notifications.append(item)
    if outcome is None and not saw_turn_completed:
        if os.environ.get("CODEX_STUB_HANG") or os.environ.get("CODEX_STUB_LINGER"):
            outcome = {"type": "linger"}
        else:
            outcome = {"type": "completed"}
    return {
        "model": model,
        "client_requests": client_requests,
        "notifications": notifications,
        "outcome": outcome,
        "saw_turn_completed": saw_turn_completed,
    }


def load_turns() -> list[dict]:
    if script_file := os.environ.get("CODEX_STUB_SCRIPT_FILE"):
        with open(script_file, "r", encoding="utf-8") as fh:
            data = json.load(fh)
        if isinstance(data, list):
            return data
        return data.get("turns", [data])
    lines_file = os.environ.get("CODEX_STUB_LINES_FILE") or ".codex-stub-lines.jsonl"
    if lines_file and os.path.exists(lines_file):
        return [load_lines_turn(lines_file)]
    if os.environ.get("CODEX_STUB_HANG") or os.environ.get("CODEX_STUB_LINGER"):
        return [{"notifications": [], "outcome": {"type": "linger"}}]
    return [{"notifications": [], "outcome": {"type": "completed"}}]


def read_msg() -> dict | None:
    while True:
        line = sys.stdin.readline()
        if not line:
            return None
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        log_rpc({"direction": "c2s", "msg": msg})
        return msg


def substitute_vars(obj: object, session_cwd: str, thread_id: str, turn_id: str) -> object:
    rendered = json.dumps(obj)
    rendered = (
        rendered.replace("{CWD}", session_cwd)
        .replace("{THREAD_ID}", thread_id)
        .replace("{TURN_ID}", turn_id)
    )
    return json.loads(rendered)


def capture_mcp_token(params: dict) -> str:
    cfg = params.get("config") or {}
    mcp = (cfg.get("mcp_servers") or {}).get("yunta-run") or {}
    env_var = mcp.get("bearer_token_env_var")
    token = os.environ.get(env_var, "") if env_var else ""
    if token_file := os.environ.get("CODEX_STUB_TOKEN_FILE"):
        atomic_write(token_file, token)
    return token


def main() -> None:
    setup_signals_and_side_effects()
    ready_threads = spawn_child_process_knobs()

    thread_id = os.environ.get("CODEX_STUB_THREAD_ID", "codex-contract-thread")
    turns = load_turns()
    turn_idx = 0
    session_cwd = os.getcwd()
    mcp_token = ""
    rev_id = 1000

    while True:
        msg = read_msg()
        if msg is None:
            break
        method = msg.get("method")
        req_id = msg.get("id")
        params = msg.get("params") or {}

        if method == "initialize":
            codex_home = os.environ.get("CODEX_HOME") or os.path.expanduser("~/.codex")
            send_json({
                "id": req_id,
                "result": {
                    "codexHome": codex_home,
                    "platformFamily": "unix",
                    "platformOs": "macos",
                    "userAgent": "codex-cli/0.173.0",
                },
            })

        elif method == "initialized":
            continue

        elif method == "skills/extraRoots/set":
            if os.environ.get("CODEX_STUB_UNSUPPORTED_EXTRA_ROOTS"):
                send_json({
                    "id": req_id,
                    "error": {"code": -32601, "message": "Method not found"},
                })
            else:
                send_json({"id": req_id, "result": {}})

        elif method in ("thread/start", "thread/resume"):
            if cwd := params.get("cwd"):
                session_cwd = cwd
            if method == "thread/resume" and (tid := params.get("threadId")):
                thread_id = tid
            tok = capture_mcp_token(params)
            if tok:
                mcp_token = tok
            model = os.environ.get("CODEX_STUB_MODEL") or (
                turns[0].get("model") if turns else None
            )
            res = {
                "thread": {"id": thread_id},
                "model": model or "gpt-5-codex",
                "modelProvider": "openai",
                "cwd": session_cwd,
                "approvalPolicy": params.get("approvalPolicy", "untrusted"),
                "approvalsReviewer": "user",
                "sandbox": {"type": "workspaceWrite"},
            }
            if model is None and not os.environ.get("CODEX_STUB_DEFAULT_MODEL"):
                # Keep explicit model absent unless requested or scripted, matching contract tests.
                res = {
                    "thread": {"id": thread_id},
                    "modelProvider": "openai",
                    "cwd": session_cwd,
                    "approvalPolicy": params.get("approvalPolicy", "untrusted"),
                    "approvalsReviewer": "user",
                    "sandbox": {"type": "workspaceWrite"},
                }
            send_json({"id": req_id, "result": res})

        elif method == "turn/start":
            if exit_code := os.environ.get("CODEX_STUB_EXIT"):
                sys.exit(int(exit_code))
            if os.environ.get("CODEX_STUB_LINES_FILE") and not os.environ.get(
                "CODEX_STUB_SCRIPT_FILE"
            ):
                turn = load_lines_turn(os.environ["CODEX_STUB_LINES_FILE"])
            elif os.path.exists(".codex-stub-lines.jsonl") and not os.environ.get(
                "CODEX_STUB_SCRIPT_FILE"
            ):
                turn = load_lines_turn(".codex-stub-lines.jsonl")
            else:
                turn = (
                    turns[turn_idx]
                    if turn_idx < len(turns)
                    else {"notifications": [], "outcome": {"type": "completed"}}
                )
            turn_idx += 1
            turn_id = turn.get("turn_id") or f"turn-{turn_idx}"

            outcome = turn.get("outcome")
            if outcome is None and not turn.get("saw_turn_completed") and not turn.get("wait_for_cancel"):
                if os.environ.get("CODEX_STUB_HANG") or os.environ.get("CODEX_STUB_LINGER"):
                    outcome = {"type": "linger"}
                else:
                    outcome = {"type": "completed"}
            if outcome and outcome.get("type") == "rpc_error":
                omsg = outcome.get("message", "failed").replace(
                    "{MCP_AUTH}", f"Bearer {mcp_token}" if mcp_token else ""
                ).replace("{MCP_TOKEN}", mcp_token)
                send_json({
                    "id": req_id,
                    "error": {"code": outcome.get("code", -32000), "message": omsg},
                })
                continue

            send_json({
                "id": req_id,
                "result": {
                    "turn": {
                        "id": turn_id,
                        "items": [],
                        "status": "inProgress",
                    }
                },
            })
            send_json({
                "method": "turn/started",
                "params": {
                    "threadId": thread_id,
                    "turn": {
                        "id": turn_id,
                        "items": [],
                        "status": "inProgress",
                    },
                },
            })

            # Wait for spawned process-knob children to rendezvous before ending or reporting the turn.
            for t in ready_threads:
                t.join()
            ready_threads.clear()

            interrupted = False

            def run_client_request(creq: dict) -> bool:
                nonlocal rev_id
                rev_id += 1
                cid = creq.get("id") or rev_id
                creq_rendered = substitute_vars(creq, session_cwd, thread_id, turn_id)
                send_json({
                    "id": cid,
                    "method": creq_rendered["method"],
                    "params": creq_rendered.get("params", {}),
                })
                while True:
                    reply = read_msg()
                    if reply is None:
                        sys.exit(0)
                    if reply.get("id") == cid:
                        log_rpc({
                            "direction": "reverse_rpc_reply",
                            "method": creq["method"],
                            "reply": reply,
                        })
                        return False
                    if reply.get("method") == "turn/interrupt":
                        if reply.get("id") is not None:
                            send_json({"id": reply["id"], "result": {}})
                        return True

            if pre_notes := turn.get("pre_notifications"):
                for item in pre_notes:
                    send_json(substitute_vars(item, session_cwd, thread_id, turn_id))
                for creq in turn.get("client_requests", []):
                    if run_client_request(creq):
                        interrupted = True
                        break
                if not interrupted:
                    for item in turn.get("notifications", []):
                        send_json(substitute_vars(item, session_cwd, thread_id, turn_id))
            else:
                for idx, item in enumerate(turn.get("notifications", [])):
                    rendered = substitute_vars(item, session_cwd, thread_id, turn_id)
                    send_json(rendered)
                    if idx == 0:
                        for creq in turn.get("client_requests", []):
                            if run_client_request(creq):
                                interrupted = True
                                break
                    if interrupted:
                        break
                if not turn.get("notifications") and turn.get("client_requests") and not interrupted:
                    for creq in turn.get("client_requests", []):
                        if run_client_request(creq):
                            interrupted = True
                            break

            if said_file := os.environ.get("CODEX_STUB_SAID_FILE"):
                atomic_write(said_file, "")

            if interrupted:
                send_json({
                    "method": "turn/completed",
                    "params": {
                        "threadId": thread_id,
                        "turn": {"id": turn_id, "items": [], "status": "interrupted"},
                    },
                })
                continue

            if turn.get("wait_for_cancel"):
                while True:
                    nxt = read_msg()
                    if nxt is None:
                        return
                    if nxt.get("method") == "turn/interrupt":
                        if nxt.get("id") is not None:
                            send_json({"id": nxt["id"], "result": {}})
                        send_json({
                            "method": "turn/completed",
                            "params": {
                                "threadId": thread_id,
                                "turn": {"id": turn_id, "items": [], "status": "interrupted"},
                            },
                        })
                        break
                continue

            if stderr_msg := turn.get("stderr"):
                rendered_err = (
                    stderr_msg.replace("{MCP_AUTH}", f"Bearer {mcp_token}" if mcp_token else "")
                    .replace("{MCP_TOKEN}", mcp_token)
                )
                sys.stderr.write(rendered_err + "\n")
                sys.stderr.flush()

            if outcome:
                otype = outcome.get("type")
                if otype == "crash":
                    sys.exit(int(outcome.get("code", 1)))
                elif otype == "linger":
                    while True:
                        time.sleep(1)
                elif otype == "failed":
                    omsg = (
                        outcome.get("message", "failed")
                        .replace("{MCP_AUTH}", f"Bearer {mcp_token}" if mcp_token else "")
                        .replace("{MCP_TOKEN}", mcp_token)
                    )
                    err_obj = {"message": omsg}
                    if info := outcome.get("codexErrorInfo"):
                        err_obj["codexErrorInfo"] = info
                    send_json({
                        "method": "turn/completed",
                        "params": {
                            "threadId": thread_id,
                            "turn": {
                                "id": turn_id,
                                "items": [],
                                "status": "failed",
                                "error": err_obj,
                            },
                        },
                    })
                elif otype == "completed" and not turn.get("saw_turn_completed"):
                    send_json({
                        "method": "turn/completed",
                        "params": {
                            "threadId": thread_id,
                            "turn": {"id": turn_id, "items": [], "status": "completed"},
                        },
                    })

            if os.environ.get("CODEX_STUB_HANG") or os.environ.get("CODEX_STUB_LINGER"):
                while True:
                    time.sleep(1)

        elif method == "turn/interrupt":
            if req_id is not None:
                send_json({"id": req_id, "result": {}})

        elif req_id is not None:
            send_json({
                "id": req_id,
                "error": {"code": -32601, "message": f"Unknown method {method}"},
            })


if __name__ == "__main__":
    main()
