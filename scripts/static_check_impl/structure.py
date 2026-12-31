"""static_check 结构与配置检查：清单、规则、UI 回调、词法、SQL、Shell 与 PS1 BOM（自 static_check.py 搬移）."""

from __future__ import annotations

import re
import shutil
import sqlite3
import subprocess
from collections import Counter
from typing import TYPE_CHECKING

import defusedxml.ElementTree

from scripts.static_check_impl.common import (
    ASCII_LIMIT,
    BASH_COMMAND_NOT_FOUND,
    MIN_CHOICE_COUNT,
    ROOT,
    SkippedError,
    is_obj_list,
    is_str,
    is_str_obj_map,
    manifest_targets,
    mask_rust_comments,
    parse_json,
    parse_toml,
    product_sources,
    read_text,
)
from scripts.ut_impl.workspace import BACKGROUND, DESKTOP_MAIN, PACKAGES, workspace_metadata

if TYPE_CHECKING:
    from collections.abc import Callable, Iterator
    from pathlib import Path

# 清单来源函数定义在入口 static_check.py，由入口在导入后注入本属性。
project_manifests: Callable[[], list[Path]]


def manifests() -> str:
    paths = project_manifests()  # noqa: F821  # 定义在入口 static_check.py，由入口导入后注入本模块属性。
    for path in paths:
        cargo_value: object = parse_toml(read_text(path))
        if not is_str_obj_map(cargo_value):
            detail = f"{path.relative_to(ROOT)} 顶层必须是表"
            raise AssertionError(detail)
        if path == ROOT / "Cargo.toml":
            if not is_obj_list(cargo_value.get("bin")):
                detail = "Cargo.toml 的 bin 必须是数组"
                raise AssertionError(detail)
            workspace = cargo_value.get("workspace")
            if not is_str_obj_map(workspace):
                detail = "Cargo.toml 的 workspace 必须是表"
                raise AssertionError(detail)
            default_members = workspace.get("default-members")
            if not is_obj_list(default_members) or len(default_members) != len(PACKAGES) - 2:
                detail = f"default-members 必须完整覆盖根与生产包，仅排除后台和截图核心：{default_members}"
                raise AssertionError(detail)
        manifest_targets(path, cargo_value)
    cargo = shutil.which("cargo")
    if cargo is None:
        detail = "缺少 cargo，工作区实际目标和独立清单未核对"
        raise SkippedError(detail)
    _ = workspace_metadata(cargo, ROOT)
    return f"{len(paths)} 份产品 Cargo 清单与工作区成员、默认成员和程序目标一致；声明的源码与构建路径在场。"


def _slint_dependency(path: str, *, workspace: bool) -> dict[str, object]:
    config = parse_toml(read_text(ROOT / path))
    if workspace and is_str_obj_map(config):
        config = config.get("workspace")
    dependencies = config.get("dependencies") if is_str_obj_map(config) else None
    slint = dependencies.get("slint") if is_str_obj_map(dependencies) else None
    if not is_str_obj_map(slint):
        detail = f"{path} 缺少 Slint 依赖配置"
        raise AssertionError(detail)
    return slint


