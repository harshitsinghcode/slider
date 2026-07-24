"""Bridge configuration.

Credentials are read from the environment and never written back anywhere.
`.env` is gitignored; nothing in this package logs a token, echoes one, or
copies one into a file.

The kernel never sees any of this. An agent asking to think holds a capability,
not a key — the credential is attached here, on the far side of a pipe the
agent cannot address. That is the whole point of §8 in DESIGN.md.
"""

from __future__ import annotations

import os
from dataclasses import dataclass
from pathlib import Path

BRIDGE_DIR = Path(__file__).resolve().parent


def load_dotenv(path: Path | None = None) -> None:
    """Read `.env` into the environment.

    Deliberately does not overwrite variables that are already set, so a value
    exported in the shell wins over the file — that is the usual expectation,
    and it lets you override a stale file without editing it.
    """
    path = path or BRIDGE_DIR / ".env"
    if not path.exists():
        return

    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, _, value = line.partition("=")
        key = key.strip()
        value = value.strip().strip('"').strip("'")
        if key and key not in os.environ:
            os.environ[key] = value


@dataclass(frozen=True)
class Config:
    backend: str
    bedrock_model: str
    bedrock_region: str
    ollama_model: str
    ollama_url: str
    max_tokens: int

    @property
    def has_bedrock_credentials(self) -> bool:
        return bool(
            os.environ.get("AWS_BEARER_TOKEN_BEDROCK")
            or os.environ.get("AWS_ACCESS_KEY_ID")
            or os.environ.get("AWS_PROFILE")
        )


def load() -> Config:
    load_dotenv()

    # Local by default, and that is not laziness. During M9 the infer path gets
    # hit thousands of times a day and ~90% of those runs are debugging noise
    # nobody reads the output of. Spending cloud credits on that is waste;
    # the cloud is for demos and real agent runs.
    backend = os.environ.get("SLIDER_BACKEND", "ollama").lower()

    return Config(
        backend=backend,
        bedrock_model=os.environ.get("SLIDER_BEDROCK_MODEL", "google.gemma-3-4b-it"),
        bedrock_region=os.environ.get("AWS_REGION", "us-east-1"),
        ollama_model=os.environ.get("SLIDER_OLLAMA_MODEL", "gemma3:4b"),
        ollama_url=os.environ.get("SLIDER_OLLAMA_URL", "http://localhost:11434"),
        max_tokens=int(os.environ.get("SLIDER_MAX_TOKENS", "512")),
    )
