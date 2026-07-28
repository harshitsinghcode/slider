# bridge

The host side of `infer()`.

Slider carries no model, no TCP stack and no TLS. Anything it cannot do itself
travels over one virtio-serial pipe to this process as line-delimited JSON.
When native drivers land the pipe goes away and the syscall ABI above it does
not change.

It is also where credentials live. An agent that wants to think holds a
*capability*, not a key; the real credential is attached here, on the far side
of a pipe the agent cannot address. If an agent misbehaves, there is no token
for it to leak, because it never held one.

## Backends

| | What it is |
|---|---|
| `groq` | Free tier, no credit card, very fast. The default. Get a key at [console.groq.com/keys](https://console.groq.com/keys). |
| `ollama` | Local, offline, unmetered. Best once you are iterating hard. |
| `mock` | No model at all — exercises the whole path with nothing installed. |
| `bedrock` | Costs credits. |

`groq` is really "anything speaking the OpenAI chat-completions shape", so
OpenRouter, the HuggingFace router and a local llama.cpp server all work by
pointing `SLIDER_API_BASE` elsewhere.

## Setup

```
copy .env.example .env
```

Then open **`.env`** — the copy, not the template — and paste your key into
`SLIDER_API_KEY=`. `.env` is gitignored; `.env.example` is tracked, so a key
left there gets committed. Nothing in this package writes to either file.

For the local backend:

```
ollama pull gemma3:4b
```

Bedrock needs nothing installed. A Bedrock API key is a bearer token, so the
call is plain HTTPS from the standard library — no boto3, no request signing,
no install step that can fail on a managed Python.

boto3 is only needed if you authenticate with ordinary AWS access keys instead,
which do require SigV4 signing:

```
pip install --user boto3
```

(`--user` matters on a conda base environment, where a plain `pip install` is
often denied.)

## Use

Try a backend directly:

```
python bridge.py --backend mock --prompt "anything"
python bridge.py --backend bedrock --prompt "two sentences about scheduling"
```

`mock` is a deterministic, offline backend — no model, no network, no cost. It
exists so the whole path can be exercised without Ollama installed or a cloud
quota to spend.

## Serving the kernel

`cargo run -p boot -- run` gives QEMU a second serial port (COM2) as a listening
socket on `127.0.0.1:4555`. Connect the bridge to it:

```
python bridge.py --backend mock --connect 127.0.0.1:4555
```

The kernel writes a tab-framed request, the bridge answers, and `infer()`
returns in ring 3 with the token count metered against the agent's budget. The
kernel has no JSON parser and should not grow one, so the serial hop is a
minimal line protocol:

```
request:  I \t agent \t token_budget \t prompt
reply:    O \t tokens \t text      (ok)
          E \t message             (error)
```

`--serve` is the older stdin/stdout JSON form, kept for poking at the protocol
by hand.

If no bridge is connected, `infer()` times out after a couple of seconds and the
agent is told so — the machine does not hang.

## Cost

Use **serverless on-demand only**, which is what `converse` does — you pay per
token and nothing while idle.

Avoid the Bedrock Marketplace / SageMaker route. It bills per *hour* for a
dedicated endpoint (~$0.98/hr for a `g6.2xlarge`, roughly $700/month) whether
or not anything calls it. One forgotten weekend clears a credit balance.

Two things worth doing before the first cloud call:

- set an AWS billing alert at $20 — credits run out quietly, and the card
  starts getting charged
- check the credit expiry date; AWS credits typically last 12 months, and that
  is what actually sets the schedule

Development should run on `ollama`. During M9 the infer path gets hit thousands
of times a day and most of those are debugging runs nobody reads the output of.