def software_rendering() -> str:
    background = (BACKGROUND / "Cargo.toml").as_posix()
    shared = _slint_dependency("Cargo.toml", workspace=True)
    common = shared.get("features")
    if shared.get("default-features") is not False or not is_obj_list(common) or "renderer-software" not in common:
        detail = "工作区 Slint 必须关闭默认 features 并启用软件渲染"
        raise AssertionError(detail)
    for path in ("Cargo.toml", background, "crates/gui/Cargo.toml", "crates/ui/Cargo.toml"):
        dep = _slint_dependency(path, workspace=False)
        extra = dep.get("features", [])
        if (
            dep.get("workspace") is not True
            or dep.get("default-features", False) is not False
            or not is_obj_list(extra)
        ):
            detail = f"{path} 必须继承工作区 Slint 且不得启用默认 features"
            raise AssertionError(detail)
        renderers = {feature for feature in (*common, *extra) if is_str(feature) and feature.startswith("renderer-")}
        if renderers != {"renderer-software"}:
            detail = f"{path} 的 Slint 只能启用软件渲染器：{sorted(renderers)}"
            raise AssertionError(detail)
    manifest = defusedxml.ElementTree.parse(ROOT / "resources/windows.manifest")
    dpi = manifest.find(".//{http://schemas.microsoft.com/SMI/2016/WindowsSettings}dpiAwareness")
    if dpi is None or dpi.text != "PerMonitorV2":
        detail = "Windows 共用 manifest 缺少 PerMonitorV2 DPI 声明"
        raise AssertionError(detail)
    if "SLINT_BACKEND=winit-software" not in read_text(ROOT / "scripts/launch-software.cmd"):
        detail = "软件启动入口必须请求 winit-software"
        raise AssertionError(detail)
    return "前台及背景窗口声明仅使用软件渲染，共用 PerMonitorV2 DPI manifest。"


def _rules_rows() -> list[dict[str, object]]:
    rules_value: object = parse_json(read_text(ROOT / "resources/rules.json"))
    if not is_obj_list(rules_value):
        detail = "resources/rules.json 顶层必须是数组"
        raise AssertionError(detail)
    rows: list[dict[str, object]] = []
    for item in rules_value:
        if not is_str_obj_map(item):
            detail = "resources/rules.json 的规则项必须是对象"
            raise AssertionError(detail)
        rows.append(item)
    return rows


def _choice_values(choices: list[object]) -> list[str]:
    if len(choices) < MIN_CHOICE_COUNT:
        raise AssertionError
    values: list[str] = []
    for choice in choices:
        if not is_obj_list(choice):
            detail = "resources/rules.json 的 choice 项必须是列表"
            raise AssertionError(detail)
        first = choice[0]
        if not is_str(first):
            detail = "resources/rules.json 的 choice 首项必须是字符串"
            raise AssertionError(detail)
        values.append(first)
    if len(values) != len(set(values)):
        raise AssertionError
    return values


def _expected_enum_values(ty: str, config: str) -> set[str]:
    enum_match = re.search("pub enum " + ty + r"\s*\{(.*?)\}", config, re.DOTALL)
    if enum_match is None:
        detail = f"找不到配置枚举 {ty}"
        raise AssertionError(detail)
    return {re.sub(r"(?<!^)(?=[A-Z])", "_", v.strip()).lower() for v in enum_match.group(1).split(",") if v.strip()}


def _check_rule_choices(row: dict[str, object], ty: str, config: str) -> None:
    choices = row["choices"]
    if not is_obj_list(choices):
        detail = "resources/rules.json 的 choices 必须是数组"
        raise AssertionError(detail)
    values = _choice_values(choices)
    if ty != "String":
        expected = _expected_enum_values(ty, config)
        if set(values) != expected:
            raise AssertionError((row["key"], values, expected))


def _check_rule_row(row: dict[str, object], fields: dict[str, str], config: str) -> None:
    if not (row["title"] and row["hint"]):
        raise AssertionError
    key_value = row["key"]
    if not is_str(key_value):
        detail = "resources/rules.json 的 key 必须是字符串"
        raise AssertionError(detail)
    ty = fields[key_value]
    if ty == "bool" and row["kind"] != "bool":
        raise AssertionError
    if ty in ("usize", "u64", "u32") and row["kind"] != "number":
        raise AssertionError
    if row["kind"] == "choice":
        _check_rule_choices(row, ty, config)


