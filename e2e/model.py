from __future__ import annotations

from dataclasses import dataclass
from enum import StrEnum, auto


@dataclass(frozen=True)
class Source:
    domain: str
    line: int
    requirement: str
    scenario: str


@dataclass(frozen=True)
class Condition:
    key: str
    source: Source
    methods: frozenset[str]
    digest: str
    variants: tuple[str, ...] = ("default",)


@dataclass(frozen=True)
class Catalog:
    conditions: dict[str, Condition]
    unclassified: tuple[Source, ...]
    issues: tuple[str, ...]
    revision: str
    requirement_count: int = 0
    scenario_count: int = 0
    domain_count: int = 0


@dataclass(frozen=True)
class Flow:
    nodeid: str
    checks: dict[str, str]
    special: bool = False


@dataclass(frozen=True)
class Plan:
    catalog: Catalog
    selected: frozenset[str]
    flows: tuple[Flow, ...]
    all_flows: tuple[Flow, ...]
    issues: tuple[str, ...]
    special: bool = False


class Status(StrEnum):
    PASS = auto()
    FAIL = auto()
    BLOCKED = auto()
    DRIVER = auto()
    UNKNOWN = auto()
    NOT_RUN = auto()
    UNCOVERED = auto()


@dataclass(frozen=True)
class Finding:
    nodeid: str
    check: str
    status: Status
    stage: str
    seconds: float = 0.0


class BlockedError(Exception):
    """运行环境或授权不满足要求."""


class DriverError(Exception):
    """驱动无法可靠操作或观察目标."""


class UnknownResultError(Exception):
    """操作可能已经发出，无法确认本次结果."""
