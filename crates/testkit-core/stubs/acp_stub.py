#!/usr/bin/env python3
"""Scripted ACP (Agent Client Protocol) JSON-RPC 2.0 stub binary for tests."""

from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import time


def atomic_write(path: str, content: str) -> None:
    tmp = f"{path}.{os.getpid()}.tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        fh.write(content)
    os.replace(tmp, path)


def log_rpc(entry: dict) -> None:
    path = os.environ.get("ACP_STUB_RPC_LOG_FILE")
    if not path:
        return
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(entry) + "\n")


def send_json(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def setup_signals_and_side_effects() -> None:
    if os.environ.get("ACP_STUB_HANG"):
        signal.signal(signal.SIGINT, signal.SIG_IGN)
    elif os.environ.get("ACP_STUB_LINGER"):
        signal.signal(signal.SIGINT, lambda *_: sys.exit(0))

    if env_file := os.environ.get("ACP_STUB_ENV_FILE"):
        lines = "".join(f"{k}={v}\n" for k, v in os.environ.items())
        atomic_write(env_file, lines)

    if args_file := os.environ.get("ACP_STUB_ARGS_FILE"):
        atomic_write(args_file, "".join(f"{a}\n" for a in sys.argv[1:]))

    if len(sys.argv) > 1 and sys.argv[1] == "--version":
        if delay := os.environ.get("ACP_STUB_VERSION_DELAY"):
            time.sleep(float(delay))
        print("acp-stub 1.0.0")
        sys.exit(0)

    if stderr_file := os.environ.get("ACP_STUB_STDERR_FILE"):
        with open(stderr_file, "r", encoding="utf-8") as fh:
            sys.stderr.write(fh.read())
            sys.stderr.flush()


def spawn_child_process_knobs() -> None:
    if child_pid_file := os.environ.get("ACP_STUB_CHILD_PID_FILE"):
        proc = subprocess.Popen(
            ["tail", "-f", "/dev/null"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        with open(child_pid_file, "w", encoding="utf-8") as fh:
            fh.write(str(proc.pid))

    if group_fifo := os.environ.get("ACP_STUB_GROUP_CHILD"):
        ready = f"{group_fifo}.ready"
        os.mkfifo(ready)
        subprocess.Popen(
            [
                "python3",
                "-c",
                "import os, sys, time; os.setpgrp(); "
                "open(sys.argv[1], 'w').write(str(os.getpid())); "
                "open(sys.argv[2], 'w').close(); "
                "time.sleep(600)",
                group_fifo,
                ready,
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        with open(ready, "r", encoding="utf-8") as fh:
            fh.read()
        os.unlink(ready)

    if orphan_fifo := os.environ.get("ACP_STUB_ORPHAN_CHILD"):
        ready = f"{orphan_fifo}.ready"
        os.mkfifo(ready)
        subprocess.Popen(
            [
                "sh",
                "-c",
                'python3 -c "import os, sys, time; os.setpgrp(); '
                'f = open(sys.argv[1], \\"w\\"); f.write(str(os.getpid())); f.close(); '
                'open(sys.argv[2], \\"w\\").close(); time.sleep(600)" "$0" "$1" '
                "< /dev/null > /dev/null 2>&1 &",
                orphan_fifo,
                ready,
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        with open(ready, "r", encoding="utf-8") as fh:
            fh.read()
        os.unlink(ready)


def load_turns() -> list[dict]:
    if script_file := os.environ.get("ACP_STUB_SCRIPT_FILE"):
        with open(script_file, "r", encoding="utf-8") as fh:
            data = json.load(fh)
        if isinstance(data, list):
            return data
        return data.get("turns", [data])
    lines_file = os.environ.get("ACP_STUB_LINES_FILE")
    if lines_file and os.path.exists(lines_file):
        with open(lines_file, "r", encoding="utf-8") as fh:
            raw_lines = [ln.strip() for ln in fh if ln.strip()]
        updates = []
        outcome = {"type": "completed", "summary": "ok"}
        model = None
        for ln in raw_lines:
            item = json.loads(ln)
            kind = item.get("kind")
            if kind == "meta":
                model = item.get("model")
            elif kind == "update":
                updates.append(item["update"])
            elif kind == "outcome":
                outcome = item
        return [{"model": model, "updates": updates, "outcome": outcome}]
    return [{"updates": [], "outcome": {"type": "completed", "summary": "ok"}}]


def default_caps(version: int) -> dict:
    if raw := os.environ.get("ACP_STUB_CAPABILITIES_JSON"):
        return json.loads(raw)
    if version == 1:
        return {
            "loadSession": True,
            "sessionCapabilities": {"resume": {}},
            "mcpCapabilities": {"http": True},
        }
    return {
        "loadSession": True,
        "session": {"resume": True},
        "permissions": True,
        "mcp": {"http": True},
    }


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


def main() -> None:
    setup_signals_and_side_effects()
    mode = os.environ.get("ACP_STUB_PROTOCOL_MODE", "v2")
    resume_mode = os.environ.get("ACP_STUB_RESUME_MODE", "resume")
    session_id = os.environ.get("ACP_STUB_SESSION_ID", "acp-contract-session")
    turns = load_turns()
    turn_idx = 0
    negotiated_version = 2
    session_cwd = os.getcwd()
    mcp_auth = ""
    rev_id = 1000

    while True:
        msg = read_msg()
        if msg is None:
            break
        method = msg.get("method")
        req_id = msg.get("id")
        params = msg.get("params") or {}

        if method == "initialize":
            req_ver = params.get("protocolVersion")
            if mode == "bad_version":
                send_json({"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": 99}})
            elif mode == "v1_reject_v2" and req_ver == 2:
                send_json({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": -32022,
                        "message": "Unsupported protocol version",
                        "data": {"requested": 2, "supported": [1]},
                    },
                })
            elif mode in ("v1_reject_v2", "v1_direct"):
                negotiated_version = 1
                send_json({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": 1,
                        "agentInfo": {"name": "acp-stub", "version": "1.0.0"},
                        "agentCapabilities": default_caps(1),
                    },
                })
            else:
                negotiated_version = 2
                send_json({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": 2,
                        "agentInfo": {"name": "acp-stub", "version": "1.0.0"},
                        "capabilities": default_caps(2),
                    },
                })

        elif method == "session/new":
            if cwd := params.get("cwd"):
                session_cwd = cwd
            for srv in params.get("mcpServers") or []:
                for hdr in srv.get("headers") or []:
                    if hdr.get("name", "").lower() == "authorization":
                        mcp_auth = hdr.get("value", "")
            if token_file := os.environ.get("ACP_STUB_TOKEN_FILE"):
                raw_tok = mcp_auth[7:] if mcp_auth.startswith("Bearer ") else mcp_auth
                atomic_write(token_file, raw_tok)
            res = {"sessionId": session_id}
            model = os.environ.get("ACP_STUB_MODEL") or (turns[0].get("model") if turns else None)
            if model:
                res["model"] = model
            send_json({"jsonrpc": "2.0", "id": req_id, "result": res})

        elif method == "session/load":
            if resume_mode == "unsupported":
                send_json({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32601, "message": "Method not found"},
                })
                continue
            if hist := os.environ.get("ACP_STUB_HISTORY_UPDATES_JSON"):
                for upd in json.loads(hist):
                    send_json({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {"sessionId": params.get("sessionId", session_id), "update": upd},
                    })
            send_json({"jsonrpc": "2.0", "id": req_id, "result": {}})

        elif method == "session/resume":
            if resume_mode in ("load_only", "unsupported"):
                send_json({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32601, "message": "Method not found"},
                })
            else:
                send_json({"jsonrpc": "2.0", "id": req_id, "result": {}})

        elif method == "session/prompt":
            if exit_code := os.environ.get("ACP_STUB_EXIT"):
                sys.exit(int(exit_code))
            if turn_idx == 0:
                spawn_child_process_knobs()
            # Reload lines file on multi-turn contract runs if rewritten per turn.
            if os.environ.get("ACP_STUB_LINES_FILE") and not os.environ.get("ACP_STUB_SCRIPT_FILE"):
                turn = load_turns()[0]
            else:
                turn = turns[turn_idx] if turn_idx < len(turns) else {"updates": [], "outcome": {"type": "completed", "summary": "ok"}}
            turn_idx += 1

            # Execute any scripted client reverse RPC requests first or interleaved.
            for creq in turn.get("client_requests", []):
                rev_id += 1
                cid = rev_id
                rendered = json.loads(json.dumps(creq).replace("{CWD}", session_cwd))
                send_json({
                    "jsonrpc": "2.0",
                    "id": cid,
                    "method": rendered["method"],
                    "params": rendered.get("params", {}),
                })
                while True:
                    reply = read_msg()
                    if reply is None:
                        return
                    if reply.get("id") == cid:
                        log_rpc({"direction": "reverse_rpc_reply", "method": creq["method"], "reply": reply})
                        break
                    if reply.get("method") == "session/cancel":
                        send_json({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
                        break

            for upd in turn.get("updates", []):
                send_json({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {"sessionId": session_id, "update": upd},
                })

            if os.environ.get("ACP_STUB_HANG"):
                while True:
                    time.sleep(1)
            if os.environ.get("ACP_STUB_LINGER"):
                while True:
                    time.sleep(1)

            if turn.get("wait_for_cancel"):
                while True:
                    nxt = read_msg()
                    if nxt is None:
                        return
                    if nxt.get("method") == "session/cancel":
                        if negotiated_version == 2 and not os.environ.get("ACP_STUB_V2_SYNC_STOP_REASON"):
                            send_json({"jsonrpc": "2.0", "id": req_id, "result": {"messageId": f"msg-{turn_idx}"}})
                            send_json({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {"sessionId": session_id, "update": {"sessionUpdate": "state_update", "stopReason": "cancelled"}},
                            })
                        else:
                            send_json({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
                        break
                continue

            if stderr_msg := turn.get("stderr"):
                sys.stderr.write(stderr_msg.replace("{MCP_AUTH}", mcp_auth) + "\n")
                sys.stderr.flush()

            outcome = turn.get("outcome", {"type": "completed", "summary": "ok"})
            otype = outcome.get("type")
            omsg = outcome.get("message", "failed").replace("{MCP_AUTH}", mcp_auth)
            if otype == "crash":
                sys.exit(int(outcome.get("code", 1)))
            elif otype == "rpc_error":
                send_json({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": outcome.get("code", -32000), "message": omsg},
                })
            elif negotiated_version == 2 and not os.environ.get("ACP_STUB_V2_SYNC_STOP_REASON"):
                send_json({"jsonrpc": "2.0", "id": req_id, "result": {"messageId": f"msg-{turn_idx}"}})
                if otype == "failed":
                    send_json({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {"sessionUpdate": "state_update", "state": "failed", "error": omsg},
                        },
                    })
                else:
                    send_json({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {"sessionUpdate": "state_update", "state": "idle", "summary": outcome.get("summary", "")},
                        },
                    })
            else:
                if otype == "failed":
                    send_json({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {"stopReason": "refusal", "summary": omsg},
                    })
                else:
                    send_json({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {"stopReason": "end_turn", "summary": outcome.get("summary", "")},
                    })

        elif req_id is not None:
            send_json({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32601, "message": f"Unknown method {method}"},
            })


if __name__ == "__main__":
    main()
