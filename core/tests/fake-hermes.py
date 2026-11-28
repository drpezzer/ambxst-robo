#!/usr/bin/env python3
"""A stand-in for `hermes acp` (hermes_chat.rs tests): JSON-RPC 2.0 over stdio,
one message per line, with the shapes Hermes's acp_adapter sends (camelCase,
as the agent-client-protocol SDK serializes them). It reads what to do in the
prompt from `script` in its working folder and writes every line it received
to `received` there.

Script lines: `text X` (agent_message_chunk), `tool` (tool_call + completed
update), `permission` (a dangerous-command request_permission, waits for the
answer), `refuse-load` (session/load fails), `wait` (until session/cancel),
`fail MSG` (the prompt fails), `end` (the turn ends)."""
import json, sys

script = open("script").read().split("\n")
log = open("received", "w")


def out(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    log.write(line)
    log.flush()
    return json.loads(line)


def update(sid, upd):
    out({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": upd}})


MODELS = {"currentModelId": "anthropic/claude-sonnet-5-5",
          "availableModels": [{"modelId": "anthropic/claude-sonnet-5-5", "name": "Claude Sonnet 5.5"},
                              {"modelId": "openrouter/x", "name": "X"}]}
sid = None
while True:
    msg = read()
    method, mid, params = msg.get("method"), msg.get("id"), msg.get("params") or {}
    if method == "initialize":
        out({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}, "authMethods": []}})
    elif method == "session/new":
        sid = "new-1"
        out({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": sid, "models": MODELS}})
    elif method == "session/load":
        if "refuse-load" in script:
            out({"jsonrpc": "2.0", "id": mid, "error": {"code": -32603, "message": "Internal error", "data": {"details": "not_found"}}})
            continue
        sid = params["sessionId"]
        update(sid, {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "REPLAY q"}})
        update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "REPLAY a"}})
        out({"jsonrpc": "2.0", "id": mid, "result": {"models": MODELS}})
    elif method == "session/set_model":
        out({"jsonrpc": "2.0", "id": mid, "result": {}})
    elif method == "session/prompt":
        done = False
        for step in script:
            if step.startswith("text "):
                update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": step[5:]}})
            elif step == "tool":
                update(sid, {"sessionUpdate": "tool_call", "toolCallId": "tc-1", "title": "terminal: ls", "kind": "execute",
                             "status": "pending", "rawInput": {"command": "ls"}})
                update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "tc-1", "status": "completed", "rawOutput": "a\nb"})
            elif step == "permission":
                out({"jsonrpc": "2.0", "id": 0, "method": "session/request_permission", "params": {
                    "sessionId": sid,
                    "toolCall": {"toolCallId": "perm-check-1", "title": "delete: rm -rf build", "kind": "execute", "status": "pending",
                                 "content": [{"type": "content", "content": {"type": "text", "text": "delete\n$ rm -rf build"}}],
                                 "rawInput": {"command": "rm -rf build", "description": "delete"}},
                    "options": [{"optionId": "allow_once", "kind": "allow_once", "name": "Allow once"},
                                {"optionId": "allow_session", "kind": "allow_always", "name": "Allow for session"},
                                {"optionId": "deny", "kind": "reject_once", "name": "Deny"}]}})
                answer = read()
                assert answer.get("id") == 0, answer
            elif step == "wait":
                while True:
                    m = read()
                    if m.get("method") == "session/cancel":
                        break
                out({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "cancelled"}})
                done = True
                break
            elif step.startswith("fail "):
                out({"jsonrpc": "2.0", "id": mid, "error": {"code": -32603, "message": step[5:]}})
                done = True
                break
            elif step == "end":
                out({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
                done = True
                break
        if not done:
            out({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
    elif mid is not None:
        out({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "Method not found"}})
