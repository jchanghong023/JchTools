#requires -Version 5.1
[CmdletBinding()]
param(
    [switch]$Offline,
    [switch]$Official,
    [string]$DestinationRoot,
    [ValidatePattern('\A(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\z')][string]$ExpectedVersion,
    [ValidatePattern('(?-i:\Averify[0-9a-f]{8,32}\z)')][string]$VerifyCnbGroup
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'windows-build-tools.ps1')
. (Join-Path $PSScriptRoot 'windows-payload.ps1')
$script:packageTiming = $null
$script:packageTotalWatch = [Diagnostics.Stopwatch]::StartNew()
trap {
    $packageFailure = $_
    if ($script:packageTiming -and $script:packageTiming.writer) {
        try {Complete-PackageTiming -Failure $packageFailure.Exception.Message}
        catch {Write-Warning "Unable to finalize package timing: $($_.Exception.Message)"}
    }
    throw $packageFailure
}
$root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$previousToolchain = $env:RUSTUP_TOOLCHAIN
if ($DestinationRoot) {
    if (-not [IO.Path]::IsPathRooted($DestinationRoot)) {$DestinationRoot = Join-Path $root $DestinationRoot}
    $DestinationRoot = [IO.Path]::GetFullPath($DestinationRoot)
} elseif ($VerifyCnbGroup) {
    $DestinationRoot = Join-Path $root "dist\$VerifyCnbGroup"
} else {
    $DestinationRoot = Join-Path $root 'dist'
}
function Initialize-PackageTiming([string]$RepositoryRoot) {
    $workspace = Join-Path $RepositoryRoot ('.tmp\package-windows-' + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $workspace -Force | Out-Null
    $steps = @('setup') + $WindowsPayloadSteps + @('installer','artifact-record')
    $script:packageTiming = @{
        path = (Join-Path $workspace 'timings.jsonl')
        writer = $null
        active = $null
        watch = $null
        records = @($steps | ForEach-Object {
            [pscustomobject]@{step=$_;status='NOT RUN';elapsed_seconds=0.0;started_utc=$null;finished_utc=$null;detail=$null}
        })
        total = [pscustomobject]@{step='total';status='RUNNING';elapsed_seconds=0.0;detail=$null}
    }
    # Keep one append-only handle: Windows readers/scanners cannot race file replacement.
    $stream = [IO.File]::Open($script:packageTiming.path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read)
    try {$script:packageTiming.writer = New-Object IO.StreamWriter($stream, (New-Object Text.UTF8Encoding($false)))}
    catch {$stream.Dispose(); throw}
    $script:packageTiming.writer.AutoFlush = $true
    Write-Host "Package wall-clock timing record: $($script:packageTiming.path)"
    Start-PackageStep 'setup'
    # Setup includes timing workspace creation and all preceding script initialization.
    $script:packageTiming.watch = $script:packageTotalWatch
    $script:packageTiming.active.started_utc = [datetime]::UtcNow.AddSeconds(-$script:packageTotalWatch.Elapsed.TotalSeconds).ToString('o')
    Save-PackageTiming
}
function Save-PackageTiming {
    $script:packageTiming.total.elapsed_seconds = $script:packageTotalWatch.Elapsed.TotalSeconds
    $record = @{
        clock = 'wall-clock; includes Cargo command overhead, not compile-only budget accounting'
        steps = $script:packageTiming.records
        total = $script:packageTiming.total
    }
    # Each flushed line is a complete snapshot; earlier lines survive any later write failure.
    $script:packageTiming.writer.WriteLine(($record | ConvertTo-Json -Depth 6 -Compress))
}
function Stop-PackageStep([string]$Status = 'PASS', [string]$Detail) {
    if ($script:packageTiming.active) {
        $entry = $script:packageTiming.active
        $entry.elapsed_seconds = $script:packageTiming.watch.Elapsed.TotalSeconds
        $entry.finished_utc = [datetime]::UtcNow.ToString('o')
        $entry.status = $Status
        $entry.detail = $Detail
        Write-Host ("Package step {0}: {1} ({2:F3}s)" -f $entry.step, $Status, $entry.elapsed_seconds)
        $script:packageTiming.active = $null
        $script:packageTiming.watch = $null
    }
    Save-PackageTiming
}
function Start-PackageStep([string]$Name) {
    Stop-PackageStep
    $entries = @($script:packageTiming.records | Where-Object {$_.step -ceq $Name})
    if ($entries.Count -ne 1 -or $entries[0].status -cne 'NOT RUN') {throw "无效的组装阶段切换：$Name"}
    $script:packageTiming.active = $entries[0]
    $script:packageTiming.active.status = 'RUNNING'
    $script:packageTiming.active.started_utc = [datetime]::UtcNow.ToString('o')
    $script:packageTiming.watch = [Diagnostics.Stopwatch]::StartNew()
    Save-PackageTiming
}
function Complete-PackageTiming([string]$Failure) {
    try {
        if ($Failure) {
            Stop-PackageStep -Status 'FAIL' -Detail $Failure
            $script:packageTiming.total.status = 'FAIL'
            $script:packageTiming.total.detail = $Failure
        } else {
            Stop-PackageStep
            $script:packageTiming.total.status = 'PASS'
        }
        Save-PackageTiming
        Write-Host ("Package total: {0} ({1:F3}s); record: {2}" -f $script:packageTiming.total.status, $script:packageTiming.total.elapsed_seconds, $script:packageTiming.path)
    } finally {
        if ($script:packageTiming.writer) {
            $script:packageTiming.writer.Dispose()
            $script:packageTiming.writer = $null
        }
    }
}
function Invoke-InstallerCompiler(
    [string]$CompilerPath,
    [string]$SourceDirectory,
    [string]$OutputDirectory,
    [string]$Version,
    [string]$PackageSuffix,
    [string]$RepositoryRoot,
    [string]$InstallerScript = (Join-Path $RepositoryRoot 'installer\JchTools.iss')
) {
    if (-not (Test-Path -LiteralPath $CompilerPath -PathType Leaf)) {throw "安装包编译器不存在：$CompilerPath"}
    if (-not (Test-Path -LiteralPath $InstallerScript -PathType Leaf)) {throw "安装脚本不存在：$InstallerScript"}
    if (-not (Test-Path -LiteralPath $SourceDirectory -PathType Container)) {throw "已校验的安装源目录不存在：$SourceDirectory"}
    if (-not (Test-Path -LiteralPath $OutputDirectory -PathType Container)) {throw "安装包输出目录不存在：$OutputDirectory"}
    if (-not (Test-Path -LiteralPath $RepositoryRoot -PathType Container)) {throw "仓库目录不存在：$RepositoryRoot"}
    $source = [IO.Path]::GetFullPath($SourceDirectory)
    $temporaryRoot = Join-Path ([IO.Path]::GetFullPath($RepositoryRoot)) '.tmp'
    New-Item -ItemType Directory -Path $temporaryRoot -Force | Out-Null
    # Inno 6 不接受 \\?\ 前缀；短 junction 只缩短编译器输入路径，不复制或改写已校验资产。
    $alias = Join-Path $temporaryRoot ('i-' + [guid]::NewGuid().ToString('N').Substring(0, 12))
    $junction = $null
    try {
        # 不用 -Force：绝不接管已有目录或其他调用创建的链接。
        $junction = New-Item -ItemType Junction -Path $alias -Value $source -ErrorAction Stop
        & $CompilerPath "/DSourceDir=$alias" "/DOutputDir=$OutputDirectory" "/DVersion=$Version" "/DPackageSuffix=$PackageSuffix" $InstallerScript
        if ($LASTEXITCODE -ne 0) { throw "Inno Setup compiler failed: $LASTEXITCODE" }
    } finally {
        # 仅删除本次拥有的目录链接；非递归 Delete 绝不进入源树。
        if ($null -ne $junction) {[IO.Directory]::Delete($alias, $false)}
    }
}
function Assert-OfficialSource {
    $head = (& git -C $root rev-parse HEAD | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $head -cne $env:GITHUB_SHA) {
        throw '本轮源码提交与正式工作流不一致。'
    }
    $changes = @(git -C $root status --porcelain --untracked-files=normal)
    if ($LASTEXITCODE -ne 0 -or $changes.Count -ne 0) {
        throw '正式构建必须使用与提交一致的干净源码。'
    }
}

Push-Location -LiteralPath $root
try {
    Initialize-PackageTiming -RepositoryRoot $root
    $debugBuild = $PSBoundParameters.ContainsKey('Debug') -and [bool]$PSBoundParameters['Debug']
    if ($Official) {
        if ($Offline -or $debugBuild -or $VerifyCnbGroup -or -not $ExpectedVersion -or
            $env:GITHUB_ACTIONS -cne 'true' -or $env:GITHUB_EVENT_NAME -cne 'workflow_dispatch' -or
            -not $env:GITHUB_REPOSITORY -or $env:GITHUB_WORKFLOW_REF -cnotlike "$env:GITHUB_REPOSITORY/.github/workflows/release.yml@refs/heads/*" -or
            $env:GITHUB_SHA -cnotmatch '^[0-9a-f]{40}$' -or $env:GITHUB_RUN_ID -cnotmatch '^[1-9][0-9]*$' -or
            $env:GITHUB_RUN_ATTEMPT -cnotmatch '^[1-9][0-9]*$') {
            throw '正式构建仅接受手动 release.yml 的在线 Release 构建、正式版本和当前运行身份。'
        }
        Assert-OfficialSource
        $DestinationRoot = Join-Path $DestinationRoot "official-${env:GITHUB_RUN_ID}-${env:GITHUB_RUN_ATTEMPT}"
        if (Test-Path -LiteralPath $DestinationRoot) {throw "本次正式运行的输出已存在：$DestinationRoot"}
    }
    $pin = Get-WindowsBuildPin $root
    $isccPath = Find-WindowsInstallerCompiler
    if (-not $isccPath) {throw '构建安装包需要 Inno Setup 6，请安装后确认 ISCC.exe 可用。'}
    if ($Offline) {$env:RUSTUP_TOOLCHAIN = "$($pin.channel)-$($pin.target)"}
    $toolchain = Get-WindowsBuildTools -Pin $pin -Offline:$Offline -InstallerCompiler $isccPath
    $workspace = Split-Path -Parent $script:packageTiming.path
    $payload = New-WindowsPayload -Root $root -Workspace $workspace -Target $pin.target -Toolchain $toolchain `
        -Offline:$Offline -DebugBuild:$debugBuild -Official:$Official -VerifyCnbGroup $VerifyCnbGroup -ExpectedVersion $ExpectedVersion `
        -Step {param($name) Start-PackageStep $name}
} finally {
    $env:RUSTUP_TOOLCHAIN = $previousToolchain
    Pop-Location
}
$version = $payload.version
$displayVersion = $version -replace '\.0$', ''
$suffix = "$displayVersion-$($payload.stamp)"
$setupName = "秒启工具箱-安装版-x64-$suffix.exe"
$setup = Join-Path $DestinationRoot $setupName

Start-PackageStep 'installer'
$pendingDir = Join-Path $workspace 'installer'
New-Item -ItemType Directory -Path $pendingDir | Out-Null
try {
    Invoke-InstallerCompiler -CompilerPath $isccPath -SourceDirectory $payload.directory -OutputDirectory $pendingDir -Version $version -PackageSuffix $suffix -RepositoryRoot $root
    $pendingSetup = Join-Path $pendingDir $setupName
    if (-not (Test-Path -LiteralPath $pendingSetup -PathType Leaf) -or (Get-Item -LiteralPath $pendingSetup).Length -le 0) {
        throw "本轮编译未生成有效安装包：$setupName"
    }
    $recordPath = $null
    if ($Official) {
        Start-PackageStep 'artifact-record'
        Assert-OfficialSource
        if ($payload.xberg.selection -cne 'online-latest') {throw '正式构建未在线确认 Xberg 最新正式版。'}
        $record = [ordered]@{
            schema_version=1; repository=$env:GITHUB_REPOSITORY; workflow_ref=$env:GITHUB_WORKFLOW_REF; commit=$env:GITHUB_SHA
            run_id=[string]$env:GITHUB_RUN_ID; run_attempt=[string]$env:GITHUB_RUN_ATTEMPT; version=$version; suffix=$suffix
            configuration=$payload.configuration; perf_tracing=$debugBuild; target=$pin.target; toolchain=$toolchain; xberg=$payload.xberg
            installer=[ordered]@{
                name=$setupName; size_bytes=(Get-Item -LiteralPath $pendingSetup).Length
                sha256=(Get-FileHash -LiteralPath $pendingSetup -Algorithm SHA256).Hash.ToLowerInvariant()
            }
            verification=[ordered]@{ut='NOT VERIFIED';static_check='NOT VERIFIED';build='PASS';delivery='NOT VERIFIED'}
        }
        $recordPath = Join-Path $DestinationRoot 'release-record.json'
        $recordUtf8 = New-Object Text.UTF8Encoding($false)
        [IO.File]::WriteAllText((Join-Path $pendingDir 'release-record.json'), ($record | ConvertTo-Json -Depth 10), $recordUtf8)
        [IO.Directory]::CreateDirectory((Split-Path -Parent $DestinationRoot)) | Out-Null
        # 目录切换同时提交两个文件，不覆盖其他运行或重新编译旧版本。
        [IO.Directory]::Move($pendingDir, $DestinationRoot)
    } else {
        [IO.Directory]::CreateDirectory($DestinationRoot) | Out-Null
        [IO.File]::Move($pendingSetup, $setup)
    }
} finally {
    if (Test-Path -LiteralPath $pendingDir -PathType Container) {
        Remove-Item -LiteralPath $pendingDir -Recurse
    }
}
Complete-PackageTiming
if ($env:GITHUB_OUTPUT) {
    $outputs = @("suffix=$suffix", "version=$version", "installer=$setup")
    if ($recordPath) {$outputs += "record=$recordPath"}
    [IO.File]::AppendAllLines($env:GITHUB_OUTPUT, [string[]]$outputs, (New-Object Text.UTF8Encoding($false)))
}
Write-Host "本轮安装包：$setup"
if ($recordPath) {Write-Host "正式构建记录：$recordPath（未发布）"}
Write-Host '安装后 jchocr.exe 使用已有的 WindowsApps 命令入口，不修改 PATH。'
