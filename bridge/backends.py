"""Inference backends.

Both satisfy the same tiny interface, because the kernel cannot tell them
apart and must not be able to. `infer()` is a syscall; what answers it is a
product decision, not a kernel one — which is also the answer to "who pays for
inference when a stranger runs Slider" (DESIGN.md §12).
"""

from __future__ import annotations

import json
import os
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass

from config import Config


USER_AGENT = "slider-bridge/0.1"


@dataclass
class Completion:
    text: str
    input_tokens: int
    output_tokens: int
    backend: str

    @property
    def total_tokens(self) -> int:
        return self.input_tokens + self.output_tokens


class BackendError(RuntimeError):
    pass


class OllamaBackend:
    """Local model. Free, offline, and the right default for development."""

    name = "ollama"

    def __init__(self, config: Config):
        self.model = config.ollama_model
        self.url = config.ollama_url.rstrip("/")
        self.max_tokens = config.max_tokens

    def infer(self, prompt: str) -> Completion:
        body = json.dumps(
            {
                "model": self.model,
                "prompt": prompt,
                "stream": False,
                "options": {"num_predict": self.max_tokens},
            }
        ).encode()

        request = urllib.request.Request(
            f"{self.url}/api/generate",
            data=body,
            headers={"Content-Type": "application/json"},
        )

        try:
            with urllib.request.urlopen(request, timeout=120) as response:
                payload = json.loads(response.read())
        except urllib.error.URLError as exc:
            raise BackendError(
                f"ollama unreachable at {self.url} ({exc}). "
                f"Start it, or run: ollama pull {self.model}"
            ) from exc

        return Completion(
            text=payload.get("response", ""),
            # Ollama reports these as eval counts; absent on some versions.
            input_tokens=payload.get("prompt_eval_count", 0),
            output_tokens=payload.get("eval_count", 0),
            backend=self.name,
        )


class BedrockBackend:
    """AWS Bedrock, on-demand.

    Serverless only — per token, nothing while idle. The Bedrock Marketplace /
    SageMaker route bills per *hour* for a dedicated endpoint (~$0.98/hr for a
    g6.2xlarge, roughly $700/month) whether or not anything calls it, and one
    forgotten weekend clears a credit balance.

    A Bedrock API key is a bearer token, so this needs nothing but stdlib
    HTTPS — no boto3, no SigV4 signing, no install step that can fail on a
    managed Python. The bridge is meant to run wherever the user already is.

    boto3 remains a fallback for ordinary AWS credentials, which do require
    signing. Neither path reads the token itself.
    """

    name = "bedrock"

    def __init__(self, config: Config):
        if not config.has_bedrock_credentials:
            raise BackendError(
                "no Bedrock credential found. Put AWS_BEARER_TOKEN_BEDROCK "
                "in bridge/.env (copy it from .env.example), or export it."
            )

        self.model = config.bedrock_model
        self.region = config.bedrock_region
        self.max_tokens = config.max_tokens
        self.bearer = os.environ.get("AWS_BEARER_TOKEN_BEDROCK")
        self._client = None

        if not self.bearer:
            # Access keys or a profile: signing is required, so boto3 it is.
            try:
                import boto3
            except ImportError as exc:
                raise BackendError(
                    "AWS credentials need boto3 for request signing "
                    "(pip install --user boto3). A Bedrock API key in "
                    "AWS_BEARER_TOKEN_BEDROCK needs no dependency at all."
                ) from exc
            self._client = boto3.client("bedrock-runtime", region_name=self.region)

    def infer(self, prompt: str) -> Completion:
        # Converse rather than InvokeModel: one message shape across every
        # model, so switching model ids does not mean rewriting the request.
        body = {
            "messages": [{"role": "user", "content": [{"text": prompt}]}],
            "inferenceConfig": {"maxTokens": self.max_tokens},
        }

        payload = self._converse_signed(body) if self._client else self._converse_bearer(body)

        content = payload["output"]["message"]["content"]
        text = "".join(block.get("text", "") for block in content)
        usage = payload.get("usage", {})

        return Completion(
            text=text,
            input_tokens=usage.get("inputTokens", 0),
            output_tokens=usage.get("outputTokens", 0),
            backend=self.name,
        )

    def _converse_signed(self, body: dict) -> dict:
        return self._client.converse(modelId=self.model, **body)

    def _converse_bearer(self, body: dict) -> dict:
        url = (
            f"https://bedrock-runtime.{self.region}.amazonaws.com"
            f"/model/{urllib.parse.quote(self.model, safe='')}/converse"
        )

        request = urllib.request.Request(
            url,
            data=json.dumps(body).encode(),
            headers={
                "Authorization": f"Bearer {self.bearer}",
                "Content-Type": "application/json",
                "Accept": "application/json",
            },
        )

        try:
            with urllib.request.urlopen(request, timeout=120) as response:
                return json.loads(response.read())
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode(errors="replace")[:400]

            # Bedrock's own messages name the actual problem — wrong region,
            # model not enabled, expired key — so they are passed through
            # verbatim. Only the ones with a non-obvious next step get a hint.
            hint = {
                403: " — key rejected. Check it is current and that the model "
                "is enabled in this region.",
                404: f" — no such model in {self.region}. Confirm the id in the "
                "Bedrock console; the family is versioned.",
                429: " — rate limited, not broken. The request was accepted and "
                "the account is out of quota for now. This is the argument for "
                "SLIDER_BACKEND=ollama during development.",
            }.get(exc.code, "")

            raise BackendError(f"bedrock returned {exc.code}: {detail}{hint}") from exc
        except urllib.error.URLError as exc:
            raise BackendError(f"cannot reach bedrock in {self.region}: {exc}") from exc


