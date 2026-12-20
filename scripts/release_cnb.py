"""发布工具共用的 CNB Maven 传输与匿名索引读取."""

from __future__ import annotations

import json
import os
import re
import subprocess
from dataclasses import dataclass, field
from typing import TYPE_CHECKING

from scripts.release_record import Digest, mapping, parse_json, require, text, version_key
from scripts.windows_network import https_environment, system_curl

if TYPE_CHECKING:
    from pathlib import Path

    from scripts.release_record import Journal


BASE = "https://maven.cnb.cool/jchanghong/maven/-/packages/com/jchtools"
SNAPSHOT = "1.0.0-SNAPSHOT"
STAMP = "20260101.000000"
SNAPSHOT_VALUE = f"1.0.0-{STAMP}-1"
INDEX_FILE = f"stable-index/{SNAPSHOT}/stable-index-{SNAPSHOT_VALUE}.json"
DEBUG_FILE = f"latest/{SNAPSHOT}/latest-{SNAPSHOT_VALUE}.exe"
MAX_INDEX_BYTES = 16 * 1024
HTTP_OK = 200
HTTP_NOT_FOUND = 404
CURL = (
    "-q", "--ssl-revoke-best-effort", "--silent", "--show-error", "--proto", "=https",
    "--connect-timeout", "30", "--speed-limit", "1", "--speed-time", "120",
)
SECRETS = {"CNB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"}
NO_SECRETS: frozenset[str] = frozenset()
STRONG_ETAG = re.compile(r'"[\x21\x23-\x7e]*"')
INDEX_FIELDS = {"schema", "channel", "platform", "version", "artifact", "size", "sha256"}


def child_environment(*, keep: frozenset[str] = NO_SECRETS) -> dict[str, str]:
    excluded = SECRETS - keep
    return {key: os.environ[key] for key in os.environ if key.upper() not in excluded}


def group_id(verify_group: str | None) -> str:
    return "com.jchtools" if verify_group is None else f"com.jchtools.{verify_group}"


@dataclass(frozen=True)
class Maven:
    verify_group: str | None = None
    auth: bytes = field(default=b"", repr=False)
    journal: Journal | None = None
    curl: str = field(default_factory=system_curl)

    @property
    def base(self) -> str:
        return BASE if self.verify_group is None else f"{BASE}/{self.verify_group}"

    @property
    def group(self) -> str:
        return group_id(self.verify_group)

    def request(self, coordinate: str, output: str, *options: str, auth: bytes | None = None) -> int:
        # 禁用 curl 用户配置及跳转；认证只用于固定坐标的上传。
        url = f"{self.base}/{coordinate}"
        method = "HEAD" if "--head" in options else "PUT" if auth is not None else "GET"
        if self.journal is not None:
            self.journal.event("CNB 请求", "发出", method=method, url=url, auth=auth is not None)
        result = subprocess.run(
            [self.curl, *CURL, *options, "--output", output, "--write-out", "%{http_code}", url],
            input=auth,
            stdout=subprocess.PIPE,
            env=https_environment(url, child_environment()),
            check=False,
            timeout=1800,
        )
        http = result.stdout.decode("ascii", "replace")
        if self.journal is not None:
            self.journal.event("CNB 请求", "返回", method=method, url=url, exit_code=result.returncode, http=http)
        if result.returncode or not result.stdout.isdigit():
            message = f"{coordinate} 请求失败（curl {result.returncode}，HTTP {http}）。"
            raise RuntimeError(message)
        return int(result.stdout)

    def put(self, coordinate: str, source: Path, *, immutable: bool = False, etag: str | None = None) -> None:
        require(self.auth, "缺少 CNB 上传授权。")
        options = ["--header", "If-None-Match: *"] if immutable else []
        if etag is not None:
            options.extend(("--header", f"If-Match: {etag}"))
        status = self.request(
            coordinate, os.devnull, "--config", "-", *options, "--upload-file", str(source), auth=self.auth
        )
        require(status in {200, 201, 204}, f"{coordinate} 上传失败，HTTP {status}。")

    def exists(self, coordinate: str) -> bool:
        status = self.request(coordinate, os.devnull, "--head", "--header", "Cache-Control: no-cache")
        require(status in {HTTP_OK, HTTP_NOT_FOUND}, f"{coordinate} 正式坐标预检失败，HTTP {status}。")
        return status == HTTP_OK

    def get(self, coordinate: str, output: Path, limit: int, *, headers: Path | None = None) -> bool:
        extra = ("--dump-header", str(headers)) if headers is not None else ()
        status = self.request(
            coordinate, str(output), "--header", "Cache-Control: no-cache", "--max-filesize",
            str(max(limit, MAX_INDEX_BYTES)), *extra
        )
        require(status in {HTTP_OK, HTTP_NOT_FOUND}, f"{coordinate} 匿名回读失败，HTTP {status}。")
        if status == HTTP_OK:
            require(output.stat().st_size <= limit, f"{coordinate} 匿名回读超过预期长度。")
        return status == HTTP_OK


def release_file(version: str) -> str:
    return f"installer/{version}/installer-{version}.exe"


@dataclass(frozen=True)
class Index:
    raw: bytes
    version: str
    digest: Digest
    etag: str | None

    @classmethod
    def load(cls, raw: bytes, etag: str | None) -> Index:
        data = mapping(parse_json(raw))
        version = text(data.get("version"))
        _ = version_key(version)
        require(
            data.keys() == INDEX_FIELDS and type(data.get("schema")) is int and data.get("schema") == 1
            and data.get("channel") == "release" and data.get("platform") == "windows-x64"
            and data.get("artifact") == release_file(version),
            "CNB 现有正式索引无效，拒绝覆盖。",
        )
        return cls(raw, version, Digest.parse(data.get("size"), data.get("sha256")), etag)

    @classmethod
    def candidate(cls, version: str, expected: Digest) -> Index:
        data = {
            "schema": 1, "channel": "release", "platform": "windows-x64", "version": version,
            "artifact": release_file(version), "size": expected.size, "sha256": expected.sha256,
        }
        return cls((json.dumps(data, separators=(",", ":")) + "\n").encode("utf-8"), version, expected, None)

    def identifies(self, other: Index) -> bool:
        return self.version == other.version and self.digest == other.digest


def read_index(repo: Maven, work: Path) -> Index | None:
    path = work / "index-readback.json"
    headers = work / "index-headers.txt"
    if not repo.get(INDEX_FILE, path, MAX_INDEX_BYTES, headers=headers):
        return None
    etag = None
    # 只信最终响应的强 ETag；不把代理握手字段送回服务端。
    for line in headers.read_text(encoding="iso-8859-1").splitlines():
        if line.startswith("HTTP/"):
            etag = None
        elif line.lower().startswith("etag:"):
            value = line.partition(":")[2].strip()
            if STRONG_ETAG.fullmatch(value):
                etag = value
    return Index.load(path.read_bytes(), etag)
