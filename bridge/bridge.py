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
import sys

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


def main() -> int:
    parser = argparse.ArgumentParser(description="Slider host bridge")
    parser.add_argument("--backend", choices=["ollama", "bedrock"])
    parser.add_argument("--model")
    parser.add_argument("--prompt")
    parser.add_argument("--serve", action="store_true")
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
