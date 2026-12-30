from __future__ import annotations

import re
from collections import Counter
from dataclasses import dataclass
from hashlib import sha256
from typing import TYPE_CHECKING

from e2e.model import Catalog, Condition, Plan, Source

if TYPE_CHECKING:
    from collections.abc import Iterator
    from pathlib import Path

    from e2e.model import Flow

_REQUIREMENT = "### Requirement:"
_SCENARIO = "#### Scenario:"
_SECTION = re.compile(r"#{1,3} |\*\*(?:附录|\d+\.|轻量 UT)|#{4,} 附录")
_APPENDIX = re.compile(r"(?:#+ |\*\*)(?:附录|轻量 UT|.*覆盖目标)")
_ITEM = re.compile(r"(?:[-+*]|\d+[.)])\s+")
_FENCE = re.compile(r"(?:[-+*]\s+)?(`{3,}(?!`)[^`]*|~{3,}.*)")
_SEPARATOR = re.compile(r"\|(?:\s*:?-+:?\s*\|)+")
_WHEN = "- **WHEN**"
_THEN = "- **THEN**"
_ACTION = 2
_RESULT = 3
_ITEM_LEVEL = 4
_VERIFY = re.compile(r"<!--\s*verify\b")
_MARKER = re.compile(r"<!--\s*verify\s*:\s*(.*?)\s*-->")
_NAME = re.compile(r"[a-z]+(?:-[a-z]+)*")
_ID = r"[a-z][a-z0-9]*(?:-[a-z0-9]+)*"
_METHODS = frozenset({"e2e", "special", "ut", "manual", "engineering"})


@dataclass(frozen=True)
class _Anchor:
    source: Source
    methods: frozenset[str]
    variants: tuple[str, ...]
    refs: tuple[str, ...]
    digest: str


def _values(value: str) -> tuple[str, ...]:
    return tuple(part.strip() for part in value.split(","))


def _declaration(marker: str, source: Source, digest: str) -> tuple[str, _Anchor] | None:
    match = _MARKER.fullmatch(marker)
    if not match:
        return None
    name, *fields = match[1].split(";")
    if not _NAME.fullmatch(name.strip()):
        return None
    options: dict[str, tuple[str, ...]] = {}
    for field in fields:
        label, _, value = field.partition(":")
        label = label.strip()
        values = _values(value)
        if label not in {"by", "variants", "refs"} or label in options or len(set(values)) != len(values):
            return None
        options[label] = values
    methods = frozenset(options.get("by", ()))
    variants = options.get("variants", ("default",))
    refs = options.get("refs", ())
    if not methods or not methods <= _METHODS:
        return None
    if not all(re.fullmatch(_ID, item) for item in variants) or not all(
        re.fullmatch(rf"{_ID}/{_NAME.pattern}", ref) for ref in refs
    ):
        return None
    return f"{source.domain}/{name.strip()}", _Anchor(source, methods, variants, refs, digest)


def _visible(lines: list[str]) -> Iterator[tuple[int, str]]:
    fence = ""
    for index, raw in enumerate(lines):
        text = raw.strip()
        if fence:
            if text.startswith(fence) and not text.strip(fence[0]):
                fence = ""
        elif opening := _FENCE.fullmatch(text):
            info = opening[1]
            fence = info[: len(info) - len(info.lstrip(info[0]))]
        elif text and not text.startswith("<a id="):
            yield index, text


def _markers(lines: list[str], visible: dict[int, str], domain: str, issues: list[str]) -> dict[int, int]:
    targets: dict[int, int] = {}
    for index, text in visible.items():
        if not _VERIFY.match(text):
            continue
        target = index + 1
        while target < len(lines) and not lines[target].strip():
            target += 1
        if target not in visible or visible[target].startswith("<!--"):
            issues.append(f"orphan-marker:{domain}:{index + 1}")
        else:
            targets[target] = index
        # 围栏中的示例不是声明，保留在摘要中。
        lines[index] = ""
    return targets


@dataclass
class _Unit:
    source: Source
    level: int
    marker: str
    marker_line: int
    end: int
    children: list[_Unit]

    def digest(self, lines: list[str], path: list[_Unit]) -> str:
        # 从条款到当前声明逐层取前言，保留列举的约束和输入，跳过并列的场景、操作和结果。
        digest = sha256(self.marker.encode())
        for depth, unit in enumerate(path):
            end = unit.end
            if unit is not self:
                level = path[depth + 1].level
                end = next(child.source.line - 1 for child in unit.children if child.level <= level)
            digest.update(b"\0")
            for index in range(unit.source.line - 1, end):
                if line := lines[index].rstrip():
                    digest.update(line.encode())
                    digest.update(b"\n")
        return digest.hexdigest()


