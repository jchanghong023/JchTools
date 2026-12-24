#requires -Version 5.1
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (-not (Test-Path -LiteralPath $vswhere)) {
    throw '需要 Visual Studio C++ 生成工具和 Windows SDK。'
}
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vs) {
    throw '未找到 Visual Studio C++ 生成工具。'
}
$vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$root = Join-Path $PSScriptRoot '..\..'
$bin = New-Item -ItemType Directory -Path (Join-Path $PSScriptRoot 'bin') -Force
$work = New-Item -ItemType Directory -Path (Join-Path $root ('.tmp\jchsend-' + [guid]::NewGuid().ToString('N'))) -Force

try {
    $sources = ('jchsend-win32.c', 'vft.c', 'sha256.c' | ForEach-Object { '"' + (Join-Path $PSScriptRoot $_) + '"' }) -join ' '
    $build = 'call "{0}" >nul && cl /nologo /std:c11 /utf-8 /O2 /MT /W4 /WX {1} /Fo:"{2}\\" /Fe:"{2}\jchsend.exe" /link /SUBSYSTEM:CONSOLE user32.lib gdi32.lib' -f $vcvars, $sources, $work.FullName
    & $env:ComSpec /d /c $build
    if ($LASTEXITCODE -ne 0) {
        throw "jchsend 编译失败（退出码 $LASTEXITCODE）。"
    }
    Move-Item -LiteralPath (Join-Path $work.FullName 'jchsend.exe') -Destination (Join-Path $bin.FullName 'jchsend.exe') -Force
} finally {
    Remove-Item -LiteralPath $work.FullName -Recurse -Force
}
