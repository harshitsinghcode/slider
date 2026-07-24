"""Inference backends.

Both satisfy the same tiny interface, because the kernel cannot tell them
apart and must not be able to. `infer()` is a syscall; what answers it is a
product decision, not a kernel one — which is also the answer to "who pays for
inference when a stranger runs Slider" (DESIGN.md §12).
"""

from __future__ import annotations

import json
import urllib.error
import urllib.request
from dataclasses import dataclass

from config import Config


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

    boto3 picks the credential out of the environment itself:
    AWS_BEARER_TOKEN_BEDROCK, or normal AWS credentials. Nothing here reads the
    token, and nothing here should.
    """

    name = "bedrock"

    def __init__(self, config: Config):
        try:
            import boto3
        except ImportError as exc:
            raise BackendError("boto3 is not installed: pip install boto3") from exc

        if not config.has_bedrock_credentials:
            raise BackendError(
                "no Bedrock credential found. Set AWS_BEARER_TOKEN_BEDROCK "
                "in bridge/.env or in your shell."
            )

        self.model = config.bedrock_model
        self.max_tokens = config.max_tokens
        self.client = boto3.client("bedrock-runtime", region_name=config.bedrock_region)

    def infer(self, prompt: str) -> Completion:
        # Converse rather than InvokeModel: one message shape across every
        # model, so switching model ids does not mean rewriting the request.
        response = self.client.converse(
            modelId=self.model,
            messages=[{"role": "user", "content": [{"text": prompt}]}],
            inferenceConfig={"maxTokens": self.max_tokens},
        )

        content = response["output"]["message"]["content"]
        text = "".join(block.get("text", "") for block in content)
        usage = response.get("usage", {})

        return Completion(
            text=text,
            input_tokens=usage.get("inputTokens", 0),
            output_tokens=usage.get("outputTokens", 0),
            backend=self.name,
        )


def build(config: Config):
    if config.backend == "bedrock":
        return BedrockBackend(config)
    if config.backend == "ollama":
        return OllamaBackend(config)
    raise BackendError(f"unknown backend {config.backend!r}; use ollama or bedrock")
