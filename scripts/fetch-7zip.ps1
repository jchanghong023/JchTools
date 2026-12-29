#requires -Version 5.1
[CmdletBinding()]
param(
    [string]$Version,
    [string]$Destination = (Join-Path $PSScriptRoot '..\resources\7zip'),
    [object]$GhReleases
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'windows-download.ps1')
. (Join-Path $PSScriptRoot 'windows-build-tools.ps1')
. (Join-Path $PSScriptRoot 'windows-paths.ps1')
if (-not $Version) {$Version = Get-Windows7ZipVersion}
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
if ($env:OS -ne 'Windows_NT') { throw 'This packaging helper requires Windows.' }
if ($Version -notmatch '^\d{2}\.\d{2}$') { throw 'Invalid 7-Zip release version.' }
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$cache = Join-Path $repo ".tmp\7zip-$Version"
$Destination = Resolve-WindowsBuildPath $Destination
New-Item -ItemType Directory -Force -Path $cache,$Destination | Out-Null
Write-Host "Reading official 7-Zip release $Version..."
$release = if ($null -ne $GhReleases) {
    $GhReleases.sevenZip
} else {
    $headers = @{ 'User-Agent'='JchTools-Builder'; 'Accept'='application/vnd.github+json' }
    if ($env:GITHUB_TOKEN) { $headers.Authorization = "Bearer $env:GITHUB_TOKEN" }
    Invoke-JchHttpsDownload -Uri "https://api.github.com/repos/ip7z/7zip/releases/tags/$Version" -Headers $headers
}
if ($release.tag_name -cne $Version -or $release.draft -ne $false -or $release.prerelease -ne $false) {
    throw "7-Zip 正式发布身份不符：$Version"
}
function Assert-ArchiveAsset([string]$Path, [long]$Size, [string]$Digest) {
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0 -or
        $item.Length -ne $Size -or (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() -cne $Digest) {
        throw "7-Zip 文件大小或 SHA-256 不符：$Path"
    }
}
function Get-VerifiedAsset([string]$Name) {
    $asset = @($release.assets | Where-Object { $_.name -ceq $Name })
    if ($asset.Count -ne 1) { throw "Official release asset is missing: $Name. No mirror fallback." }
    $asset = $asset[0]
    if ($asset.browser_download_url -cne "https://github.com/ip7z/7zip/releases/download/$Version/$Name" -or
        $asset.state -cne 'uploaded' -or $asset.size -le 0) {throw "7-Zip 发布文件身份无效：$Name"}
    if (-not $asset.PSObject.Properties['digest']) {throw "Upstream digest is missing: $Name"}
    $digestMatch = [regex]::Match([string]$asset.digest, '^sha256:([0-9a-fA-F]{64})$')
    if (-not $digestMatch.Success) {
        throw "No upstream SHA-256 digest for $Name. Refusing an unverified download."
    }
    $expected = $digestMatch.Groups[1].Value.ToLowerInvariant()
    $path = Join-Path $cache "$expected-$Name"
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        $part = "$path.$([guid]::NewGuid().ToString('N')).part"
        try {
            Write-Host "下载 7-Zip 发布文件：$Name"
            Invoke-JchHttpsDownload -Uri $asset.browser_download_url -Headers @{'User-Agent'='JchTools-Builder'} -OutFile $part
            Assert-ArchiveAsset $part $asset.size $expected
            try {[IO.File]::Move($part, $path)}
            catch [IO.IOException] {
                if (-not [IO.File]::Exists($path)) {throw}
                Assert-ArchiveAsset $path $asset.size $expected
            }
        } finally {
            if ([IO.File]::Exists($part)) {[IO.File]::Delete($part)}
        }
    } else {
        Assert-ArchiveAsset $path $asset.size $expected
    }
    [PSCustomObject]@{Path=$path; Name=$Name; Sha256=$expected; Url=$asset.browser_download_url}
}
function Copy-FileIfDifferent([string]$SourcePath, [string]$DestinationPath) {
    # Always hash this run's verified extraction/archive, never trust a destination manifest.
    $sourceHash = (Get-FileHash -LiteralPath $SourcePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if (-not (Test-Path -LiteralPath $DestinationPath -PathType Leaf) -or
        (Get-FileHash -LiteralPath $DestinationPath -Algorithm SHA256).Hash.ToLowerInvariant() -cne $sourceHash) {
        Copy-Item -LiteralPath $SourcePath -Destination $DestinationPath -Force
    }
    return $sourceHash
}
function Write-Utf8TextIfDifferent([string]$Path, [string]$Content) {
    # Keep Cargo-watched metadata timestamps stable when the generated text is unchanged.
    $utf8 = New-Object Text.UTF8Encoding($false)
    if ((Test-Path -LiteralPath $Path -PathType Leaf) -and
        [string]::Equals([IO.File]::ReadAllText($Path, $utf8), $Content, [StringComparison]::Ordinal)) {
        return
    }
    [IO.File]::WriteAllText($Path, $Content, $utf8)
}
$digits = $Version.Replace('.','')
$msi = Get-VerifiedAsset "7z$digits-x64.msi"
$source = Get-VerifiedAsset "7z$digits-src.tar.xz"
# Administrative image extraction: does not register/install 7-Zip on the end user's machine.
# This step runs only on the developer's build machine, never in JchTools at runtime.
$attempt = [Guid]::NewGuid().ToString('N')
$staging = Join-Path $cache $attempt
New-Item -ItemType Directory -Path $staging | Out-Null
$log = Join-Path $cache "administrative-extraction-$attempt.log"
try {
    Write-Host 'Extracting the full official 7z.exe + 7z.dll from its administrative MSI image...'
    $arguments = "/a `"$($msi.Path)`" /qn /norestart TARGETDIR=`"$staging`" /L*v `"$log`""
    $process = Start-Process -FilePath "$env:SystemRoot\System32\msiexec.exe" -ArgumentList $arguments -Wait -PassThru
    if ($process.ExitCode -notin @(0,3010)) { throw "MSI extraction failed ($($process.ExitCode)); see $log" }
    $manifestFiles = @()
    foreach ($name in @('7z.exe','7z.dll')) {
        $items = @(Get-ChildItem -LiteralPath $staging -Recurse -File | Where-Object { $_.Name -ieq $name })
        if ($items.Count -ne 1) { throw "Expected one $name in the full 7-Zip image." }
        $sourceHash = Copy-FileIfDifferent $items[0].FullName (Join-Path $Destination $name)
        $manifestFiles += [ordered]@{name=$name;sha256=$sourceHash}
    }
    $engine = Join-Path $Destination '7z.exe'
    # PS 5.1 下「原生命令 stderr 被 2>&1 重定向」会生成 ErrorRecord，在 EAP=Stop 时直接
    # 抛终止错误（杀软/策略注入任意 stderr 行即触发）；此处临时放宽，
    # 凭退出码判定成败。
    $previousEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { $info = & $engine i 2>&1 | Out-String } finally { $ErrorActionPreference = $previousEap }
    if ($LASTEXITCODE -ne 0 -or $info -notmatch 'Rar') { throw 'Bundled engine does not advertise RAR support.' }
    $licenseFiles = @(Get-ChildItem -LiteralPath $staging -Recurse -File | Where-Object { $_.Name -match '^(License|copying).*(\.txt)?$' })
    if ($licenseFiles.Count -eq 0) { throw 'Official 7-Zip license files were not found.' }
    $licenses = Join-Path $Destination 'licenses'
    New-Item -ItemType Directory -Force -Path $licenses | Out-Null
    foreach ($file in $licenseFiles) {
        Copy-FileIfDifferent $file.FullName (Join-Path $licenses $file.Name) | Out-Null
    }
    Copy-FileIfDifferent $source.Path (Join-Path $Destination $source.Name) | Out-Null
    $manifest = [ordered]@{version=$Version;upstream='https://www.7-zip.org/';files=$manifestFiles;installer=[ordered]@{name=$msi.Name;sha256=$msi.Sha256;url=$msi.Url};source=[ordered]@{name=$source.Name;sha256=$source.Sha256;url=$source.Url}}
    Write-Utf8TextIfDifferent (Join-Path $Destination 'manifest.json') ($manifest | ConvertTo-Json -Depth 6)
    Write-Utf8TextIfDifferent (Join-Path $Destination 'NOTICE.txt') "7-Zip $Version by Igor Pavlov.`r`nBundled unmodified full console executable and DLL.`r`nLicense: LGPL-2.1-or-later, BSD portions, and unRAR restriction; see licenses.`r`nCorresponding upstream source archive is included alongside this notice.`r`nSource: $($source.Url)`r`n"
    Write-Host "Verified full 7-Zip engine is ready in $Destination"
} finally {
    # Delete only the fresh GUID administrative extraction directory created above.
    if (Test-Path -LiteralPath $staging) {Remove-Item -LiteralPath $staging -Recurse -Force}
}
