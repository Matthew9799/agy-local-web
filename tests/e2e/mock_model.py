"""Scriptable mock Antigravity SDK agent — zero real ML communication.

`MockAgent` mimics the surface `AgentManager` uses:
  agent = Agent(agent_cfg); await agent.__aenter__(); agent.conversation_id
  response = await agent.chat(prompt); async for chunk in response.chunks
  await agent.__aexit__(None, None, None)

Chunks are duck-typed (agent_manager dispatches on the chunk class *name*:
Text / Thought / ToolCall / ToolResult), so no `google.antigravity` imports
are needed and the real model can never be reached.

Tests script responses via `set_script(fn)` where fn(prompt, call_idx) ->
either a list of chunks or a special directive:
  {"raise": "..."}          -> agent.chat() raises (error turn path)
  {"slow": secs, ...}       -> streams slowly (cancel/stop testing)
"""

from __future__ import annotations

import asyncio
from typing import Any, Callable


class Text:
    """Duck-typed SDK Text chunk."""

    def __init__(self, text: str) -> None:
        self.text = text


class Thought:
    """Duck-typed SDK Thought chunk."""

    def __init__(self, text: str) -> None:
        self.text = text


class ToolCall:
    def __init__(self, id: str, name: str, args: dict | None = None) -> None:
        self.id = id
        self.name = name
        self.args = args or {}


class ToolResult:
    def __init__(self, id: str, name: str, result: Any = None, error: str | None = None) -> None:
        self.id = id
        self.name = name
        self.result = result
        self.error = error


ScriptFn = Callable[[str, int], Any]


DEFAULT_SCRIPT: ScriptFn = lambda prompt, call_idx: [
    Thought("Thinking about the request…"),
    Text(f"Mock response #{call_idx + 1} to: {prompt[:80]}"),
]


def slow_stream(chunks: list[Any], per_chunk_delay: float = 0.05) -> list[Any]:
    """Marker wrapper: emit chunks with delays between them (for Stop/cancel UX tests)."""
    return {"__slow__": chunks, "delay": per_chunk_delay}


def raise_error(message: str) -> dict:
    """Marker: agent.chat() raises this message (error turn UX)."""
    return {"__raise__": message}


class MockResponse:
    def __init__(self, chunks: list[Any], agent: "MockAgent", delay: float = 0.0) -> None:
        self._chunks = chunks
        self._agent = agent
        self._delay = delay
        self.stop_reason = "end_turn"
        self.cancelled = False

    async def cancel(self) -> None:
        self.cancelled = True
        self._agent._active_cancelled = True

    @property
    def chunks(self):
        agent = self._agent
        delay = self._delay

        async def _gen():
            for chunk in self._chunks:
                if getattr(agent, "_active_cancelled", False):
                    raise asyncio.CancelledError()
                yield chunk
                if delay:
                    await asyncio.sleep(delay)
                await asyncio.sleep(0)  # yield control so SSE flushes interleave

        return _gen()


class MockAgent:
    """Drop-in stand-in for google.antigravity Agent with scriptable streams."""

    instances: list["MockAgent"] = []
    _global_script: ScriptFn | None = None
    _global_call_idx: int = 0

    def __init__(self, config: Any = None) -> None:
        self.config = config
        self.is_started = False
        self.conversation_id = f"mock-conv-{len(MockAgent.instances)}"
        self.prompts: list[str] = []
        self._script: ScriptFn = DEFAULT_SCRIPT
        self._call_idx = 0
        self._active_cancelled = False
        MockAgent.instances.append(self)

    # -- test control ------------------------------------------------------
    @classmethod
    def reset(cls) -> None:
        cls.instances.clear()
        cls._global_script = None
        cls._global_call_idx = 0
        # Seed a default handle so tests using MockAgent.instances[-1].set_script work against the Rust server.
        cls.instances.append(cls())

    def set_script(self, fn: ScriptFn) -> None:
        self._script = fn
        MockAgent._global_script = fn
        MockAgent._global_call_idx = 0

    @classmethod
    def consume_for_prompt(cls, prompt: str) -> tuple[Any, float]:
        idx = cls._global_call_idx
        cls._global_call_idx += 1
        fn = cls._global_script or DEFAULT_SCRIPT
        spec = fn(prompt, idx)
        if isinstance(spec, dict) and "__raise__" in spec:
            return spec, 0.0
        if isinstance(spec, dict) and "__slow__" in spec:
            return spec["__slow__"], float(spec.get("delay", 0.05))
        return list(spec or []), 0.0

    # -- SDK surface -------------------------------------------------------
    async def __aenter__(self) -> "MockAgent":
        self.is_started = True
        return self

    async def __aexit__(self, *exc: Any) -> None:
        self.is_started = False

    async def chat(self, prompt: str) -> MockResponse:
        self.prompts.append(prompt)
        self._active_cancelled = False
        idx = self._call_idx
        self._call_idx += 1
        spec = self._script(prompt, idx) if self._script else DEFAULT_SCRIPT

        if isinstance(spec, dict) and "__raise__" in spec:
            raise RuntimeError(spec["__raise__"])

        delay = 0.0
        if isinstance(spec, dict) and "__slow__" in spec:
            chunks = spec["__slow__"]
            delay = float(spec.get("delay", 0.05))
        else:
            chunks = list(spec or [])
        return MockResponse(chunks, self, delay=delay)
