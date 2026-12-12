#!/usr/bin/env python3
"""Isolated end-to-end smoke for ox's local NDJSON RPC socket.

Usage (from the worktree root):

    python3 scripts/smoke-local-rpc.py <sessionID>
    python3 scripts/smoke-local-rpc.py --case=cancel <sessionID>
    python3 scripts/smoke-local-rpc.py --case=permission-form <sessionID>
    python3 scripts/smoke-local-rpc.py --case=generate <sessionID>

The script creates a fresh HOME under ~/.ox/tmp, its own DB, a random HTTP
port, and an in-process mock OpenAI-compatible LLM. It never touches the
production 14090 port, ~/.ox/ox.db, or ~/.ox/run/ox.sock.
"""

from __future__ import annotations

import http.server
import json
import os
import random
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BIN = ROOT / "target" / "debug" / "opencode-rs"
CASES = {"chain", "cancel", "permission-form", "generate"}


def fail(message: str) -> "NoReturn":
    raise SystemExit(f"FAIL: {message}")


def debug(message: str) -> None:
    if os.environ.get("SMOKE_DEBUG"):
        print(f"[smoke] {message}", flush=True)


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return int(probe.getsockname()[1])


def chunk(content: str = "", tool: tuple[str, str, str] | None = None, reason: str | None = None) -> str:
    delta: dict[str, object] = {}
    if content:
        delta["content"] = content
    if tool is not None:
        call_id, name, arguments = tool
        delta["tool_calls"] = [
            {
                "index": 0,
                "id": call_id,
                "type": "function",
                "function": {"name": name, "arguments": arguments},
            }
        ]
    finish = reason
    if tool is not None:
        finish = "tool_calls"
    elif reason is None:
        finish = "stop"
    choice = {"index": 0, "delta": delta, "finish_reason": finish}
    body = {
        "id": "chatcmpl-smoke",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": "mock",
        "choices": [choice],
    }
    return "data: " + json.dumps(body, separators=(",", ":")) + "\n\n"


def stream(chunks: list[str], usage: bool = True) -> bytes:
    text = "".join(chunks)
    if usage:
        text += (
            'data: {"id":"chatcmpl-smoke","object":"chat.completion.chunk",'
            '"created":0,"model":"mock","choices":[],"usage":'
            '{"prompt_tokens":10,"completion_tokens":3,"total_tokens":13}}\n\n'
        )
    text += "data: [DONE]\n\n"
    return text.encode()


class MockLLM(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args: object) -> None:
        return

    def reply(self, body: bytes, content_type: str) -> None:
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:
        if self.path.startswith("/v1/models"):
            self.reply(b'{"data":[{"id":"mock","owned_by":"mock"}]}', "application/json")
        else:
            self.send_error(404)

    def do_POST(self) -> None:
        if not self.path.startswith("/v1/chat/completions"):
            self.send_error(404)
            return
        length = int(self.headers.get("Content-Length", "0"))
        self.rfile.read(length)
        scenario = self.server.scenario  # type: ignore[attr-defined]
        call = self.server.call_count  # type: ignore[attr-defined]
        self.server.call_count += 1  # type: ignore[attr-defined]
        if scenario == "cancel":
            # Every call is slow enough for cancel/interrupt to land mid-turn.
            time.sleep(1.2)
            chunks = [chunk("Still working.")]
        elif scenario == "permission-form":
            if call == 0:
                chunks = [
                    chunk(
                        tool=(
                            "call_permission",
                            "read",
                            json.dumps(
                                {"path": self.server.env_path}, separators=(",", ":")
                            ),
                        )
                    )
                ]
            elif call == 1:
                chunks = [
                    chunk(
                        tool=(
                            "call_form",
                            "question",
                            json.dumps(
                                {
                                    "questions": [
                                        {
                                            "question": "Pick one.",
                                            "header": "Choice",
                                            "options": [
                                                {"label": "API"},
                                                {"label": "CLI"},
                                            ],
                                        }
                                    ]
                                },
                                separators=(",", ":"),
                            ),
                        )
                    )
                ]
            else:
                chunks = [chunk("Done after both gates.")]
        else:
            chunks = [chunk("Done.")]
        self.reply(stream(chunks), "text/event-stream")


