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

## Setup

```
copy .env.example .env
```

Then open `.env` and paste your key into `AWS_BEARER_TOKEN_BEDROCK=`. Nothing
in this package writes to that file, and `.env` is gitignored.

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

```
python bridge.py --prompt "two sentences about scheduling"
python bridge.py --backend bedrock --prompt "two sentences about scheduling"
python bridge.py --serve
```

`--serve` reads JSON requests on stdin and writes JSON responses on stdout —
the same framing the kernel will use over serial, so the protocol can be
exercised before the kernel can speak it.

```json
{"op": "infer", "agent": "invoice-sum", "prompt": "...", "token_budget": 2000}
```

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