def config_schema() -> str:
    config = read_text(ROOT / "crates/file-core/src/config.rs")
    match = re.search(r"pub struct Config\s*\{(.*?)\n\}", config, re.DOTALL)
    if match is None:
        detail = "crates/file-core/src/config.rs 中找不到 pub struct Config 定义"
        raise AssertionError(detail)
    fields = dict(re.findall(r"pub\s+(\w+)\s*:\s*([\w:]+)", match.group(1)))
    rows = _rules_rows()
    keys = [row["key"] for row in rows]
    if len(keys) != len(set(keys)):
        raise AssertionError
    # 有意不进规则表的配置字段：theme 已挪到「关于」页；detect_type 是合并行的
    # 影子键（「修正扩展名」一行驱动两个细粒度字段），引擎 / 旧任务库仍读原值。
    # 去重三类（同名/副本名/不同名同内容）按 R-04 是独立规则行，不在此列。
    hidden = {"theme", "detect_type"}
    if set(fields) != set(keys) | hidden:
        raise AssertionError((set(fields) - set(keys) - hidden, set(keys) - set(fields)))
    for row in rows:
        _check_rule_row(row, fields, config)
    return f"{len(rows)} UI settings match serialized Config fields ({len(hidden)} engine-only) and enum values."


def ui_callbacks() -> str:
    ui = read_text(ROOT / "ui/app.slint")
    # GUI 组装层在真实 gui crate；bin main.rs 只是薄壳入口。
    desktop = ROOT / DESKTOP_MAIN
    rs = "\n".join(read_text(path) for path in [desktop, *sorted(ROOT.glob("crates/gui/src/**/*.rs"))])
    # 只有导出组件（窗口）上的回调是应用级 API；组件内部的回调在 .slint 内部接线。
    text = ui[ui.index("export component AppWindow inherits StyledWindow") :]
    depth = 0
    end = len(text)
    for index, char in enumerate(text):
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
            if depth == 0:
                end = index
                break
    callback_names: list[str] = re.findall(r"callback\s+([\w-]+)\(", text[:end])
    declared = {name.replace("-", "_") for name in callback_names}
    handler_names: list[str] = re.findall(r"ui\.on_(\w+)\(", rs)
    wired = set(handler_names)
    if declared != wired:
        raise AssertionError({"missing_handlers": sorted(declared - wired), "extra_handlers": sorted(wired - declared)})
    return f"{len(declared)} declared window callbacks have Rust handlers."


def tool_page_routes() -> str:
    # Rust 的穷尽匹配保证每个 Tool 有映射；这里核对映射未合并或悬空。
    registry = mask_rust_comments(read_text(ROOT / "crates/gui/src/registry.rs"))
    page_keys = re.findall(r"\bTool::\w+\s*=>\s*PageKey::(\w+)", registry)
    tool_pages = [re.sub(r"(?<!^)(?=[A-Z])", "-", key).lower() for key in page_keys]
    app = read_text(ROOT / "ui/app.slint")
    installed = Counter(
        re.findall(
            r"\bif\s+root\.active-page\s*==\s*PageKey\.([\w-]+)\s*:\s*(?:[\w-]+\s*:=\s*)?\w+Page\s*\{",
            app,
        )
    )
    expected = Counter({key: 1 for key in (*tool_pages, "settings", "about")})
    duplicates = sorted(key for key, count in Counter(tool_pages).items() if count != 1 or key in {"settings", "about"})
    if not tool_pages or duplicates or expected != installed:
        detail = (
            f"Slint 页面路由必须与工具映射一一对应：重复映射 {duplicates}，"
            f"挂载缺少 {dict(expected - installed)}，多出 {dict(installed - expected)}"
        )
        raise AssertionError(detail)
    return f"{len(tool_pages)} 个工具各挂载一个页面，设置与关于独立于工具导航。"


def check_delimiters(path: Path, text: str, stack: list[str]) -> None:
    for ch in text:
        if ch in "([{":
            stack.append(ch)
        elif ch in ")]}" and not (stack and "([{".index(stack.pop()) == ")]}".index(ch)):
            raise AssertionError(str(path.relative_to(ROOT)))