class RpcClient:
    def __init__(self, socket_path: Path):
        self.socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.socket.settimeout(30.0)
        self.socket.connect(str(socket_path))
        self.buffer = bytearray()
        self.next_id = 1
        self.events: list[dict] = []

    def close(self) -> None:
        self.socket.close()

    def send(self, frame: dict) -> None:
        self.socket.sendall((json.dumps(frame, separators=(",", ":")) + "\n").encode())

    def recv(self) -> dict:
        while b"\n" not in self.buffer:
            data = self.socket.recv(65536)
            if not data:
                raise SystemExit("FAIL: RPC socket closed")
            self.buffer.extend(data)
        line, _, rest = bytes(self.buffer).partition(b"\n")
        self.buffer = bytearray(rest)
        return json.loads(line)

    def call(self, method: str, params: dict | None = None) -> dict:
        request_id = f"r{self.next_id}"
        self.next_id += 1
        frame = {"jsonrpc": "2.0", "id": request_id, "method": method}
        if params is not None:
            frame["params"] = params
        self.send(frame)
        while True:
            message = self.recv()
            if message.get("method"):
                self.events.append(message)
                continue
            if message.get("id") != request_id:
                fail(f"unexpected RPC reply: {message}")
            if "error" in message:
                raise RpcFailure(message["error"])
            return message.get("result") or {}

    def notify(self, method: str, params: dict | None = None) -> None:
        frame = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            frame["params"] = params
        self.send(frame)

    def wait_event(self, kind: str, timeout: float = 20.0) -> dict:
        deadline = time.monotonic() + timeout
        while True:
            for message in self.events:
                event = message.get("params", {}).get("event") or {}
                if event.get("type") == kind:
                    self.events.remove(message)
                    return message["params"]
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                seen = [
                    (m.get("params", {}).get("event") or {}).get("type")
                    for m in self.events
                    if m.get("method") == "event.emit"
                ]
                tools = [
                    m["params"]["event"]["data"]
                    for m in self.events
                    if (m.get("params", {}).get("event") or {}).get("type")
                    == "session.tool.called"
                ]
                fail(f"timed out waiting for {kind}; saw {seen}; tools={tools}")
            self.socket.settimeout(min(1.0, remaining))
            try:
                self.events.append(self.recv())
            except socket.timeout:
                pass
            finally:
                self.socket.settimeout(30.0)

    def drain(self, seconds: float) -> None:
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            self.socket.settimeout(min(0.2, deadline - time.monotonic()))
            try:
                self.events.append(self.recv())
            except socket.timeout:
                pass
        self.socket.settimeout(30.0)


class RpcFailure(Exception):
    pass


def config_text(llm_port: int, work: Path, db: Path, ask_shell: bool) -> str:
    rules = '[permissions]\ndefault = "allow"\n'
    if ask_shell:
        rules += (
            '\n[[permissions.rules]]\n'
            'action = "*"\n'
            'resource = "*"\n'
            'effect = "ask"\n'
        )
    return f"""listen = "127.0.0.1:0"
db_path = "{db}"
default_model = "mock"
event_heartbeat_ms = 60000

[providers.mock]
base_url = "http://127.0.0.1:{llm_port}"

[models.mock]
candidates = [{{ provider = "mock", model = "mock" }}]

[magic_context]
enabled = false
dreamer_enabled = false

{rules}"""


def start_server(bin_path: Path, home: Path, listen_port: int, db: Path) -> subprocess.Popen:
    binary = str(bin_path)
    env = os.environ.copy()
    env.update(
        {
            "HOME": str(home),
            "OX_LISTEN": f"127.0.0.1:{listen_port}",
            "OX_DB_PATH": str(db),
            "RUST_LOG": "warn",
        }
    )
    process = subprocess.Popen(
        [binary, "serve"],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        start_new_session=True,
    )
    return process


def wait_for(path: Path, process: subprocess.Popen, seconds: float = 15.0) -> None:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if path.exists():
            return
        if process.poll() is not None:
            output = process.stdout.read() if process.stdout else ""
            fail(f"ox server exited early: {output}")
        time.sleep(0.05)
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    process.wait(timeout=5)
    output = process.stdout.read() if process.stdout else ""
    fail(f"timed out waiting for {path}; server output: {output[-2000:]}")


def messages_via_http(port: int, session_id: str) -> int:
    with urllib.request.urlopen(
        f"http://127.0.0.1:{port}/api/session/{session_id}/message", timeout=5
    ) as response:
        body = json.loads(response.read())
    data = body.get("data", body)
    return len(data) if isinstance(data, list) else -1


