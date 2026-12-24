"""独立于 Cargo 的产品包清单，供 UT 和静态检查核对，而非从工作区反推。"""

from __future__ import annotations

import json
import subprocess
from pathlib import Path
from typing import TypedDict, cast


class Target(TypedDict):
    name: str
    kind: list[str]
    src_path: str


class Package(TypedDict):
    name: str
    manifest_path: str
    id: str
    targets: list[Target]


class Metadata(TypedDict):
    packages: list[Package]
    workspace_members: list[str]
    workspace_default_members: list[str]
    target_directory: str


# 20 个常规库，含独立的 Slint 生成包；视觉传输由 Windows UT 共享覆盖；截图核心沿用其独立包名。
CRATES = (
    "foundation",
    "file-core",
    "file-server",
    "recursive-extract",
    "directory-organizer",
    "md-tools",
    "git-tools",
    "xberg",
    "assets",
    "markdown",
    "codeagent",
    "scheduled-tasks",
    "meeting-booking",
    "system-pressure",
    "cross-clipboard",
    "welink-forwarding",
    "red-zone-clipboard",
    "visual-transfer",
    "ui",
    "gui",
)


DESKTOP_MAIN = Path("apps/desktop/main.rs")
BACKGROUND = Path("apps/background")
BACKGROUND_BIN = "jchtools-background"
CLI = Path("apps/jchocr")
PACKAGES = {
    Path("Cargo.toml"): "jchtools",
    **{Path(f"crates/{crate}/Cargo.toml"): f"jchtools-{crate}" for crate in CRATES},
    BACKGROUND / "Cargo.toml": BACKGROUND_BIN,
    CLI / "Cargo.toml": "jchocr",
    Path("crates/screenshot/Cargo.toml"): "snap-ocr-core",
}
BIN_SOURCES = {
    "JchTools": DESKTOP_MAIN,
    BACKGROUND_BIN: BACKGROUND / "src/main.rs",
    "jchocr": CLI / "src/bin/jchocr.rs",
}
SOURCE_ROOTS = {
    name: DESKTOP_MAIN.parent if manifest.parent == Path(".") else manifest.parent / "src"
    for manifest, name in PACKAGES.items()
}
LIB_SOURCES = {name: source / "lib.rs" for name, source in SOURCE_ROOTS.items() if name != "jchtools"}
BUILD_SCRIPTS = (
    Path("build.rs"),
    Path("crates/file-core/build.rs"),
    Path("crates/assets/build.rs"),
    Path("crates/ui/build.rs"),
    BACKGROUND / "build.rs",
)


def project_manifests(root: Path) -> list[Path]:
    leftover = [area for area in ("src", "optional", "crates/jchocr") if (root / area).exists()]
    if leftover:
        detail = f"发现已经迁出的旧产品目录：{leftover}"
        raise ValueError(detail)
    manifests = {
        path.relative_to(root)
        for area in ("apps", "crates")
        for path in (root / area).rglob("Cargo.toml")
        if path.is_file()
    }
    if (root / "Cargo.toml").is_file():
        manifests.add(Path("Cargo.toml"))
    missing = sorted(path.as_posix() for path in PACKAGES.keys() - manifests)
    extra = sorted(path.as_posix() for path in manifests - PACKAGES.keys())
    if missing or extra:
        detail = f"产品包清单与目录不一致：缺少 {missing}，多出 {extra}"
        raise ValueError(detail)
    required = {*BIN_SOURCES.values(), *LIB_SOURCES.values(), *BUILD_SCRIPTS}
    missing_sources = sorted(path.as_posix() for path in required if not (root / path).is_file())
    if missing_sources:
        detail = f"产品入口或构建脚本缺失：{missing_sources}"
        raise ValueError(detail)
    return sorted(root / path for path in manifests)


def workspace_metadata(cargo: str, root: Path) -> Metadata:
    result = subprocess.check_output(
        [cargo, "metadata", "--no-deps", "--format-version=1", "--frozen"],
        cwd=root,
    )
    metadata = cast("Metadata", json.loads(result))
    packages = metadata["packages"]
    registered = {root / path: name for path, name in PACKAGES.items()}
    actual = {Path(package["manifest_path"]): package["name"] for package in packages}
    ids = {package["id"] for package in packages}
    members = set(metadata["workspace_members"])
    if registered != actual or len(packages) != len(registered) or len(packages) != len(ids) or ids != members:
        detail = (
            "Cargo 工作区与独立产品清单不一致："
            f"缺少 {sorted(registered.items() - actual.items())}，"
            f"多出 {sorted(actual.items() - registered.items())}，"
            f"成员差异 {sorted(ids ^ members)}，预期 {len(registered)} 包，Cargo 报告 {len(packages)} 包"
        )
        raise ValueError(detail)
    excluded = {BACKGROUND_BIN, "snap-ocr-core"}
    defaults = {package["id"] for package in packages if package["name"] not in excluded}
    if defaults != set(metadata["workspace_default_members"]):
        detail = "Cargo 默认成员必须包含前台、命令和公共库，仅排除后台与截图核心"
        raise ValueError(detail)

    bins = [
        (package["name"], target["name"], Path(target["src_path"]))
        for package in packages
        for target in package["targets"]
        if "bin" in target["kind"]
    ]
    expected_bins = {
        ("jchtools" if name == "JchTools" else name, name, root / source)
        for name, source in BIN_SOURCES.items()
    }
    if set(bins) != expected_bins or len(bins) != len(expected_bins):
        detail = f"Cargo 二进制包归属、目标名或源码路径错误：{bins}"
        raise ValueError(detail)
    libraries = [
        (package["name"], target["name"], Path(target["src_path"]))
        for package in packages
        for target in package["targets"]
        if "lib" in target["kind"]
    ]
    expected_libs = {(name, name.replace("-", "_"), root / source) for name, source in LIB_SOURCES.items()}
    if set(libraries) != expected_libs or len(libraries) != len(expected_libs):
        detail = f"Cargo 库目标身份或源码路径与清单不一致：{sorted(expected_libs ^ set(libraries))}"
        raise ValueError(detail)
    return metadata