def _statement_params(raw: str) -> int:
    params = 0
    next_index = 0
    for placeholder in re.finditer(r"\?(\d*)", raw):
        if placeholder.group(1):
            index = int(placeholder.group(1))
            next_index = max(next_index, index)
        else:
            next_index += 1
            index = next_index
        params = max(params, index)
    return params


def _history_schema(fixture: Path) -> sqlite3.Connection:
    # WF-03：使用单测中的合成表，不打开本机历史库。
    ddl = re.search(r"\bCREATE TABLE RecordTab\s*\([^;]+\);", read_text(fixture))
    if ddl is None:
        detail = f"{fixture.relative_to(ROOT)}: 找不到 RecordTab 的合成表结构"
        raise AssertionError(detail)
    db = sqlite3.connect(":memory:")
    _ = db.executescript(ddl.group())
    return db


def _statements(source: str, file_columns: str) -> Iterator[tuple[int, str]]:
    for match in re.finditer(r'"((?:[^"\\]|\\.)*)"', source, re.DOTALL):
        raw = match.group(1)
        # Rust 续行会吞掉换行及后续缩进，不额外插入空格；成对反斜杠不是续行。
        if "\\\n" in raw or "\\\r\n" in raw:
            raw = re.sub(r"\\\\|\\\r?\n[ \t\r\n]*", lambda m: m.group() if m.group() == "\\\\" else "", raw)
        # 裸 INSERT / DELETE 等键名不构成 SQL，需有实际语句的后续内容。
        if not re.match(r"^(SELECT|UPDATE|INSERT|DELETE)\s+\S", raw):
            continue
        raw = raw.replace("{FILE_COLUMNS}", file_columns)
        raw = raw.replace("{key_expr}", "name")
        raw = raw.replace("{filter}", "active=1 AND name=?1 AND size=?2")
        if "{" in raw or "}" in raw or ";" in raw:
            continue
        yield match.start(), raw.replace('\\"', '"')


def _cache_statement_db(database: sqlite3.Connection, source: str, offset: int) -> sqlite3.Connection:
    # 缓存单测在已有库上另建表；只应用本用例在待检语句之前的实际夹具 DDL。
    start = source.rfind("#[test]", 0, offset)
    if start < 0:
        return database
    target = database
    for ddl in re.compile(r"\bCREATE TABLE \w+\s*\([^;]+\);").finditer(source, start, offset):
        if target is database:
            target = sqlite3.connect(":memory:")
            database.backup(target)
        _ = target.execute(ddl.group())
    return target


