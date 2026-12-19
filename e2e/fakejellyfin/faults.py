"""Fault-injection model for the fake Jellyfin server.

A fault matches any request whose path contains ``path_needle`` and can delay
the response, hold it until the harness releases a gate, and/or short-circuit it
with a fixed status.  Faults are applied in the app middleware before the
handler runs.
"""

from __future__ import annotations

import asyncio
import threading
from dataclasses import dataclass


@dataclass
class Fault:
    path_needle: str
    status: int | None = None
    delay_ms: int | None = None
    gate: bool = False

    def as_dict(self) -> dict:
        return {
            "path_needle": self.path_needle,
            "status": self.status,
            "delay_ms": self.delay_ms,
            "gate": self.gate,
        }


class FaultModel:
    """Registry of injected faults, upserted by ``path_needle``."""

    def __init__(self):
        self._faults: dict[str, Fault] = {}
        # One lock guards the fault table and the gate's event/generation
        # tuple, so a waiter's snapshot can never observe a closed event with
        # a post-clear generation.
        self._lock = threading.Lock()
        # Thread-safe hold gate: gated requests poll it inside the server loop
        # and ``clear()`` (from any thread) releases every waiter.  Open by
        # default, so a fault without ``gate`` never blocks.
        self._gate = threading.Event()
        self._gate.set()
        # A waiter captured before a clear must stay released even if a new
        # gate is armed before its next poll, so releases are tracked by a
        # generation counter rather than the event's current state alone.
        self._release_generation = 0

    def set(
        self,
        path_needle: str,
        status: int | None = None,
        delay_ms: int | None = None,
        gate: bool = False,
    ) -> Fault:
        if not path_needle:
            raise ValueError("path_needle is required")
        fault = Fault(path_needle=path_needle, status=status, delay_ms=delay_ms, gate=gate)
        with self._lock:
            self._faults[path_needle] = fault
            if gate:
                self._gate.clear()
        return fault

    def clear(self) -> None:
        with self._lock:
            self._faults.clear()
            self._release_generation += 1
            self._gate.set()

    async def wait_gate(self) -> None:
        # Snapshot the event and generation atomically with respect to
        # clear()/re-arm. Once parked, a generation change is the release.
        with self._lock:
            if self._gate.is_set():
                return
            generation = self._release_generation
        await self.wait_for_generation(generation)

    async def wait_for_generation(self, generation: int) -> None:
        """Park until the release generation advances past ``generation``.

        A request should capture its generation once (with its matched fault
        list) and reuse it for every gated fault it walks, so clearing those
        faults releases the request even if a new gate is armed meanwhile.
        """
        while True:
            with self._lock:
                if self._release_generation != generation:
                    return
            await asyncio.sleep(0.02)

    def matching_snapshot(self, path: str) -> tuple[list[Fault], int]:
        """Matched faults plus the release generation, read atomically."""
        with self._lock:
            faults = [f for f in self._faults.values() if f.path_needle in path]
            return faults, self._release_generation

    def snapshot(self) -> list[dict]:
        with self._lock:
            return [f.as_dict() for f in self._faults.values()]
