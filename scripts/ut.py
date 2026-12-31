"""离线运行整个工作区的 Rust 单元测试，按包核算产品行覆盖率."""

import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
from collections import defaultdict
from concurrent.futures import Future, ThreadPoolExecutor, as_completed
from itertools import groupby
from pathlib import Path
from time import perf_counter
from typing import TypedDict, cast

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from scripts.ut_impl.evidence import verification
from scripts.ut_impl.workspace import BIN_SOURCES, SOURCE_ROOTS, Package, Target, project_manifests, workspace_metadata

ROOT = Path(__file__).resolve().parents[1]
MAX_WORKERS = 8


class Profile(TypedDict):
    test: bool


class Artifact(TypedDict):
    reason: str
    package_id: str
    executable: str | None
    profile: Profile
    target: Target
    filenames: list[str]
    linked_paths: list[str]


type Lines = dict[Path, set[int]]
type ProductTarget = tuple[str, str, str]


def product_kind(target: Target) -> str | None:
    return next((kind for kind in target["kind"] if kind in {"lib", "bin"}), None)


def executable(name: str) -> str:
    path = shutil.which(name)
    if not path:
        sys.exit(f"找不到 {name}")
    return path


def link_libraries(libs: list[str], paths: set[str], work: Path) -> str:
    # Windows 上 llvm-cov 不能直接读取 COFF 归档。完整链接所有库，保留无人调用的代码；
    # 该映像仅用来导出产品行号，不执行，也不进入交付包。
    image = work / "libraries.exe"
    args = [
        "-",
        "--edition=2021",
        "-Cinstrument-coverage",
        "-Ctarget-feature=+crt-static",
        "-o",
        str(image),
        *(f"-L{path}" for path in sorted(paths)),
    ]
    source = ["fn main() {}"]
    for index, lib in enumerate(libs):
        name = f"product{index}"
        args.extend(["--extern", f"{name}={lib}", f"-Clink-arg=/WHOLEARCHIVE:{lib}"])
        # rlib 中可能仅有元数据占位；同名 sidecar 提供完整元数据，链接仍使用整个 rlib。
        metadata = Path(lib).with_suffix(".rmeta")
        if metadata.is_file():
            args.extend(["--extern", f"{name}={metadata}"])
        source.append(f"extern crate {name};")
    # build-dir 可将每个依赖放到不同目录；响应文件避免超过 Windows 命令行长度上限。
    response = work / "libraries.rsp"
    _ = response.write_text("\n".join(args), encoding="utf-8")
    _ = subprocess.run([executable("rustc"), f"@{response}"], input=" ".join(source), text=True, check=True)
    return str(image)


def build(cargo: str, packages: list[Package], work: Path) -> tuple[list[str], list[str]]:
    command = [
        cargo,
        "build",
        "--tests",
        "--workspace",
        "--keep-going",
        "--lib",
        "--bins",
        "--frozen",
        "--features",
        "perf-tracing",
        "--message-format=json-render-diagnostics",
    ]
    products: list[str] = []
    libs: list[str] = []
    paths: set[str] = set()
    tests: list[str] = []
    package_names = {package["id"]: package["name"] for package in packages}
    expected = {
        (package["name"], kind, target["name"])
        for package in packages
        for target in package["targets"]
        if (kind := product_kind(target)) is not None
    }
    if missing := set(package_names.values()) - {name for name, _, _ in expected}:
        sys.exit(f"缺少可验证的工作区产品目标：{sorted(missing)}")
    built: set[ProductTarget] = set()
    tested: set[ProductTarget] = set()
    for line in subprocess.check_output(command, encoding="utf-8").splitlines():
        item = cast("Artifact", json.loads(line))
        if item["reason"] == "build-script-executed":
            paths.update(item["linked_paths"])
            continue
        if item["reason"] != "compiler-artifact":
            continue
        paths.update(
            f"dependency={Path(file).parent}" for file in item["filenames"] if file.endswith((".rlib", ".rmeta", ".dll"))
        )
        if item["package_id"] not in package_names:
            continue
        target = item["target"]
        kind = product_kind(target)
        if kind is None:
            continue
        key = package_names[item["package_id"]], kind, target["name"]
        exe = item["executable"]
        if item["profile"]["test"]:
            if exe:
                tested.add(key)
                tests.append(exe)
        elif exe:
            built.add(key)
            products.append(exe)
        elif files := [f for f in item["filenames"] if f.endswith(".rlib")]:
            built.add(key)
            libs.extend(files)
    if expected != built or expected != tested:
        sys.exit(f"工作区目标产物与清单不一致：产品 {sorted(expected ^ built)}，UT {sorted(expected ^ tested)}")
    products.append(link_libraries(libs, paths, work))
    return products, tests