def sql_syntax() -> str:
    conn = sqlite3.connect(":memory:")
    _ = conn.executescript(read_text(ROOT / "crates/file-core/src/schema.sql"))
    # XB-18：直接读取产品使用的应用配置 schema，避免检查器另造一份表定义。
    _ = conn.executescript(read_text(ROOT / "crates/foundation/src/app_settings.sql"))
    # ST-01：定时任务 DML 使用产品实际 schema，不另造表定义。
    scheduled = ROOT / "crates/scheduled-tasks/src"
    task_schema = read_text(scheduled / "schema.sql")
    _ = conn.executescript(task_schema)
    # ST-06：仅升级查询与历史夹具使用旧预置表，普通语句仍按当前表结构校验。
    legacy_tasks = sqlite3.connect(":memory:")
    _ = legacy_tasks.executescript(task_schema)
    _ = legacy_tasks.executescript(read_text(scheduled / "storage/legacy_refresh.sql"))
    # MB-07：使用实际预约状态表验证后台及界面访问的 SQL。
    _ = conn.executescript(read_text(ROOT / "crates/meeting-booking/src/schema.sql"))
    # 共享设置、中心账本与本机上报状态分库校验，不与文件引擎的 metadata 表混用。
    sharing = ROOT / "crates/codeagent/src/sharing"
    service = sharing / "service.rs"
    settings = sqlite3.connect(":memory:")
    ledger = sqlite3.connect(":memory:")
    _ = settings.executescript(read_text(sharing / "settings.sql"))
    schema = read_text(sharing / "ledger.sql")
    _ = ledger.executescript(read_text(sharing / "allowlist.sql"))
    _ = ledger.executescript(schema)
    usage = sharing / "software_usage"
    _ = ledger.executescript(read_text(usage / "center.sql"))
    attempts = sqlite3.connect(":memory:")
    _ = attempts.executescript(read_text(usage / "attempts.sql"))
    # 旧记录、迁移中的工号映射和新账本各自使用对应阶段的表结构。
    legacy = sqlite3.connect(":memory:")
    migration = sqlite3.connect(":memory:")
    ledger_dir = sharing / "ledger"
    pending = sqlite3.connect(":memory:")
    _ = pending.executescript(read_text(ledger_dir / "pending.sql"))
    legacy_schema = read_text(ledger_dir / "legacy.sql")
    _ = legacy.executescript(legacy_schema)
    _ = migration.executescript(legacy_schema)
    _ = migration.executescript(read_text(ledger_dir / "migrate_prepare.sql"))
    _ = migration.executescript(schema)
    # WF-03：WeLink 是外部数据库；用现有的合成夹具校验，不打开本机历史库。
    welink_src = ROOT / "crates/welink-forwarding/src"
    history_path = welink_src / "history.rs"
    fixture = welink_src / "history/tests.rs"
    history_db = _history_schema(fixture)
    _ = conn.executescript("""CREATE TEMP TABLE duplicate_order(seq INTEGER,id INTEGER);
        CREATE TEMP TABLE empty_order(seq INTEGER,rel TEXT);
        CREATE TEMP TABLE empty_will(rel TEXT PRIMARY KEY);
        CREATE TEMP TABLE stay_parents(parent TEXT);
        CREATE TEMP TABLE dir_children(parent TEXT,rel TEXT);
        CREATE TEMP TABLE hash_candidates(id INTEGER PRIMARY KEY);
        CREATE TEMP TABLE scan_taint(rel TEXT PRIMARY KEY);
        CREATE TEMP TABLE git_roots(rel TEXT PRIMARY KEY);
        CREATE TEMP TABLE tainted_will(rel TEXT PRIMARY KEY);
        CREATE TEMP TABLE organizer_created_dirs(rel TEXT PRIMARY KEY);
        CREATE TEMP TABLE doomed_sources(rel TEXT PRIMARY KEY);
        CREATE TABLE hash_cache(identity TEXT NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
            hash TEXT NOT NULL, updated INTEGER NOT NULL, PRIMARY KEY(identity,size,mtime));""")
    file_columns = "id,rel,name,normal,size,mtime,identity,links,hash,cleanable"
    statements: set[str] = set()
    cache_path = ROOT / "crates/file-core/src/hash_cache.rs"
    # 所有第一方程序与业务库的源码均纳入，仍按数据库所有者选择 schema。
    for path in sorted(product_sources(ROOT)):
        database = conn
        if path == ledger_dir / "legacy_fixture.rs":
            database = legacy
        elif path == ledger_dir / "migration.rs":
            database = migration
        elif path.is_relative_to(sharing):
            module = path.relative_to(sharing).parts[0].removesuffix(".rs")
            database = ledger if module in {"ledger", "allowlist", "http", "software_usage"} else settings
        elif path in (history_path, fixture, welink_src / "service/forwarding_tests.rs"):
            database = history_db
        source = read_text(path)
        for offset, raw in _statements(source, file_columns):
            params = _statement_params(raw)
            target = database
            if path == cache_path:
                target = _cache_statement_db(database, source, offset)
            if re.search(r"\b(?:FROM|INTO|UPDATE|JOIN)\s+codeagent_refresh\b", raw):
                target = legacy_tasks
            # 同一文件里的测试可能使用另一份数据库夹具。
            if path.is_relative_to(sharing / "scheduler") and re.search(r"\bFROM\s+probe_usage\b", raw):
                target = ledger
            if path == service and re.search(r"\b(?:FROM|INTO|UPDATE|JOIN)\s+allowed_accounts\b", raw):
                target = ledger
            if path == sharing / "http/connection_tests.rs" and re.search(r"\bFROM\s+settings\b", raw):
                target = settings
            if re.search(r"\b(?:FROM|INTO|UPDATE|JOIN)\s+software_usage_attempts\b", raw):
                target = attempts
            if re.search(r"\b(?:FROM|INTO|UPDATE|JOIN)\s+pending\b", raw):
                target = pending
            try:
                _ = target.execute("EXPLAIN " + raw, [None] * params)
            except sqlite3.Error as exc:
                line = source.count("\n", 0, offset) + 1
                detail = f"{path.relative_to(ROOT)}:{line}: {exc}"
                raise AssertionError(detail) from exc
            statements.add(raw)
    _ = migration.executescript(read_text(ledger_dir / "migrate.sql"))
    return (
        f"SQLite schema and {len(statements)} concrete DML statements prepare successfully "
        "against empty schema; no organizer application executed."
    )