def check_hello(hello: dict, expected_directory: str) -> None:
    if hello.get("protocol") != "ox-local-rpc" or hello.get("version") != 1:
        fail(f"hello protocol/version mismatch: {hello}")
    if not hello.get("server", {}).get("version"):
        fail(f"hello has no server version: {hello}")
    capabilities = hello.get("capabilities") or {}
    methods = capabilities.get("methods")
    required = {
        "hello",
        "session.create",
        "session.submit",
        "event.subscribe",
        "permission.reply",
        "form.reply",
    }
    if not isinstance(methods, list) or not required.issubset(methods):
        fail(f"hello capabilities.methods incomplete: {methods}")
    if capabilities.get("event.resume") is not True:
        fail(f"hello did not declare event.resume: {capabilities}")
    if capabilities.get("request.cancel") != "notification":
        fail(f"hello did not declare request.cancel: {capabilities}")
    location = hello.get("location") or {}
    if location.get("directory") != expected_directory:
        fail(f"hello echoed {location.get('directory')!r}, expected {expected_directory!r}")
    if not location.get("canonical") or not location.get("projectID"):
        fail(f"hello location lacks canonical/projectID: {location}")


def wait_shutdown(process: subprocess.Popen, seconds: float = 5.0) -> None:
    try:
        process.wait(timeout=seconds)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGTERM)
        process.wait(timeout=seconds)