def export(tools: Path, objects: list[str], profile: Path | None = None) -> Lines:
    # 分母只取非 cfg(test) 的编译结果，避免靠测试函数本身或夹具提高覆盖率。
    command = [
        tools / "llvm-cov.exe",
        "export",
        "--format=lcov",
        "--skip-functions",
        "--empty-profile" if profile is None else f"--instr-profile={profile}",
        objects[0],
        *(f"--object={obj}" for obj in objects[1:]),
    ]
    result: Lines = defaultdict(set)
    current = None
    for line in subprocess.check_output(command, encoding="utf-8").splitlines():
        if line.startswith("SF:"):
            path = ROOT / Path(line[3:])
            current = result[path] if path.is_relative_to(ROOT) and path.suffix == ".rs" else None
        elif current is not None and line.startswith("DA:"):
            number, count, *_ = line[3:].split(",")
            if profile is None or int(count) > 0:
                current.add(int(number))
    return result


def ranges(numbers: set[int]) -> str:
    parts: list[str] = []
    for _, group in groupby(enumerate(sorted(numbers)), lambda pair: pair[1] - pair[0]):
        first, *rest = (line for _, line in group)
        last = rest[-1] if rest else first
        parts.append(str(first) if first == last else f"{first}-{last}")
    return ",".join(parts)


def generated_ui_only(src: Path) -> bool:
    entry = src / "lib.rs"
    if any(path != entry for path in src.rglob("*.rs")):
        return False
    code: list[str] = []
    for line in entry.read_text(encoding="utf-8").splitlines():
        text = line.strip()
        if not text or text.startswith("//") or (text.startswith(("#[", "#![")) and text.endswith("]")):
            continue
        code.append(text)
    return code == ["slint::include_modules!();"]


def report(product: Lines, hits: Lines, directory: Path) -> bool:
    success = True
    missing = directory / "uncovered.txt"
    sources = sorted(SOURCE_ROOTS.items())
    product_lines = sorted(product.items())
    for binary, source in BIN_SOURCES.items():
        if not product.get(ROOT / source):
            print(f"{binary}: 缺少入口的产品覆盖行（{source}）", file=sys.stderr)
            success = False
    with missing.open("w", encoding="utf-8") as out:
        for name, source in sources:
            src = ROOT / source
            count = missed = 0
            for path, lines in product_lines:
                if not path.is_relative_to(src):
                    continue
                count += len(lines)
                if gap := lines - hits.get(path, set()):
                    missed += len(gap)
                    print(f"{path.relative_to(ROOT)}:{ranges(gap)}", file=out)
            if not count:
                if name == "jchtools-ui" and generated_ui_only(src):
                    print(f"{name}: N/A（仅生成的界面代码）")
                else:
                    print(f"{name}: 缺少产品覆盖率数据", file=sys.stderr)
                    success = False
                continue
            covered = count - missed
            print(f"{name}: {covered / count:.2%} ({covered}/{count})")
    print(f"未覆盖行：{missing}")
    return success


def test_environment(sandbox: Path, profile: Path) -> dict[str, str]:
    # 只传入 Windows 运行库需要的系统路径，不继承账号、令牌、代理及开发机的配置覆盖。
    env = {key: os.environ[key] for key in ("SYSTEMROOT", "WINDIR", "SYSTEMDRIVE") if key in os.environ}
    for key, name in (
        ("USERPROFILE", "home"),
        ("HOME", "home"),
        ("APPDATA", "roaming"),
        ("LOCALAPPDATA", "local"),
        ("TEMP", "temp"),
        ("TMP", "temp"),
    ):
        path = sandbox / name
        path.mkdir(exist_ok=True)
        env[key] = str(path)
    env["LLVM_PROFILE_FILE"] = str(profile)
    return env


def run_test(exe: str, raw: Path) -> subprocess.CompletedProcess[bytes]:
    # 文件夹具必须位于 Git 工作树外，否则产品的仓库保护会拒绝整理和解压。
    with tempfile.TemporaryDirectory(prefix="jch-ut-") as location:
        sandbox = Path(location)
        # 环境变量和 tracing 调用点缓存是进程全局的。只并行独立进程，不并行进程内用例。
        return subprocess.run(
            [exe, "--quiet", "--include-ignored", "--test-threads=1"],
            cwd=sandbox,
            env=test_environment(sandbox, raw),
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
        )