def shell_syntax() -> str:
    # 平台范围按合同 P-07 仅 Windows：scripts/ 下可能没有 .sh；有则逐个 bash -n 校验。
    scripts = sorted((ROOT / "scripts").rglob("*.sh"))
    if not scripts:
        return "no shell scripts under scripts/; nothing to check"
    bash = shutil.which("bash")
    if not bash:
        message = "bash not found; bash -n and PowerShell syntax checks run in the Windows CI job."
        raise SkippedError(message)
    for script in scripts:
        done = subprocess.run([bash, "-n", str(script)], capture_output=True, text=True, check=False)
        if done.returncode != 0 and (
            "not found" in (done.stderr or "").lower() or done.returncode == BASH_COMMAND_NOT_FOUND
        ):
            message = "bash launcher is unavailable on this host; bash -n runs in the Windows CI job."
            raise SkippedError(message)
        if done.returncode != 0:
            message = f"{script}: {done.stderr}"
            raise AssertionError(message)
    names = ", ".join(path.name for path in scripts)
    return (
        f"bash -n passed for {len(scripts)} shell script(s) ({names}); "
        "PowerShell syntax check is defined in Windows CI."
    )


def ps1_utf8_bom() -> str:
    # 反证（2026-09-19，run 35430517207 与 zh-CN 本机）：Windows PowerShell 5.1 对无 BOM 的
    # .ps1 按 ANSI 代码页解码，在 cp936/cp932 等多字节代码页下中文注释会吞掉后续换行
    # （fetch-7zip.ps1 实测 83 行→81 行），把下一行代码并进注释而静默失效——该文件的
    # `$previousEap = $ErrorActionPreference` 即如此丢失，finally 引用未赋值变量报错；
    # CI 的 en-US/cp1252 是单字节代码页，不吞换行，故 CI 绿色掩盖了此缺陷。
    # 带 BOM 后 PowerShell 5.1 一律按 UTF-8 解码，与文件实际编码一致；
    # 纯 ASCII 文件不在此列：其字节在 ANSI 与 UTF-8 下解码结果相同，本就不受该缺陷影响。
    scripts = sorted((ROOT / "scripts").rglob("*.ps1"))
    missing: list[str] = []
    for path in scripts:
        raw = path.read_bytes()
        if raw.startswith(b"\xef\xbb\xbf") or all(byte < ASCII_LIMIT for byte in raw):
            continue
        missing.append(path.name)
    if missing:
        detail = f"scripts/*.ps1 含非 ASCII 内容时必须带 UTF-8 BOM（否则多字节 ANSI 代码页下会被误解码）：{missing}"
        raise AssertionError(detail)
    return f"{len(scripts)} 个 .ps1 均带 UTF-8 BOM 或为纯 ASCII；PowerShell 5.1 解码不受 ANSI 代码页影响。"
