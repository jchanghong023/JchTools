#requires -Version 5.1
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'windows-build-tools.ps1')
Push-Location -LiteralPath (Join-Path $PSScriptRoot '..')
try {
    Get-WindowsRustVersion
    $archive = Get-PinnedInnoArchive -RepositoryRoot (Get-Location).Path
    Write-Host "固定 Inno Setup 归档：$archive"
} finally {Pop-Location}
