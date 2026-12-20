"""独立于 Cargo 的产品包清单，供 UT 和静态检查核对，而非从工作区反推。"""

from __future__ import annotations

import json
import subprocess
from dataclasses import dataclass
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


# 两种完整布局共用的 18 个库；含独立的 Slint 生成包。
CRATES = (
    "foundation",
    "file-core",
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
    "ui",
    "gui",
)


@dataclass(frozen=True)
class Layout:
    desktop: str
    background: str
    background_bin: str
    cli: str
    screenshot: str
    absent_roots: tuple[str, ...]

    @property
    def packages(self) -> dict[Path, str]:
        return {
            Path("Cargo.toml"): "jchtools",
            **{Path(f"crates/{crate}/Cargo.toml"): f"jchtools-{crate}" for crate in CRATES},
            Path(self.background) / "Cargo.toml": self.background_bin,
            Path(self.cli) / "Cargo.toml": "jchocr",
            Path(self.screenshot) / "Cargo.toml": "snap-ocr-core",
        }

    @property
    def bin_sources(self) -> dict[str, str]:
        return {
            "JchTools": self.desktop,
            self.background_bin: f"{self.background}/src/main.rs",
            "jchocr": f"{self.cli}/src/bin/jchocr.rs",
        }

    @property
    def source_roots(self) -> dict[str, Path]:
        return {
            name: Path(self.desktop).parent if manifest.parent == Path(".") else manifest.parent / "src"
            for manifest, name in self.packages.items()
        }

    @property
    def build_scripts(self) -> tuple[str, ...]:
        return (
            "build.rs",
            "crates/file-core/build.rs",
            "crates/assets/build.rs",
            "crates/ui/build.rs",
            f"{self.background}/build.rs",
        )


LEGACY_LAYOUT = Layout(
    "src/main.rs",
    "optional/snap-ocr-worker",
    "snap-ocr-worker",
    "crates/jchocr",
    "optional/snap-ocr-core",
    ("apps", "crates/screenshot"),
)
WORKSPACE_LAYOUT = Layout(
    "apps/desktop/main.rs",
    "apps/background",
    "jchtools-background",
    "apps/jchocr",
    "crates/screenshot",
    ("src", "optional", "crates/jchocr"),
)


def product_layout(root: Path) -> Layout:
    manifests = {
        Path("Cargo.toml"),
        *(
            path.relative_to(root)
            for area in ("apps", "crates", "optional")
            for path in (root / area).rglob("Cargo.toml")
            if path.is_file()
        ),
    }
    mismatches: dict[str, list[str]] = {}
    for layout in (LEGACY_LAYOUT, WORKSPACE_LAYOUT):
        mismatch = manifests ^ layout.packages.keys()
        if mismatch:
            mismatches[layout.desktop] = sorted(path.as_posix() for path in mismatch)
            continue
        leftover = [area for area in layout.absent_roots if (root / area).exists()]
        if leftover:
            detail = f"产品目录混用了新旧布局：{leftover}"
            raise ValueError(detail)
        required = {
            "Cargo.toml",
            *layout.bin_sources.values(),
            *layout.build_scripts,
            *(f"crates/{crate}/src/lib.rs" for crate in CRATES),
            *(f"{package}/src/lib.rs" for package in (layout.background, layout.cli, layout.screenshot)),
        }
        missing = sorted(path for path in required if not (root / path).is_file())
        if missing:
            detail = f"产品入口或构建脚本缺失：{missing}"
            raise ValueError(detail)
        return layout
    detail = f"产品包清单不匹配任一完整布局（缺少或多出）：{mismatches}"
    raise ValueError(detail)


def workspace_metadata(cargo: str, root: Path, layout: Layout) -> Metadata:
    result = subprocess.check_output(
        [cargo, "metadata", "--no-deps", "--format-version=1", "--frozen"],
        cwd=root,
    )
    metadata = cast("Metadata", json.loads(result))
    packages = metadata["packages"]
    registered = {root / path: name for path, name in layout.packages.items()}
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
    excluded = {layout.background_bin, "snap-ocr-core"}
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
        for name, source in layout.bin_sources.items()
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
    expected_libs = {
        (name, name.replace("-", "_"), root / source / "lib.rs")
        for name, source in layout.source_roots.items()
        if name != "jchtools"
    }
    if set(libraries) != expected_libs or len(libraries) != len(expected_libs):
        detail = f"Cargo 库目标身份或源码路径与清单不一致：{sorted(expected_libs ^ set(libraries))}"
        raise ValueError(detail)
    return metadata
