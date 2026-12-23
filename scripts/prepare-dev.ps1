#requires -Version 5.1
[CmdletBinding()]
param([switch]$Offline)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'windows-build-tools.ps1')
. (Join-Path $PSScriptRoot 'windows-payload.ps1')
$root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$workspace = Join-Path $root ('.tmp\prepare-dev-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $workspace | Out-Null
$previousAutoInstall = $env:RUSTUP_AUTO_INSTALL
Push-Location -LiteralPath $root
try {
    # 默认开发构建启用埋点；-Debug:$false 可使用同一组装准备 Release 调试目录。
    $debugBuild = -not $PSBoundParameters.ContainsKey('Debug') -or [bool]$PSBoundParameters['Debug']
    if ($Offline) {$env:RUSTUP_AUTO_INSTALL = '0'}
    $toolchain = Get-WindowsBuildTools
    $payload = New-WindowsPayload -Root $root -Workspace $workspace -Target $WindowsBuildTarget -Toolchain $toolchain -Offline:$Offline -DebugBuild:$debugBuild
    Write-Host "开发运行目录（未安装、未发布）：$($payload.directory)"
    foreach ($name in @('JchTools.exe', 'JchTools.Background.exe', 'jchocr.exe')) {
        Write-Host (Join-Path $payload.directory $name)
    }
} finally {
    $env:RUSTUP_AUTO_INSTALL = $previousAutoInstall
    Pop-Location
}