def run_tests(tests: list[str], work: Path) -> bool:
    workers = min(MAX_WORKERS, os.process_cpu_count() or 1, len(tests))
    print(f"UT：{len(tests)} 个测试程序，最多 {workers} 个并行，进程内串行", flush=True)
    started = perf_counter()
    success = True
    with ThreadPoolExecutor(max_workers=workers) as pool:
        jobs: dict[Future[subprocess.CompletedProcess[bytes]], tuple[str, Path]] = {}
        for index, exe in enumerate(tests):
            raw = work / f"{index}.profraw"
            jobs[pool.submit(run_test, exe, raw)] = (exe, raw)
        for job in as_completed(jobs):
            exe, raw = jobs[job]
            print(f"UT: {Path(exe).stem}", flush=True)
            try:
                result = job.result()
            except OSError as error:
                print(f"UT 执行失败：{exe}：{error}", file=sys.stderr)
                success = False
                continue
            # 由主线程整段输出，失败栈不会与其他程序交错。
            _ = sys.stdout.buffer.write(result.stdout)
            _ = sys.stdout.flush()
            if result.returncode or not raw.is_file() or not raw.stat().st_size:
                print(f"UT 失败或未产出计数：{exe} ({result.returncode})", file=sys.stderr)
                success = False
    print(f"UT 执行耗时：{perf_counter() - started:.2f} 秒（不含构建与覆盖率汇总）", flush=True)
    return success


def run() -> Path | None:
    os.environ["CARGO_NET_OFFLINE"] = "true"
    _ = project_manifests(ROOT)
    cargo = executable("cargo")
    meta = workspace_metadata(cargo, ROOT)
    rustc = executable("rustc")
    libdir = subprocess.check_output([rustc, "--print", "target-libdir"], text=True).strip()
    tools = Path(libdir).parent / "bin"
    if not all((tools / tool).is_file() for tool in ("llvm-cov.exe", "llvm-profdata.exe")):
        sys.exit("缺少 Rust LLVM 工具，请先运行 rustup component add llvm-tools-preview")
    # 与正常构建分离，禁止将插桩二进制带入发布或覆盖开发者的程序。
    target = Path(meta["target_directory"]) / "ut"
    target.mkdir(parents=True, exist_ok=True)
    source = ROOT / "scripts/ut_rustc.rs"
    wrapper = target / f"ut_rustc-{hashlib.sha256(source.read_bytes()).hexdigest()}.exe"
    os.environ["CARGO_TARGET_DIR"] = str(target)
    directory = Path(tempfile.mkdtemp(prefix="ut-", dir=ROOT / ".tmp"))
    with tempfile.TemporaryDirectory(dir=directory) as scratch:
        work = Path(scratch)
        if not wrapper.exists():
            # Cargo 目标目录可能与工作树跨卷，直接在目标卷独占暂存后原子发布。
            with tempfile.TemporaryDirectory(prefix="ut-wrapper-", dir=target) as staging:
                binary = Path(staging) / "ut_rustc.exe"
                _ = subprocess.run([rustc, "--edition=2021", source, "-o", binary], check=True)
                try:
                    _ = binary.rename(wrapper)
                except FileExistsError:
                    # 另一轮已经发布了相同版本的插桩工具，Windows 不允许覆盖运行中的文件。
                    if not wrapper.is_file():
                        raise
        os.environ["RUSTC_WORKSPACE_WRAPPER"] = str(wrapper)
        products, tests = build(cargo, meta["packages"], work)
        product = export(tools, products)
        if not run_tests(tests, work):
            print("本轮 UT 未全部通过，未汇总覆盖率。", file=sys.stderr)
            return None
        profile = work / "ut.profdata"
        _ = subprocess.run(
            [tools / "llvm-profdata.exe", "merge", "-sparse", *work.glob("*.profraw"), "-o", profile], check=True
        )
        if not report(product, export(tools, tests, profile), directory):
            return None
    result = directory / "ut.json"
    _ = result.write_text(
        json.dumps(
            {
                "kind": "ut",
                "status": "PASS",
                "packages": len(meta["packages"]),
                "test_programs": len(tests),
                "uncovered": "uncovered.txt",
            },
            indent=2,
        ) + "\n",
        encoding="utf-8",
    )
    print(f"UT 报告：{result}")
    return result


def main() -> int:
    # 重定向时 Windows 可能使用本地代码页；进度文案与 Rust 测试原始输出统一为 UTF-8。
    if isinstance(sys.stdout, io.TextIOWrapper):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    os.chdir(ROOT)
    with verification(ROOT, "ut") as evidence:
        evidence.report = run()
    return int(evidence.report is None)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"UT 未通过：{error}")