class OpenAICompatBackend:
    """Anything speaking the OpenAI chat-completions shape.

    Written against the wire format rather than one vendor, because that format
    is what Groq, OpenRouter, the HuggingFace router, llama.cpp's server and
    half a dozen others all expose. Point `SLIDER_API_BASE` somewhere else and
    this keeps working.

    Groq is the default: free tier, no card, and fast enough that the kernel's
    idle-wait rarely gets past its spin phase.

    Still stdlib-only. A bearer token and JSON is the whole protocol.
    """

    name = "openai"

    def __init__(self, config: Config):
        if not config.api_key:
            raise BackendError(
                "no API key. Put SLIDER_API_KEY in bridge/.env — "
                "get a free one at https://console.groq.com/keys"
            )
        self.base = config.api_base.rstrip("/")
        self.model = config.api_model
        self.key = config.api_key
        self.max_tokens = config.max_tokens

    def infer(self, prompt: str) -> Completion:
        body = json.dumps(
            {
                "model": self.model,
                "messages": [{"role": "user", "content": prompt}],
                "max_tokens": self.max_tokens,
            }
        ).encode()

        request = urllib.request.Request(
            f"{self.base}/chat/completions",
            data=body,
            headers={
                "Authorization": f"Bearer {self.key}",
                "Content-Type": "application/json",
                # urllib announces itself as "Python-urllib/3.x", which sits on
                # Cloudflare's blocklist — the request never reaches the API and
                # comes back as a 403 with error 1010, which reads like a
                # rejected key. It is not.
                "User-Agent": USER_AGENT,
            },
        )

        try:
            with urllib.request.urlopen(request, timeout=120) as response:
                payload = json.loads(response.read())
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode(errors="replace")[:400]
            hint = {
                401: " — key rejected.",
                404: f" — no model {self.model!r} here. Check SLIDER_API_MODEL.",
                429: " — rate limited, not broken. The free tier has a daily cap.",
            }.get(exc.code, "")
            raise BackendError(f"{self.base} returned {exc.code}: {detail}{hint}") from exc
        except urllib.error.URLError as exc:
            raise BackendError(f"cannot reach {self.base}: {exc}") from exc

        text = payload["choices"][0]["message"]["content"]
        usage = payload.get("usage", {})

        return Completion(
            text=text,
            input_tokens=usage.get("prompt_tokens", 0),
            output_tokens=usage.get("completion_tokens", 0),
            backend=self.name,
        )


class MockBackend:
    """A deterministic, offline backend.

    No model, no network, no cost. It exists so the whole path — kernel syscall,
    serial hop, token metering, budget enforcement — can be exercised end to end
    without Ollama installed or a cloud quota to spend. The reply is canned; the
    token count is derived from the prompt so budgets behave believably.
    """

    name = "mock"

    def __init__(self, config: Config):
        self.max_tokens = config.max_tokens

    def infer(self, prompt: str) -> Completion:
        reply = "Two invoices totalling 60500; nothing outstanding."
        # Roughly a token per four characters, which is close enough to make
        # budget arithmetic land where a real model would put it.
        return Completion(
            text=reply,
            input_tokens=max(1, len(prompt) // 4),
            output_tokens=max(1, len(reply) // 4),
            backend=self.name,
        )


def build(config: Config):
    if config.backend == "mock":
        return MockBackend(config)
    if config.backend in ("openai", "groq"):
        return OpenAICompatBackend(config)
    if config.backend == "bedrock":
        return BedrockBackend(config)
    if config.backend == "ollama":
        return OllamaBackend(config)
    raise BackendError(
        f"unknown backend {config.backend!r}; "
        "use mock, groq, ollama or bedrock"
    )
