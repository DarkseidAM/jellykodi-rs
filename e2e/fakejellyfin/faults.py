"""Fault-injection model for the fake Jellyfin server.

A fault matches any request whose path contains ``path_needle`` and can delay
the response and/or short-circuit it with a fixed status.  Faults are applied in
the app middleware before the handler runs.
"""

from __future__ import annotations

from dataclasses import dataclass


@dataclass
class Fault:
    path_needle: str
    status: int | None = None
    delay_ms: int | None = None

    def as_dict(self) -> dict:
        return {
            "path_needle": self.path_needle,
            "status": self.status,
            "delay_ms": self.delay_ms,
        }


class FaultModel:
    """Registry of injected faults, upserted by ``path_needle``."""

    def __init__(self):
        self._faults: dict[str, Fault] = {}

    def set(self, path_needle: str, status: int | None = None, delay_ms: int | None = None) -> Fault:
        if not path_needle:
            raise ValueError("path_needle is required")
        fault = Fault(path_needle=path_needle, status=status, delay_ms=delay_ms)
        self._faults[path_needle] = fault
        return fault

    def clear(self) -> None:
        self._faults.clear()

    def matching(self, path: str) -> list[Fault]:
        return [f for f in self._faults.values() if f.path_needle in path]

    def snapshot(self) -> list[dict]:
        return [f.as_dict() for f in self._faults.values()]
