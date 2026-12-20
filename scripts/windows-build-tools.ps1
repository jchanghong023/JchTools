#requires -Version 5.1
function Get-Windows7ZipVersion {'26.06'}

function Get-WindowsBuildPin([string]$RepositoryRoot) {
    $pin = Get-Content -LiteralPath (Join-Path $RepositoryRoot 'rust-toolchain.toml') -Raw
    $channel = [regex]::Match($pin, '(?m)^channel = "(\d+\.\d+\.\d+)"\s*$').Groups[1].Value
    $target = [regex]::Match($pin, '(?m)^targets = \["(x86_64-pc-windows-msvc)"\]\s*$').Groups[1].Value
    if (-not $channel -or -not $target) {throw 'rust-toolchain.toml 缺少固定 Rust 版本或 Windows MSVC x64 目标。'}
    @{channel=$channel;target=$target}
}

function Find-WindowsInstallerCompiler {
    $command = Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue
    if ($command) {
        $compiler = $command.Source
        $shim = [IO.Path]::ChangeExtension($compiler, '.shim')
        if (Test-Path -LiteralPath $shim -PathType Leaf) {
            # Scoop 的代理 EXE 没有编译器版本；直接使用其 sidecar 指定的实际文件，不执行代理或附加参数。
            $entries = @(Get-Content -LiteralPath $shim -Encoding UTF8 | Where-Object {$_ -match '^\s*path\s*='})
            if ($entries.Count -ne 1 -or $entries[0] -notmatch '^\s*path\s*=\s*"((?:[A-Za-z]:\\|\\\\)[^"]+)"\s*$') {
                throw "ISCC 代理未声明唯一且绝对的编译器路径：$shim"
            }
            $compiler = $Matches[1]
            if ([IO.Path]::GetFileName($compiler) -ine 'ISCC.exe' -or
                [IO.Path]::GetFullPath($compiler) -ieq $command.Source -or
                -not (Test-Path -LiteralPath $compiler -PathType Leaf)) {
                throw "ISCC 代理未指向有效的编译器：$shim"
            }
        }
        return $compiler
    }
    foreach ($programFiles in @(${env:ProgramFiles(x86)}, $env:ProgramFiles)) {
        if ($programFiles) {
            $path = Join-Path $programFiles 'Inno Setup 6\ISCC.exe'
            if (Test-Path -LiteralPath $path -PathType Leaf) {return $path}
        }
    }
}

function Get-WindowsInstallerCompilerVersion([string]$CompilerPath) {
    $fileVersion = (Get-Item -LiteralPath $CompilerPath -ErrorAction Stop).VersionInfo.FileVersion
    if ($fileVersion -match '^6(?:\.|$)') {return $fileVersion}
    # 部分正式编译器未填写 PE 版本资源。只在缺少版本时读编译器自身的帮助标题，
    # 不把包装器版本或 0.0.0.0 当作证据，也不调用任何编译入口。
    if (-not $fileVersion -or $fileVersion -ceq '0.0.0.0') {
        $previousExitCode = Get-Variable LASTEXITCODE -Scope Global -ValueOnly -ErrorAction SilentlyContinue
        $PSNativeCommandUseErrorActionPreference = $false
        # Inno 的帮助同时使用 stdout 与 stderr，并以 1 正常结束；5.1 将重定向的 stderr 表示成 ErrorRecord。
        $ErrorActionPreference = 'Continue'
        try {
            $banner = & $CompilerPath '/?' 2>&1 | Out-String
            if ($LASTEXITCODE -in 0,1 -and $banner -cmatch '(?m)^Inno Setup 6 Command-Line Compiler\r?$') {
                return 'Inno Setup 6'
            }
        } finally {
            if ($null -ne $previousExitCode) {
                $global:LASTEXITCODE = $previousExitCode
            } else {
                Remove-Variable LASTEXITCODE -Scope Global -ErrorAction SilentlyContinue
            }
        }
    }
    throw "构建安装包需要核实 Inno Setup 6 编译器：$CompilerPath"
}

function Get-WindowsBuildTools([hashtable]$Pin, [switch]$Offline, [string]$InstallerCompiler) {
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

    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path -LiteralPath $vswhere -PathType Leaf)) {throw '无法定位 Visual Studio 安装工具 vswhere.exe。'}
    $vsPath = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($LASTEXITCODE -ne 0 -or -not $vsPath) {throw '未安装 Visual Studio C++ x64 Build Tools。'}
    $developerShell = Join-Path $vsPath 'Common7\Tools\Launch-VsDevShell.ps1'
    & $developerShell -Arch amd64 -HostArch amd64 -SkipAutomaticLocation | Out-Host
    if (-not $env:VCToolsVersion -or -not $env:VSCMD_VER -or -not $env:WindowsSDKVersion) {
        throw 'Visual Studio 开发工具未找到实际的 MSVC 或 Windows SDK 版本。'
    }
    $isccVersion = if ($InstallerCompiler) {Get-WindowsInstallerCompilerVersion $InstallerCompiler} else {$null}
    [ordered]@{
        rustc=($rustDetails -split '\r?\n')[0]; cargo=$cargoVersion; slint=$null
        vs=$env:VSCMD_VER; msvc=$env:VCToolsVersion; windows_sdk=$env:WindowsSDKVersion.TrimEnd('\','/')
        powershell=$PSVersionTable.PSVersion.ToString(); python=$pythonVersion; iscc=$isccVersion
    }
}
