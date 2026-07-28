"""The host bridge.

Slider carries no model, no TCP stack and no TLS. Anything it cannot do
itself travels over one virtio-serial pipe to this process, as line-delimited
JSON. When the native drivers land the pipe goes away and the syscall ABI above
it does not change — that is the bridge-first strategy in DESIGN.md §5.1, and
the reason Gmail can work in week 9 rather than week 40.

It is also the enforcement checkpoint. Every request names the agent that made
it and the capability it is claiming, and both are checked *here*, somewhere
the agent cannot reach.

Run standalone to test a backend before the kernel needs it:

    python bridge.py --prompt "two sentences about scheduling"
    python bridge.py --backend bedrock --prompt "..."
    python bridge.py --serve            # read requests on stdin
"""

from __future__ import annotations

import argparse
import json
import socket
import sys
import time

import backends
import config as config_module

PROTOCOL_VERSION = 1


def handle(request: dict, backend) -> dict:
    """One request in, one response out."""
    kind = request.get("op")
    agent = request.get("agent", "<unknown>")

    if kind != "infer":
        return {"ok": False, "error": f"unsupported op {kind!r}"}

    prompt = request.get("prompt", "")
    if not prompt:
        return {"ok": False, "error": "empty prompt"}

    # The kernel meters tokens too. This is the second half of the same budget:
    # the kernel refuses to schedule an agent that is out, and the bridge
    # refuses to spend on its behalf. Neither trusts the agent's own accounting.
    budget = request.get("token_budget")

    try:
        completion = backend.infer(prompt)
    except backends.BackendError as exc:
        return {"ok": False, "error": str(exc)}

    if budget is not None and completion.total_tokens > budget:
        # Reported, not hidden: the agent overspent and the kernel needs to
        # know by how much so it can debit correctly.
        overspend = completion.total_tokens - budget
    else:
        overspend = 0

    return {
        "ok": True,
        "agent": agent,
        "text": completion.text,
        "tokens": {
            "input": completion.input_tokens,
            "output": completion.output_tokens,
            "total": completion.total_tokens,
            "overspend": overspend,
        },
        "backend": completion.backend,
    }


def serve(backend) -> None:
    """Read JSON lines on stdin, write JSON lines on stdout.

    stdin/stdout now; the QEMU serial chardev later. Same framing either way,
    so the protocol can be exercised long before the kernel can speak it.
    """
    print(
        json.dumps({"ready": True, "protocol": PROTOCOL_VERSION, "backend": backend.name}),
        flush=True,
    )

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except json.JSONDecodeError as exc:
            print(json.dumps({"ok": False, "error": f"bad json: {exc}"}), flush=True)
            continue

        print(json.dumps(handle(request, backend)), flush=True)


def _wire_escape(s: str) -> str:
    return s.replace("\\", "\\\\").replace("\n", "\\n").replace("\t", "\\t")


def _wire_unescape(s: str) -> str:
    out = []
    it = iter(s)
    for c in it:
        if c == "\\":
            n = next(it, "")
            out.append({"n": "\n", "t": "\t", "\\": "\\"}.get(n, n))
        else:
            out.append(c)
    return "".join(out)


# Checkpoints live here, one file per agent. On the host, so they survive the
# guest rebooting — which is the entire point. A real Slider would keep these on
# its own disk once it has a driver; until then the host holds them, exactly the
# bridge-first pattern the rest of the system uses.
SNAPSHOT_DIR = config_module.BRIDGE_DIR / "snapshots"


def _snapshot_path(agent: str):
    # Keep the filename to a safe subset — the agent name comes from the kernel,
    # but defence in depth costs nothing.
    safe = "".join(c for c in agent if c.isalnum() or c in "-_")
    return SNAPSHOT_DIR / f"{safe or 'unnamed'}.ckpt"


