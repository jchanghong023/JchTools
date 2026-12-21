# Third-party notices

Original JchTools code is MIT-licensed. This does not relicense dependencies.

## Slint 1.19.1

Slint is separately licensed under the [Slint Royalty-free License 2.0](https://github.com/slint-ui/slint/blob/v1.19.1/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md), not MIT. For attribution under section 2(b), the project README displays the Slint badge near the download link. Before distributing binaries, ensure the badge is easily visible on a public webpage and review the license texts packaged from the resolved crate.

Official project and license reference: https://github.com/slint-ui/slint/blob/master/LICENSE.md

Rust integration: https://docs.slint.dev/latest/docs/rust/slint/

Palette and widget reference: https://docs.slint.dev/latest/docs/slint/reference/std-widgets/globals/palette/

The main window uses Windows system fonts. The screenshot result font is embedded in `JchTools.Background.exe`; see its attribution below.

## 7-Zip 26.06

The source repository intentionally contains no 7-Zip binaries. `scripts/fetch-7zip.ps1` fetches the fixed official full x64 MSI and corresponding source on a connected build machine (upstream SHA-256 verification, official domains only). `JchTools.exe` embeds the unmodified `7z.exe` and `7z.dll` and runs the extracted engine in a separate local process. Neither binary is shipped as a separate payload file (contract E-01), and the limited `7za` is not a substitute for full RAR support.

7-Zip uses LGPL-2.1-or-later for most code, with BSD portions and the unRAR restriction. The assembled payload includes `resources/7zip/` with the manifest, notice, upstream license texts and corresponding complete source archive. Publishers should retain these materials. Users must not be prevented from exercising third-party license rights; the manifest integrity mechanism is open source and can be regenerated for a lawful replacement engine.

Official download: https://www.7-zip.org/download.html

Official license: https://www.7-zip.org/license.txt

Official source: https://github.com/ip7z/7zip/releases/download/26.06/7z2606-src.tar.xz

Full x64 MSI: https://github.com/ip7z/7zip/releases/download/26.06/7z2606-x64.msi

## Rust dependencies

Cargo 按 `Cargo.lock` 从 crates.io 获取并校验普通依赖。离线构建前先在联网环境执行 `cargo fetch --locked`。根目录 `[patch.crates-io]` 指向 `vendor/` 下的本地修复包。其 `.cargo-checksum.json` 中 `package` 标识原始归档，文件摘要对应本地修复版。

`vendor/SOURCES.json` 登记来源、作者、归档摘要、许可和本地修改。打包时从 Cargo 实际解析的包目录收集许可和告知文件，连同补充许可及来源清单放入 `third-party-rust`。缺失许可的条目保留原始说明，分发前仍需核对授权。

`cfg_aliases` 0.2.2 的 `NOTICES.md` 包含其复用的 `tectonic_cfg_support::target_cfg!` 代码的 MIT 许可告知，与该 crate 的 `LICENSE` 一并登记在 `vendor/SOURCES.json` 中。`dispatch` 0.2.0 与 `drm-fourcc` 2.2.0 在发布归档及清单记录的上游提交树中均无独立许可证文件；清单保留此缺口，不以其他项目的 MIT 文本冒充原作者授权。`libseat` 0.2.4 与 `libseat-sys` 0.2.0（PolyMeilex/libseat-rs）同属此缺口：两者发布归档均无许可证文件，其各自清单记录的上游提交树（00a7f14a 与 cfc67eeb）完整递归枚举亦无任何许可证类文件，仅在 `Cargo.toml` 声明 MIT；上游许可证确实不可得，按同一先例在清单保留缺口说明。

本地修复的全局记录以 `package`、`version` 定位包，并保存 `files` 数组；对应包条目的 `project_source_modifications` 保存相同的文件记录。每项 `path` 相对该包的 `directory`，`reason` 说明源码、回归、文档或校验清单更新，不是上游已合入声明。原作者、上游提交及原始发布归档摘要保持不变；具体补丁归属以该清单为准。

## Microsoft APIs

Windows operations use the `windows` and `windows-sys` bindings. Windows itself is not bundled.

IFileOperation flags: https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-setoperationflags

Administrative MSI extraction: https://learn.microsoft.com/en-us/windows/win32/msi/administrative-installation


## Inno Setup 6.5.4

The single JchTools installer embeds a silent worker built with the official Inno Setup 6.5.4 compiler, loader, and installer engine. The JchTools wizard is built separately from this repository's C++ source; it does not patch the Inno binaries. Windows builds verify each compiler component against the repository's `installer/host/inno-setup.json` manifest and verify the immutable upstream archive when extracting it. The corresponding upstream source and Delphi build instructions are available at [the pinned source commit](https://github.com/jrsoftware/issrc/tree/cb2be638e0108929fa8a0e914be26b4f2f5f4fb5). The upstream [Inno Setup license](https://github.com/jrsoftware/issrc/blob/cb2be638e0108929fa8a0e914be26b4f2f5f4fb5/license.txt) is also embedded in the installer.

### Chinese Simplified language file

installer/ChineseSimplified.isl is vendored from the official Inno Setup repository (jrsoftware/issrc, main branch, Files/Languages/ChineseSimplified.isl; messages for Inno Setup 6.5.0+). It is redistributed here so the installer builds reproducibly on machines whose Inno Setup installation does not ship this file. The file remains subject to the Inno Setup license: https://jrsoftware.org/files/is/license.txt

## 内置截图字体

© 2014–2021 Adobe (http://www.adobe.com/)。Noto Sans Mono CJK SC Regular（Noto CJK Sans 2.004），SIL Open Font License 1.1。字体内置于 `JchTools.Background.exe`，许可证全文随安装包的 `resources/fonts/LICENSE-noto-ofl.txt` 提供。来源：https://github.com/notofonts/noto-cjk/releases/tag/Sans2.004 。固定字节大小及 SHA-256 见 [`resources/snap-ocr-assets.json`](resources/snap-ocr-assets.json)。