def _level(text: str, stack: list[_Unit]) -> int | None:
    if _SECTION.match(text):
        return 0
    if text.startswith(_SCENARIO):
        return 1
    if text.startswith(_WHEN):
        return _ACTION
    if text.startswith(_THEN):
        return _RESULT
    if text.startswith(("- **AND**", "- **BUT**")):
        return _RESULT if any(unit.level == _RESULT for unit in stack) else None
    return None


def _is_item(text: str, following: str) -> bool:
    if text.startswith("|"):
        return not (_SEPARATOR.fullmatch(text) or _SEPARATOR.fullmatch(following))
    return bool(_ITEM.match(text))


@dataclass
class _Review:
    anchors: dict[str, _Anchor]
    unclassified: list[Source]
    issues: list[str]
    invalid: set[str]
    ambiguous: set[tuple[str, str, str]]
    requirements: int = 0
    scenarios: int = 0

    def declare(self, unit: _Unit, digest: str) -> bool:
        source = unit.source
        parsed = _declaration(unit.marker, source, digest)
        if not parsed:
            self.issues.append(f"invalid-marker:{source.domain}:{unit.marker_line}")
            return False
        key, anchor = parsed
        if key in self.anchors:
            self.invalid.add(key)
            self.issues.append(f"duplicate-key:{key}:{source.line}")
            return False
        self.anchors[key] = anchor
        return True

    def sources(self, domain: str, visible: dict[int, str]) -> Iterator[Source]:
        requirement = scenario = ""
        titles: set[tuple[str, str]] = set()
        for index, text in visible.items():
            if _VERIFY.match(text):
                continue
            if _SECTION.match(text):
                requirement = text.removeprefix(_REQUIREMENT).strip("*# ")
                scenario = ""
                self.requirements += int(text.startswith(_REQUIREMENT))
            elif text.startswith(_SCENARIO):
                self.scenarios += 1
                scenario = text.removeprefix(_SCENARIO).strip()
                if not requirement:
                    self.ambiguous.add((domain, requirement, scenario))
                    self.issues.append(f"orphan-scenario:{domain}:{index + 1}")
            if text.startswith((_REQUIREMENT, _SCENARIO)):
                if (requirement, scenario) in titles:
                    self.ambiguous.add((domain, requirement, scenario))
                    self.issues.append(f"ambiguous-source:{domain}:{index + 1}")
                titles.add((requirement, scenario))
            yield Source(domain, index + 1, requirement, scenario)

    def scan(self, domain: str, lines: list[str]) -> None:
        visible = dict(_visible(lines))
        markers = _markers(lines, visible, domain, self.issues)
        stack: list[_Unit] = []
        roots: list[_Unit] = []
        for source in self.sources(domain, visible):
            index = source.line - 1
            text = visible[index]
            marker_index = markers.get(index, -1)
            marker = visible.get(marker_index, "")
            level = _level(text, stack)
            if level is None:
                if not marker and not _is_item(text, visible.get(index + 1, "")):
                    continue
                level = _ITEM_LEVEL + len(lines[index]) - len(lines[index].lstrip())
            while stack and stack[-1].level >= level:
                stack.pop().end = index
            unit = _Unit(source, level, marker, marker_index + 1, len(lines), [])
            (stack[-1].children if stack else roots).append(unit)
            stack.append(unit)
        for root in roots:
            _ = self.review(root, lines, [], covered=False)

    def review(self, unit: _Unit, lines: list[str], parents: list[_Unit], *, covered: bool) -> bool:
        parents.append(unit)
        if unit.marker:
            covered = self.declare(unit, unit.digest(lines, parents))
        has_result = False
        for child in unit.children:
            has_result |= self.review(child, lines, parents, covered=covered)
        _ = parents.pop()
        if has_result or not _is_source(unit, lines, parents):
            return has_result
        if not covered:
            self.unclassified.append(unit.source)
        return True

    def resolve(self) -> dict[str, Condition]:
        conditions: dict[str, Condition] = {}
        for key, anchor in self.anchors.items():
            source = anchor.source
            if any((source.domain, source.requirement, title) in self.ambiguous for title in ("", source.scenario)):
                self.invalid.add(key)
        for key, anchor in self.anchors.items():
            # 引用只关联来源，不继承验证方式。遍历闭包也覆盖相互引用的条款。
            related: set[str] = set()
            pending = [key]
            while pending:
                ref = pending.pop()
                if ref in related:
                    continue
                if ref in self.invalid or ref not in self.anchors:
                    self.issues.append(f"unresolved-ref:{key}:{ref}")
                    self.unclassified.append(anchor.source)
                    break
                related.add(ref)
                pending.extend(self.anchors[ref].refs)
            else:
                digest = sha256()
                for ref in sorted(related):
                    digest.update(f"{ref}:{self.anchors[ref].digest}\n".encode())
                conditions[key] = Condition(key, anchor.source, anchor.methods, digest.hexdigest(), anchor.variants)
        return conditions