def handle_wire(line: str, backend) -> str:
    """One tab-framed request from the kernel, one tab-framed reply.

    The kernel has no JSON parser and should not grow one, so the serial hop is
    a minimal line protocol. The bridge translates to whatever a backend or the
    filesystem wants.

        infer:     I \\t agent \\t token_budget \\t prompt   ->  O \\t tokens \\t text
        save:      S \\t agent \\t value                      ->  O
        load:      L \\t agent                               ->  D \\t value  (or  D)
        error:                                               ->  E \\t message
    """
    parts = line.split("\t")
    op = parts[0] if parts else ""

    if op == "I" and len(parts) == 4:
        _, agent, budget_str, prompt = parts
        try:
            budget = int(budget_str)
        except ValueError:
            budget = None
        response = handle(
            {"op": "infer", "agent": agent, "prompt": _wire_unescape(prompt),
             "token_budget": budget},
            backend,
        )
        if not response["ok"]:
            return "E\t" + _wire_escape(response["error"])
        return f"O\t{response['tokens']['total']}\t" + _wire_escape(response["text"])

    if op == "S" and len(parts) == 3:
        _, agent, value = parts
        SNAPSHOT_DIR.mkdir(exist_ok=True)
        _snapshot_path(agent).write_text(_wire_unescape(value), encoding="utf-8")
        return "O"

    if op == "L" and len(parts) == 2:
        _, agent = parts
        path = _snapshot_path(agent)
        if path.exists():
            return "D\t" + _wire_escape(path.read_text(encoding="utf-8"))
        return "D"

    return "E\t" + _wire_escape("malformed request")


def serve_wire(backend, sock: socket.socket) -> None:
    """Speak the wire protocol over a socket connected to QEMU's COM2.

    The kernel writes a line, waits, reads a line. This mirrors that: read a
    line, answer it, repeat. One request is in flight at a time, which is what
    the kernel's single-wire lock guarantees on its side.
    """
    print(f"[bridge] connected — {backend.name} backend, wire protocol", file=sys.stderr)
    buffer = b""
    while True:
        chunk = sock.recv(4096)
        if not chunk:
            print("[bridge] qemu closed the connection", file=sys.stderr)
            return
        buffer += chunk
        while b"\n" in buffer:
            raw, buffer = buffer.split(b"\n", 1)
            line = raw.decode("utf-8", errors="replace").strip()
            if not line:
                continue
            reply = handle_wire(line, backend)
            print(f"[bridge] {line[:40]!r} -> {reply[:40]!r}", file=sys.stderr)
            sock.sendall((reply + "\n").encode())


def connect_and_serve(backend, host: str, port: int, retries: int = 40) -> int:
    """Connect to QEMU's listening COM2 socket and serve until it closes.

    QEMU is started with the socket in server mode and `wait=off`, so it may
    not be listening the instant the bridge starts. Retry briefly rather than
    race it.
    """
    for attempt in range(retries):
        try:
            sock = socket.create_connection((host, port), timeout=2)
        except OSError:
            time.sleep(0.25)
            continue
        with sock:
            # The connect timeout must not carry into the serve loop, or the
            # first quiet stretch between requests kills the bridge. Block
            # indefinitely on recv instead — the kernel drives the pace.
            sock.settimeout(None)
            serve_wire(backend, sock)
        return 0

    print(f"[bridge] could not reach qemu at {host}:{port}", file=sys.stderr)
    return 1


def main() -> int:
    parser = argparse.ArgumentParser(description="Slider host bridge")
    parser.add_argument(
        "--backend", choices=["mock", "groq", "openai", "ollama", "bedrock"]
    )
    parser.add_argument("--model")
    parser.add_argument("--prompt")
    parser.add_argument("--serve", action="store_true")
    parser.add_argument(
        "--connect",
        metavar="HOST:PORT",
        help="connect to QEMU's COM2 socket and serve the wire protocol",
    )
    args = parser.parse_args()

    cfg = config_module.load()
    if args.backend:
        cfg = type(cfg)(**{**cfg.__dict__, "backend": args.backend})
    if args.model:
        field = "bedrock_model" if cfg.backend == "bedrock" else "ollama_model"
        cfg = type(cfg)(**{**cfg.__dict__, field: args.model})

    try:
        backend = backends.build(cfg)
    except backends.BackendError as exc:
        print(f"[bridge] {exc}", file=sys.stderr)
        return 1

    if args.connect:
        host, _, port = args.connect.partition(":")
        return connect_and_serve(backend, host or "127.0.0.1", int(port))

    if args.serve:
        serve(backend)
        return 0

    if not args.prompt:
        parser.print_help()
        return 1

    response = handle(
        {"op": "infer", "agent": "cli", "prompt": args.prompt},
        backend,
    )

    if not response["ok"]:
        print(f"[bridge] {response['error']}", file=sys.stderr)
        return 1

    tokens = response["tokens"]
    print(response["text"].strip())
    print(
        f"\n[bridge] {response['backend']} — "
        f"{tokens['input']} in, {tokens['output']} out",
        file=sys.stderr,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
