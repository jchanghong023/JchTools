#requires -Version 5.1
. (Join-Path $PSScriptRoot 'windows-download.ps1')
function Get-Windows7ZipVersion {'26.06'}

function Get-WindowsBuildPin([string]$RepositoryRoot) {
    $pin = Get-Content -LiteralPath (Join-Path $RepositoryRoot 'rust-toolchain.toml') -Raw
    $channel = [regex]::Match($pin, '(?m)^channel = "(\d+\.\d+\.\d+)"\s*$').Groups[1].Value
    $target = [regex]::Match($pin, '(?m)^targets = \["(x86_64-pc-windows-msvc)"\]\s*$').Groups[1].Value
    if (-not $channel -or -not $target) {throw 'rust-toolchain.toml 缺少固定 Rust 版本或 Windows MSVC x64 目标。'}
    @{channel=$channel;target=$target}
}

function Get-PinnedInnoManifest([string]$RepositoryRoot) {
    Get-Content -LiteralPath (Join-Path $RepositoryRoot 'installer\host\inno-setup.json') -Raw | ConvertFrom-Json
}

function Assert-PinnedInnoFile([string]$Path, [string]$Digest) {
    $file = Get-Item -LiteralPath $Path -Force
    if ($file.PSIsContainer -or ($file.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0 -or
        (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() -cne $Digest) {
        throw "固定 Inno Setup 构件摘要不符：$Path"
    }
}

function Get-PinnedInnoArchive([string]$RepositoryRoot, [switch]$Offline) {
    $pin = Get-PinnedInnoManifest $RepositoryRoot
    $cache = Join-Path $RepositoryRoot '.cache\inno-setup'
    $archive = Join-Path $cache "innosetup-$($pin.version).exe"
    if (-not (Test-Path -LiteralPath $archive -PathType Leaf)) {
        if ($Offline) {throw "离线安装包构建缺少固定 Inno Setup 归档：$archive（请先运行 scripts/prepare-windows-build.ps1）。"}
        [IO.Directory]::CreateDirectory($cache) | Out-Null
        $pending = Join-Path $cache ([guid]::NewGuid().ToString('N') + '.tmp')
        try {
            Invoke-JchHttpsDownload -Uri $pin.url -OutFile $pending -Headers @{'User-Agent'='JchTools-Windows-Build'}
            Assert-PinnedInnoFile $pending $pin.sha256
            try {[IO.File]::Move($pending, $archive)}
            catch [IO.IOException] {
                # 并行下载只使用已经提交且摘要正确的归档。
                if (-not (Test-Path -LiteralPath $archive -PathType Leaf)) {throw}
            }
        } finally {
            [IO.File]::Delete($pending)
        }
    }
    Assert-PinnedInnoFile $archive $pin.sha256
    $archive
}

function Find-InstalledPinnedInno($Pin) {
    $candidates = @()
    $command = Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue
    if ($command) {
        $candidates += Split-Path -Parent $command.Source
        $shim = [IO.Path]::ChangeExtension($command.Source, '.shim')
        if (Test-Path -LiteralPath $shim -PathType Leaf) {
            $entry = [regex]::Match((Get-Content -LiteralPath $shim -Raw -Encoding UTF8), '(?m)^\s*path\s*=\s*"([A-Za-z]:\\[^"]+\\ISCC\.exe)"\s*$')
            if ($entry.Success) {$candidates += Split-Path -Parent $entry.Groups[1].Value}
        }
    }
    foreach ($base in @(${env:ProgramFiles(x86)}, $env:ProgramFiles)) {
        if ($base) {$candidates += Join-Path $base 'Inno Setup 6'}
    }
    if ($env:LOCALAPPDATA) {$candidates += Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6'}
    foreach ($directory in ($candidates | Select-Object -Unique)) {
        try {
            foreach ($entry in $Pin.files.PSObject.Properties) {
                Assert-PinnedInnoFile (Join-Path $directory $entry.Name) $entry.Value
            }
            return $directory
        } catch {
            # PATH 和已安装副本仅供发现。不同版本、缺文件、代理 EXE 均不能执行。
            continue
        }
    }
}

function New-PinnedInnoCompiler([string]$RepositoryRoot, [string]$Workspace, [switch]$Offline) {
    $pin = Get-PinnedInnoManifest $RepositoryRoot
    $unpacked = $null
    if ($Offline -and -not (Test-Path -LiteralPath (Join-Path $RepositoryRoot ".cache\inno-setup\innosetup-$($pin.version).exe"))) {
        $unpacked = Find-InstalledPinnedInno $pin
    }
    if (-not $unpacked) {
        $archive = Get-PinnedInnoArchive -RepositoryRoot $RepositoryRoot -Offline:$Offline
        $unpacked = Join-Path $Workspace 'inno-portable'
        New-Item -ItemType Directory -Path $unpacked | Out-Null
        # 固定发行件的 PORTABLE 模式不登记、不创建快捷方式、不继承机器上的 Inno 安装。
        $process = Start-Process -FilePath $archive -ArgumentList "/PORTABLE=1 /CURRENTUSER /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /NOICONS /DIR=`"$unpacked`"" -Wait -PassThru
        if ($process.ExitCode -ne 0) {throw "固定 Inno Setup 构件解包失败：$($process.ExitCode)"}
    }
    $tool = Join-Path $Workspace 'inno-compiler'
    New-Item -ItemType Directory -Path $tool | Out-Null
    $hashes = [ordered]@{}
    foreach ($entry in $pin.files.PSObject.Properties) {
        $source = Join-Path $unpacked $entry.Name
        $file = Join-Path $tool $entry.Name
        Assert-PinnedInnoFile $source $entry.Value
        Copy-Item -LiteralPath $source -Destination $file
        Assert-PinnedInnoFile $file $entry.Value
        $hashes[$entry.Name] = $entry.Value
    }
    [pscustomobject]@{
        path = Join-Path $tool 'ISCC.exe'
        record = [ordered]@{version=$pin.version; source_commit=$pin.source_commit; url=$pin.url; sha256=$pin.sha256; files=$hashes}
    }
}

function Enter-WindowsMsvcEnvironment {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path -LiteralPath $vswhere -PathType Leaf)) {throw '无法定位 Visual Studio 安装工具 vswhere.exe。'}
    $vsPath = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($LASTEXITCODE -ne 0 -or -not $vsPath) {throw '未安装 Visual Studio C++ x64 Build Tools。'}
    $developerShell = Join-Path $vsPath 'Common7\Tools\Launch-VsDevShell.ps1'
    & $developerShell -Arch amd64 -HostArch amd64 -SkipAutomaticLocation | Out-Host
    if (-not $env:VCToolsVersion -or -not $env:VSCMD_VER -or -not $env:WindowsSDKVersion) {
        throw 'Visual Studio 开发工具未找到实际的 MSVC 或 Windows SDK 版本。'
    }
}

function Invoke-InstallerCompiler(
    [string]$CompilerPath, [string]$SourceDirectory, [string]$OutputDirectory,
    [string]$Version, [string]$PackageSuffix, [string]$RepositoryRoot,
    [string]$InstallerScript = (Join-Path $RepositoryRoot 'installer\JchTools.iss')
) {
    $pin = Get-PinnedInnoManifest $RepositoryRoot
    $compilerDirectory = Split-Path -Parent $CompilerPath
    if ([IO.Path]::GetFileName($CompilerPath) -cne 'ISCC.exe') {throw '必须使用固定的 ISCC.exe。'}
    foreach ($entry in $pin.files.PSObject.Properties) {
        Assert-PinnedInnoFile (Join-Path $compilerDirectory $entry.Name) $entry.Value
    }
    $source = [IO.Path]::GetFullPath($SourceDirectory)
    $temporaryRoot = Join-Path ([IO.Path]::GetFullPath($RepositoryRoot)) '.tmp'
    [IO.Directory]::CreateDirectory($temporaryRoot) | Out-Null
    # Inno 6 不接受 \\?\ 前缀；只缩短已校验载荷的输入路径。
    $alias = Join-Path $temporaryRoot ('i-' + [guid]::NewGuid().ToString('N').Substring(0, 12))
    $junction = New-Item -ItemType Junction -Path $alias -Value $source
    try {
        & $CompilerPath "/DSourceDir=$alias" "/DOutputDir=$OutputDirectory" "/DVersion=$Version" "/DPackageSuffix=$PackageSuffix" $InstallerScript
        if ($LASTEXITCODE -ne 0) {throw "Inno Setup compiler failed: $LASTEXITCODE"}
    } finally {
        [IO.Directory]::Delete($junction.FullName, $false)
    }
}

function Invoke-InstallerHostBuild(
    [string]$RepositoryRoot, [string]$Workspace, [string]$Worker, [string]$OutputPath,
    [ValidatePattern('\A[0-9]+\.[0-9]+\.[0-9]+\z')][string]$Version
) {
    $output = [IO.Path]::GetFullPath($OutputPath)
    $workerPath = [IO.Path]::GetFullPath($Worker)
    if ((Get-Item -LiteralPath $workerPath).Length -le 0) {throw '安装引擎载荷为空。'}
    if (Test-Path -LiteralPath $output) {throw "安装器输出已存在：$output"}
    $hostSource = Join-Path $RepositoryRoot 'installer\host'
    $build = Join-Path $Workspace 'native-installer'
    New-Item -ItemType Directory -Path $build | Out-Null
    Copy-Item -LiteralPath (Join-Path $RepositoryRoot 'resources\app.ico') -Destination (Join-Path $build 'app.ico')
    Copy-Item -LiteralPath (Join-Path $hostSource 'LICENSE-Inno-Setup.txt'),(Join-Path $hostSource 'host.manifest') -Destination $build
    $embedded = Join-Path $build 'worker.exe'
    if ([IO.Path]::GetPathRoot($workerPath) -ieq [IO.Path]::GetPathRoot($embedded)) {
        New-Item -ItemType HardLink -Path $embedded -Value $workerPath | Out-Null
    } else {Copy-Item -LiteralPath $workerPath -Destination $embedded}
    $numbers = $Version.Split('.')
    Push-Location -LiteralPath $build
    try {
        & rc.exe /nologo /c65001 "/I$hostSource" "/dHOST_MAJOR=$($numbers[0])" "/dHOST_MINOR=$($numbers[1])" "/dHOST_PATCH=$($numbers[2])" /fohost.res (Join-Path $hostSource 'host.rc')
        if ($LASTEXITCODE -ne 0) {throw "安装向导资源编译失败：$LASTEXITCODE"}
        & cl.exe /nologo /std:c++17 /utf-8 /W4 /WX /O2 /MT /EHsc /DUNICODE /D_UNICODE /DWIN32_LEAN_AND_MEAN /DNOMINMAX `
            (Join-Path $hostSource 'host.cpp') (Join-Path $hostSource 'worker.cpp') host.res /link /MACHINE:X64 /SUBSYSTEM:WINDOWS '/MANIFEST:NO' /WX `
            "/OUT:$output" user32.lib gdi32.lib shell32.lib shlwapi.lib ole32.lib comctl32.lib advapi32.lib uuid.lib
        if ($LASTEXITCODE -ne 0) {throw "安装向导编译失败：$LASTEXITCODE"}
    } finally {Pop-Location}
}

function Get-WindowsBuildTools([hashtable]$Pin, [switch]$Offline, $InnoCompiler) {
    if ($env:OS -ne 'Windows_NT') {throw '完整组装需要 Windows x64、Visual Studio C++ Build Tools 和 Windows SDK。'}
    if ($Offline) {
        # rustup run 不安装缺失工具链。先定位已安装版本，再允许使用 Cargo。
        $pinnedToolchain = "$($Pin.channel)-$($Pin.target)"
        $sysroot = (& rustup run $pinnedToolchain rustc --print sysroot | Out-String).Trim()
        if ($LASTEXITCODE -ne 0 -or -not $sysroot -or
            -not (Test-Path -LiteralPath (Join-Path $sysroot "lib\rustlib\$($Pin.target)\lib") -PathType Container)) {
            throw '离线组装缺少 rust-toolchain.toml 固定的 Rust MSVC 工具链或目标。'
        }
    }
    $rustDetails = (& rustc -vV | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $rustDetails -notmatch ('(?m)^host: ' + [regex]::Escape($Pin.target) + '\r?$') -or
        $rustDetails -notmatch ('(?m)^release: ' + [regex]::Escape($Pin.channel) + '\r?$')) {
        throw '实际 Rust 版本或主机目标与 rust-toolchain.toml 不一致。'
    }
    $cargoVersion = (& cargo --version | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or -not $cargoVersion) {throw '无法读取 Cargo 版本。'}
    $pythonVersion = (& python --version | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or -not $pythonVersion) {throw '无法读取 Python 版本。'}

    Enter-WindowsMsvcEnvironment
    [ordered]@{
        rustc=($rustDetails -split '\r?\n')[0]; cargo=$cargoVersion; slint=$null
        vs=$env:VSCMD_VER; msvc=$env:VCToolsVersion; windows_sdk=$env:WindowsSDKVersion.TrimEnd('\','/')
        powershell=$PSVersionTable.PSVersion.ToString(); python=$pythonVersion
        iscc=if ($InnoCompiler) {$InnoCompiler.record.version} else {$null}
        inno_setup=if ($InnoCompiler) {$InnoCompiler.record} else {$null}
    }
}