def main() -> int:
    debug("main: start")
    case = "chain"
    session_id = None
    for argument in sys.argv[1:]:
        if argument.startswith("--case="):
            case = argument.removeprefix("--case=")
        elif session_id is None:
            session_id = argument
        else:
            fail(f"unexpected argument {argument}")
    if case not in CASES:
        fail(f"unknown case {case!r}")
    if not session_id:
        fail("usage: smoke-local-rpc.py [--case=<case>] <sessionID>")

    binary = Path(os.environ.get("OX_BIN", str(DEFAULT_BIN)))
    if not binary.is_file():
        fail(f"binary not found: {binary} (build with cargo build -p ox, or set OX_BIN)")

    temp_root = Path.home() / ".ox" / "tmp"
    temp_root.mkdir(parents=True, exist_ok=True)
    home = temp_root / f"local-rpc-smoke-{os.getpid()}-{random.randrange(1 << 30):x}"
    work = home / "work"
    work.mkdir(parents=True)
    ox_config = home / ".ox"
    ox_config.mkdir(parents=True)
    db = ox_config / "ox.db"
    llm_port = free_port()
    listen_port = free_port()

    llm = http.server.ThreadingHTTPServer(("127.0.0.1", llm_port), MockLLM)
    llm.scenario = case  # type: ignore[attr-defined]
    llm.call_count = 0  # type: ignore[attr-defined]
    llm.env_path = str(work / ".env")  # type: ignore[attr-defined]
    llm_thread = threading.Thread(target=llm.serve_forever, daemon=True)
    llm_thread.start()

    server = None
    client = None
    try:
        (ox_config / "ox.toml").write_text(
            config_text(llm_port, work, db, ask_shell=case == "permission-form"),
            encoding="utf-8",
        )
        debug((ox_config / "ox.toml").read_text(encoding="utf-8"))
        server = start_server(binary, home, listen_port, db)
        debug(f"main: server started pid={server.pid}")
        socket_path = ox_config / "run" / "ox-rpc.sock"
        wait_for(socket_path, server)
        debug("main: rpc socket ready")
        client = RpcClient(socket_path)
        directory = str(work.resolve())
        hello = client.call(
            "hello",
            {
                "protocol": "ox-local-rpc",
                "version": 1,
                "client": {"name": "smoke-local-rpc", "version": "1"},
                "location": {"directory": directory},
            },
        )
        check_hello(hello, directory)
        debug("main: hello done")

        create_params: dict[str, object] = {"id": session_id, "title": "local rpc smoke"}
        if case == "permission-form":
            # Session rules are the last precedence layer, so they override the
            # apex agent's static allow-all rule without touching config.
            create_params["permissions"] = [
                {"action": "*", "resource": "*", "effect": "ask"}
            ]
        created = client.call("session.create", create_params)
        if created.get("id") != session_id:
            fail(f"session.create returned {created}")
        debug("main: session.create done")

        subscription = client.call(
            "event.subscribe",
            {
                "session": session_id,
            },
        )
        if not subscription.get("subscriptionID"):
            fail(f"event.subscribe returned {subscription}")
        if subscription.get("replayed") != 0:
            fail(f"event.subscribe without a cursor must replay 0 events: {subscription}")
        if not isinstance(subscription.get("latestSeq"), int) or subscription["latestSeq"] < 0:
            fail(f"event.subscribe has no usable latestSeq: {subscription}")
        debug("main: event.subscribe done")

        if case == "chain":
            client.call(
                "session.submit", {"sessionID": session_id, "id": "msg-1", "text": "Say done."}
            )
            client.wait_event("session.inbox.delivered")
            client.wait_event("session.step.ended")
            succeeded = client.wait_event("session.execution.succeeded")
            if succeeded.get("stopReason") != "end_turn":
                fail(f"missing stopReason on success: {succeeded}")

        elif case == "cancel":
            request = {
                "jsonrpc": "2.0",
                "id": "cancel-target",
                "method": "session.generate",
                "params": {"sessionID": session_id, "prompt": "Long turn."},
            }
            client.send(request)
            # request.cancel is a notification: it must never get a reply.
            client.notify("request.cancel", {"id": "cancel-target", "reason": "smoke"})
            client.drain(1.5)
            for message in client.events:
                if message.get("id") == "cancel-target":
                    fail(f"request.cancel produced a reply: {message}")

            client.call(
                "session.submit", {"sessionID": session_id, "id": "msg-interrupt", "text": "Again."}
            )
            # The interrupt lands while the slow LLM call is still in flight.
            client.call("session.interrupt", {"sessionID": session_id})
            interrupted = client.wait_event("session.execution.interrupted")
            if interrupted.get("stopReason") != "cancelled":
                fail(f"missing stopReason on interrupt: {interrupted}")

        elif case == "permission-form":
            (work / ".env").write_text("SMOKE=1\n", encoding="utf-8")
            debug("permission-form: submitting prompt")
            client.call(
                "session.submit", {"sessionID": session_id, "id": "msg-gates", "text": "Ask away."}
            )
            debug("permission-form: waiting for permission.asked")
            asked = client.wait_event("permission.asked")["event"]["data"]
            permission_id = asked.get("id") or asked.get("request", {}).get("id")
            if not permission_id:
                fail(f"permission.asked has no id: {asked}")
            debug(f"permission-form: replying to permission {permission_id}")
            client.call(
                "permission.reply",
                {
                    "sessionID": session_id,
                    "requestID": permission_id,
                    "decision": "once",
                },
            )
            try:
                client.call(
                    "permission.reply",
                    {
                        "sessionID": session_id,
                        "requestID": permission_id,
                        "decision": "once",
                    },
                )
            except RpcFailure as error:
                if error.args[0].get("code") not in (-32002, -32003):
                    fail(f"repeat permission.reply gave unexpected error: {error}")
            else:
                fail("repeat permission.reply succeeded")

            debug("permission-form: waiting for form.created")
            form = client.wait_event("form.created")["event"]["data"]
            form_id = (form.get("form") or {}).get("id")
            if not form_id:
                fail(f"form.asked has no id: {form}")
            debug(f"permission-form: replying to form {form_id}")
            client.call(
                "form.reply",
                {"sessionID": session_id, "formID": form_id, "answer": {"q0": "API"}},
            )
            try:
                client.call(
                    "form.reply",
                    {"sessionID": session_id, "formID": form_id, "answer": {"q0": "API"}},
                )
            except RpcFailure as error:
                if error.args[0].get("code") not in (-32002, -32003):
                    fail(f"repeat form.reply gave unexpected error: {error}")
            else:
                fail("repeat form.reply succeeded")
            debug("permission-form: waiting for success")
            client.wait_event("session.execution.succeeded")

        else:  # generate
            before = messages_via_http(listen_port, session_id)
            generated = client.call(
                "session.generate",
                {"sessionID": session_id, "prompt": "Answer briefly."},
            )
            for field in ("text", "tokens", "cost"):
                if field not in generated:
                    fail(f"session.generate missing {field}: {generated}")
            if not isinstance(generated["tokens"], dict) or not generated["text"]:
                fail(f"session.generate data invalid: {generated}")
            if messages_via_http(listen_port, session_id) != before:
                fail("session.generate changed the transcript")
            client.drain(0.3)
            if any(
                (message.get("params", {}).get("event") or {}).get("type", "").startswith("message.")
                for message in client.events
            ):
                fail("session.generate published a message event")

        client.call("event.unsubscribe", {"subscriptionID": subscription["subscriptionID"]})
        print(f"PASS {case} session={session_id}")
        return 0
    finally:
        if client is not None:
            client.close()
        if server is not None:
            wait_shutdown(server)
        llm.shutdown()
        llm.server_close()
        shutil.rmtree(home, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