def _is_source(unit: _Unit, lines: list[str], parents: list[_Unit]) -> bool:
    if unit.level == _ACTION:
        return False
    if unit.level >= _ITEM_LEVEL:
        # WHEN 下的输入清单是前提，不是结果。
        return bool(unit.marker) or (
            bool(unit.source.requirement)
            and unit.source.requirement not in {"Purpose", "Requirements"}
            and (not unit.source.scenario or any(parent.level == _RESULT for parent in parents))
        )
    text = lines[unit.source.line - 1].strip()
    return unit.level == _RESULT or text.startswith((_REQUIREMENT, _SCENARIO)) or bool(_APPENDIX.match(text))


def load_catalog(root: Path) -> Catalog:
    review = _Review({}, [], [], set(), set())
    revision = sha256()
    paths = sorted(folder / "spec.md" for folder in (root / "openspec" / "specs").glob("*") if folder.is_dir())
    if not paths:
        review.issues.append("missing-specs")
    for path in paths:
        domain = path.parent.name
        if not path.is_file():
            review.issues.append(f"missing-specs:{domain}")
            continue
        content = path.read_bytes()
        revision.update(domain.encode() + b"\0" + sha256(content).digest())
        before = review.requirements
        review.scan(domain, content.decode("utf-8-sig").splitlines())
        if b"\0" in content or review.requirements == before:
            review.issues.append(f"invalid-specs:{domain}")
    return Catalog(
        review.resolve(),
        tuple(review.unclassified),
        tuple(review.issues),
        revision.hexdigest(),
        review.requirements,
        review.scenarios,
        len(paths),
    )


def _problems(flow: Flow, catalog: Catalog) -> Iterator[str]:
    if not flow.checks:
        yield "empty-flow"
        return
    has_special = False
    for check, digest in flow.checks.items():
        key, separator, variant = check.partition("#")
        condition = catalog.conditions.get(key)
        if not condition:
            yield "orphan-check"
            continue
        if (variant if separator else "default") not in condition.variants or variant == "default":
            yield f"invalid-variant:{key}"
        if digest != condition.digest:
            yield f"stale-check:{key}"
        if flow.special and "special" in condition.methods:
            has_special = True
        elif "e2e" not in condition.methods:
            yield f"wrong-method:{key}"
    if flow.special and not has_special:
        yield "missing-special-condition"


def build_plan(
    catalog: Catalog,
    flows: tuple[Flow, ...],
    *,
    domain: str | None = None,
    key: str | None = None,
    special: bool = False,
) -> Plan:
    method = "special" if special else "e2e"
    selected = frozenset(
        item.key
        for item in catalog.conditions.values()
        if method in item.methods
        and (domain is None or item.source.domain == domain)
        and (key is None or item.key == key)
    )
    issues: list[str] = []
    available: list[Flow] = []
    scheduled: list[Flow] = []
    counts = Counter(flow.nodeid for flow in flows)
    for number, flow in enumerate(flows, 1):
        before = len(issues)
        if counts[flow.nodeid] > 1:
            issues.append(f"duplicate-flow:{number}")
        issues.extend(f"{problem}:{number}" for problem in _problems(flow, catalog))
        if len(issues) != before:
            continue
        available.append(flow)
        if flow.special == special and any(check.partition("#")[0] in selected for check in flow.checks):
            scheduled.append(flow)
    if not selected:
        issues.append("empty-selection")
    elif not scheduled:
        issues.append("no-runnable-flow")
    return Plan(catalog, selected, tuple(scheduled), tuple(available), tuple(issues), special=special)
