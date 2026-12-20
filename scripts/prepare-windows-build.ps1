#requires -Version 5.1
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'windows-build-tools.ps1')
Push-Location -LiteralPath (Join-Path $PSScriptRoot '..')
try {
    # Rustup 从仓库 rust-toolchain.toml 获取固定版本和目标，无需工作流再声明版本号。
    rustc --version
    if ($LASTEXITCODE -ne 0) {throw '固定 Rust 工具链不可用。'}
    $iscc = Find-WindowsInstallerCompiler
    if (-not $iscc) {
        choco install innosetup -y --no-progress
        if ($LASTEXITCODE -ne 0) {throw "安装 Inno Setup 失败：$LASTEXITCODE"}
        $iscc = Find-WindowsInstallerCompiler
    }
    if (-not $iscc) {throw '初始化后未找到 Inno Setup 6 编译器。'}
    Write-Host "Inno Setup 编译器：$iscc"
} finally {Pop-Location}
