#requires -Version 5.1
. (Join-Path $PSScriptRoot 'windows-paths.ps1')

$WindowsPayloadSteps = @('assets','xberg-base','font-and-engine-validation','lockfile','background-build','manifest','main-build','staging','licenses','package-validation')

function Assert-PayloadExclusions([string]$Directory) {
    $nativeDirectory = ConvertTo-WindowsFileSystemPath $Directory
    # FullName 与枚举根必须使用同一种 native 表示，避免把 extended 前缀计入相对路径。
    $nativeRoot = (Get-Item -LiteralPath $nativeDirectory -Force -ErrorAction Stop).FullName.TrimEnd('\','/')
    foreach ($item in (Get-ChildItem -LiteralPath $nativeRoot -Recurse -Force)) {
        $relative = $item.FullName.Substring($nativeRoot.Length + 1).Replace('\','/')
        if ($item.Name -in @('7z.exe','7z.dll','7zz')) {
            throw "7-Zip 引擎不得散落于运行目录：$relative"
        }
        if ($relative -match '(?i)(^|/)(ffmpeg|sense_voice_[^/]+|vad)(/|$)' -or
            $item.Name -match '(?i)^(avcodec|avformat|avutil|swresample|swscale|avfilter|avdevice)(-[0-9]+)?\.dll$' -or
            $item.Name -match '(?i)^((silero[^/]*|sensevoice[^/]*|whisper[^/]*)\.(onnx|bin|gguf)|model\.int8\.onnx|tokens\.txt|silence-1s\.wav)$') {
            throw "默认安装包不得携带音频专属资产：$relative"
        }
    }
}
function Invoke-PayloadCargo([string[]]$Arguments, [string]$Root, [string]$VerifyCnbGroup) {
    $previousOutputEncoding = [Console]::OutputEncoding
    $previousCnbGroup = $env:JCHTOOLS_CNB_VERIFY_GROUP
    try {
        # 验证组只能显式指定，且不能与普通打包并发覆盖同一路径的 EXE。
        $env:JCHTOOLS_CNB_VERIFY_GROUP = if ($VerifyCnbGroup) {$VerifyCnbGroup} else {$null}
        if ($VerifyCnbGroup) {$Arguments += @('--target-dir', (Join-Path $root "target\cnb-verify\$VerifyCnbGroup"))}
        # 原生命令 stdout 按 UTF-8 解码，保留含中文的实际 Cargo 产物路径。
        [Console]::OutputEncoding = [Text.Encoding]::UTF8
        & cargo @Arguments '--message-format=json,json-render-diagnostics' | ForEach-Object {
            if ($_.TrimStart().StartsWith('{')) {
                $message = $_ | ConvertFrom-Json
                if ($message.reason -eq 'build-script-executed' -or
                    $message.reason -eq 'compiler-artifact') {
                    $message
                }
            } else {
                Write-Host $_
            }
        }
        if ($LASTEXITCODE -ne 0) {throw "cargo $($Arguments -join ' ') failed: $LASTEXITCODE"}
    } finally {
        $env:JCHTOOLS_CNB_VERIFY_GROUP = $previousCnbGroup
        [Console]::OutputEncoding = $previousOutputEncoding
    }
}
function Get-CargoArtifact([object[]]$Messages, [string]$BinaryName, [string]$ManifestPath) {
    $manifest = [IO.Path]::GetFullPath($ManifestPath)
    # PS 5.1 的 ConvertFrom-Json 可能把 JSON 数组作为一个管道对象返回；展开后逐条判定。
    $artifacts = @($Messages | ForEach-Object { $_ } | Where-Object {
        $reason = $_.PSObject.Properties['reason']
        if (-not $reason -or $reason.Value -ne 'compiler-artifact') {return $false}
        $target = $_.PSObject.Properties['target']
        $executable = $_.PSObject.Properties['executable']
        $packageManifest = $_.PSObject.Properties['manifest_path']
        if (-not $target -or -not $target.Value -or -not $executable -or
            -not $executable.Value -or -not $packageManifest -or -not $packageManifest.Value) {return $false}
        $name = $target.Value.PSObject.Properties['name']
        $kind = $target.Value.PSObject.Properties['kind']
        if (-not $name -or -not $kind) {return $false}
        $name.Value -ceq $BinaryName -and $kind.Value -contains 'bin' -and
        [IO.Path]::GetFullPath($packageManifest.Value).Equals($manifest, [StringComparison]::OrdinalIgnoreCase)
    })
    if ($artifacts.Count -ne 1) {throw "无法唯一确定本次 Cargo 构建的 $BinaryName 可执行文件（找到 $($artifacts.Count) 项）。"}
    return $artifacts[0]
}
function Get-CargoLibraryArtifact([object[]]$Messages, [string]$LibraryName, [string]$ManifestPath) {
    $manifest = [IO.Path]::GetFullPath($ManifestPath)
    $artifacts = @($Messages | ForEach-Object { $_ } | Where-Object {
        $reason = $_.PSObject.Properties['reason']
        $target = $_.PSObject.Properties['target']
        $packageManifest = $_.PSObject.Properties['manifest_path']
        if (-not $reason -or $reason.Value -ne 'compiler-artifact' -or
            -not $target -or -not $target.Value -or -not $packageManifest -or -not $packageManifest.Value) {return $false}
        $name = $target.Value.PSObject.Properties['name']
        $kind = $target.Value.PSObject.Properties['kind']
        if (-not $name -or -not $kind) {return $false}
        $name.Value -ceq $LibraryName -and $kind.Value -contains 'lib' -and
        [IO.Path]::GetFullPath($packageManifest.Value).Equals($manifest, [StringComparison]::OrdinalIgnoreCase)
    })
    if ($artifacts.Count -ne 1) {throw "无法唯一确定本次 Cargo 构建的 $LibraryName 库产物（找到 $($artifacts.Count) 项）。"}
    return $artifacts[0]
}
function Get-PayloadBuildOutput([object[]]$Messages, [string]$PackageId) {
    $buildScripts = @($Messages | Where-Object {
        $_.reason -ceq 'build-script-executed' -and $_.package_id -ceq $PackageId
    })
    if ($buildScripts.Count -ne 1) {throw "无法唯一确定本轮 Cargo 的构建输出目录：$PackageId"}
    $buildScripts[0].out_dir
}
function Copy-PackageLicenseMaterials([object]$Package, [object]$SourcePackage, [string]$Destination) {
    $packageRoot = [IO.Path]::GetDirectoryName((ConvertTo-WindowsFileSystemPath $Package.manifest_path))
    $Destination = ConvertTo-WindowsFileSystemPath $Destination
    $materials = @(Get-ChildItem -LiteralPath $packageRoot -File |
        Where-Object {$_.Name -match '^(LICENSE|LICENCE|COPYING|NOTICE|COPYRIGHT)'} |
        ForEach-Object {$_.Name})
    if ($Package.license_file) {$materials += [string]$Package.license_file}
    if ($SourcePackage) {$materials += @($SourcePackage.license_and_notice_materials)}
    $materials = @($materials | Sort-Object -Unique)
    [IO.Directory]::CreateDirectory($Destination) | Out-Null
    foreach ($relative in $materials) {
        $source = [IO.Path]::Combine($packageRoot, $relative.Replace('/','\'))
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {throw "来源清单登记的许可证材料缺失：$source"}
        # 保留包内相对路径：不同子目录下的同名许可证不得覆盖或被漏掉。
        $destinationPath = [IO.Path]::Combine($Destination, $relative.Replace('/','\'))
        [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($destinationPath)) | Out-Null
        Copy-Item -LiteralPath $source -Destination $destinationPath -Force
    }
    return $materials.Count
}

function Assert-PayloadBytes([string]$Path, [long]$Size, [string]$Sha256) {
    $item = Get-Item -LiteralPath $Path -Force
    if ($Size -le 0 -or $Sha256 -cnotmatch '^[0-9a-f]{64}$' -or $item.PSIsContainer -or
        ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0 -or $item.Length -ne $Size -or
        (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() -cne $Sha256) {
        throw "载荷文件大小或 SHA-256 不匹配：$Path"
    }
}

function New-WindowsPayload {
    param(
        [string]$Root, [string]$Workspace, [string]$Target, [System.Collections.IDictionary]$Toolchain,
        [switch]$Offline, [switch]$DebugBuild, [switch]$Official, [string]$VerifyCnbGroup, [object]$GhReleases,
        [string]$ExpectedVersion, [scriptblock]$Step = {param($name) Write-Host "组装阶段：$name"}
    )
    $configuration = if ($DebugBuild) {'Debug'} else {'Release'}
    $cargoBuild = @('build','--locked','--target',$Target)
    # 完整 Release 载荷统一使用原生界面，与是否编译安装器无关。
    $nativeUi = -not $DebugBuild
    $uiMode = if ($nativeUi) {'native'} else {'live'}
    if ($nativeUi) {$cargoBuild += @('--release', '--no-default-features')}
    $offlineArgs = @()
    if ($Offline) {$offlineArgs += '--offline'; $cargoBuild += $offlineArgs}
    $folder = Join-Path $Workspace 'payload'
    $backgroundName = 'JchTools.Background.exe'
    $utf8 = New-Object Text.UTF8Encoding($false)
    New-Item -ItemType Directory -Path $folder | Out-Null
    Write-Host "构建配置：$configuration；界面模式：$uiMode；perf-tracing：$([bool]$DebugBuild)"

    & $Step 'assets'
    if (-not $Offline) {& (Join-Path $PSScriptRoot 'fetch-7zip.ps1') -GhReleases $GhReleases}
    & $Step 'xberg-base'
    $runtime = Join-Path $folder 'xberg'
    & (Join-Path $PSScriptRoot 'prepare-xberg-runtime.ps1') -Destination $runtime -Offline:$Offline -FreshDestination -GhReleases $GhReleases
    # 上游元数据查询已结束，不把下载凭据传给 Cargo、构建脚本或安装器编译器。
    if ($Official) { $env:GITHUB_TOKEN = $null }

    & $Step 'font-and-engine-validation'
    $manifest = Get-Content -LiteralPath 'resources\snap-ocr-assets.json' -Raw -Encoding UTF8 | ConvertFrom-Json
    $fontMember = @($manifest.assets | Where-Object {$_.id -ceq 'noto-sans-mono-cjk-sc'})[0].members[0]
    $fontLicense = @($manifest.assets | Where-Object {$_.id -ceq 'noto-cjk-ofl-license'})[0]
    foreach ($entry in @(
        @{name='NotoSansMonoCJKsc-Regular.otf';size=$fontMember.size_bytes;sha256=$fontMember.sha256},
        @{name='LICENSE-noto-ofl.txt';size=$fontLicense.size_bytes;sha256=$fontLicense.sha256}
    )) {
        $fontPath = Join-Path 'resources\fonts' $entry.name
        if (-not (Test-Path -LiteralPath $fontPath -PathType Leaf) -or
            (Get-Item -LiteralPath $fontPath).Length -ne $entry.size -or
            (Get-FileHash -LiteralPath $fontPath -Algorithm SHA256).Hash.ToLowerInvariant() -cne $entry.sha256) {
            throw "Embedded screenshot font/license differs from the fixed manifest: $($entry.name)"
        }
    }
    $engineManifest = Get-Content -LiteralPath 'resources\7zip\manifest.json' -Raw | ConvertFrom-Json
    if ($engineManifest.version -cne (Get-Windows7ZipVersion) -or @($engineManifest.files).Count -ne 2) {
        throw '7-Zip 清单必须与固定版本一致，并恰好记录 EXE 及 DLL。'
    }
    foreach ($name in @('7z.exe','7z.dll')) {
        $entry = @($engineManifest.files | Where-Object {$_.name -ceq $name})
        $path = Join-Path 'resources\7zip' $name
        if ($entry.Count -ne 1) {throw "7-Zip 清单缺少或重复记录：$name"}
        $file = Get-Item -LiteralPath $path -Force
        Assert-PayloadBytes $path $file.Length $entry[0].sha256
    }

    & $Step 'lockfile'
    $previousEncoding = [Console]::OutputEncoding
    try {
        [Console]::OutputEncoding = [Text.Encoding]::UTF8
        $metadataRaw = & cargo metadata --locked --format-version 1 @offlineArgs
        if ($LASTEXITCODE -ne 0) {throw '无法读取已锁定的 Cargo 依赖与许可。'}
        $metadata = ($metadataRaw | Out-String) | ConvertFrom-Json
    } finally {[Console]::OutputEncoding = $previousEncoding}
    $desktopManifest = Join-Path $root 'Cargo.toml'
    $desktop = @($metadata.packages | Where-Object {$_.manifest_path -ieq $desktopManifest})
    $slint = @($metadata.packages | Where-Object {$_.name -ceq 'slint-build'})
    if ($desktop.Count -ne 1 -or $desktop[0].version -cnotmatch '^\d+\.\d+\.\d+$' -or $slint.Count -ne 1) {throw '无法唯一确定构建的应用及 Slint 版本。'}
    $version = $desktop[0].version
    if ($ExpectedVersion -and $ExpectedVersion -cne $version) {throw "主程序版本 $version 与预期版本 $ExpectedVersion 不一致。"}
    $Toolchain.slint = $slint[0].version
    Write-Host ('实际构建工具：' + ($Toolchain | ConvertTo-Json -Compress))

    & $Step 'background-build'
    $backgroundManifest = Join-Path $root 'apps\background\Cargo.toml'
    # 宿主依赖资产库，但不嵌入来自其他打包调用的回填清单，也不让自己的摘要参与自身编译。
    $previousManifest = $env:JCHTOOLS_SNAP_OCR_MANIFEST
    try {
        $env:JCHTOOLS_SNAP_OCR_MANIFEST = $null
        $arguments = $cargoBuild + @('--manifest-path',$backgroundManifest,'--bin','jchtools-background')
        if ($DebugBuild) {$arguments += @('--features','jchtools-background/perf-tracing')}
        $messages = @(Invoke-PayloadCargo -Arguments $arguments -Root $root -VerifyCnbGroup $VerifyCnbGroup)
    } finally {$env:JCHTOOLS_SNAP_OCR_MANIFEST = $previousManifest}
    $backgroundExe = (Get-CargoArtifact -Messages $messages -BinaryName 'jchtools-background' -ManifestPath $backgroundManifest).executable
    $backgroundSize = (Get-Item -LiteralPath $backgroundExe).Length
    if ($backgroundSize -le 0) {throw '本轮构建的后台程序为空。'}
    $backgroundSha = (Get-FileHash -LiteralPath $backgroundExe -Algorithm SHA256).Hash.ToLowerInvariant()
    Copy-Item -LiteralPath $backgroundExe -Destination (Join-Path $folder $backgroundName)

    & $Step 'manifest'
    $workers = @($manifest.workers)
    if ($manifest.schema_version -ne 2 -or $workers.Count -ne 1 -or $workers[0].id -cne 'jchtools-background' -or
        $workers[0].install_path -cne $backgroundName -or $workers[0].status -cne 'pending-build' -or
        $workers[0].size_bytes -ne 0 -or $workers[0].sha256 -cne 'PENDING-BUILD' -or
        @($workers[0].PSObject.Properties).Count -ne 6 -or -not $workers[0].PSObject.Properties['license']) {
        throw '仓库的后台程序清单必须为当前构建占位格式，不得使用旧下载坐标或预填摘要。'
    }
    $workers[0].status = 'ok'
    $workers[0].size_bytes = [long]$backgroundSize
    $workers[0].sha256 = $backgroundSha
    $manifestBytes = $utf8.GetBytes(($manifest | ConvertTo-Json -Depth 20))
    $sha = [Security.Cryptography.SHA256]::Create()
    try {$manifestSha = ([BitConverter]::ToString($sha.ComputeHash($manifestBytes))).Replace('-', '').ToLowerInvariant()}
    finally {$sha.Dispose()}
    # 固定内容地址：相同输入复用构建路径和时间戳；发现同名不同内容则停止。
    $buildManifest = Join-Path (Split-Path -Parent $backgroundExe) "snap-ocr-assets-$manifestSha.json"
    if (-not (Test-Path -LiteralPath $buildManifest -PathType Leaf)) {
        $candidate = Join-Path $Workspace "snap-ocr-assets-$manifestSha.json"
        [IO.File]::WriteAllBytes($candidate, $manifestBytes)
        try {[IO.File]::Move($candidate, $buildManifest)}
        catch [IO.IOException] {if (-not (Test-Path -LiteralPath $buildManifest -PathType Leaf)) {throw}}
    }
    Assert-PayloadBytes $buildManifest $manifestBytes.Length $manifestSha

    & $Step 'main-build'
    try {
        $env:JCHTOOLS_SNAP_OCR_MANIFEST = $buildManifest
        $arguments = $cargoBuild + @('-p','jchtools','-p','jchocr','--bins')
        if ($DebugBuild) {$arguments += @('--features','jchtools/perf-tracing')}
        if ($nativeUi) {$arguments += @('--features','jchtools/gui')}
        $mainMessages = @(Invoke-PayloadCargo -Arguments $arguments -Root $root -VerifyCnbGroup $VerifyCnbGroup)
    } finally {$env:JCHTOOLS_SNAP_OCR_MANIFEST = $previousManifest}
    $mainArtifact = Get-CargoArtifact -Messages $mainMessages -BinaryName 'JchTools' -ManifestPath $desktopManifest
    $cliArtifact = Get-CargoArtifact -Messages $mainMessages -BinaryName 'jchocr' -ManifestPath (Join-Path $root 'apps\jchocr\Cargo.toml')
    $engineArtifact = Get-CargoLibraryArtifact -Messages $mainMessages -LibraryName 'jchtools_file_core' -ManifestPath (Join-Path $root 'crates\file-core\Cargo.toml')
    $engineStatus = Join-Path (Get-PayloadBuildOutput $mainMessages $engineArtifact.package_id) 'engine_embed_status.txt'
    if ((Get-Content -LiteralPath $engineStatus -Raw -Encoding UTF8).Trim() -cne 'ok') {throw '本轮前台未完整内嵌 7-Zip。'}
    $assetsArtifact = Get-CargoLibraryArtifact -Messages $mainMessages -LibraryName 'jchtools_assets' -ManifestPath (Join-Path $root 'crates\assets\Cargo.toml')
    $builtManifest = Join-Path (Get-PayloadBuildOutput $mainMessages $assetsArtifact.package_id) 'snap-ocr-assets.json'
    Assert-PayloadBytes $builtManifest $manifestBytes.Length $manifestSha

    & $Step 'staging'
    foreach ($entry in @(@{artifact=$mainArtifact;name='JchTools.exe'}, @{artifact=$cliArtifact;name='jchocr.exe'})) {
        $source = Get-Item -LiteralPath $entry.artifact.executable
        if ($source.PSIsContainer -or $source.Length -le 0) {throw "本轮构建缺少有效产物：$($entry.name)"}
        Copy-Item -LiteralPath $source.FullName -Destination (Join-Path $folder $entry.name)
    }
    # 7-Zip 本体只内嵌于主 EXE；运行树只附许可证、NOTICE 与上游源码。
    $resources = Join-Path $folder 'resources'
    New-Item -ItemType Directory -Path $resources | Out-Null
    $deliveryManifest = Join-Path $resources 'snap-ocr-assets.json'
    Copy-Item -LiteralPath $buildManifest -Destination $deliveryManifest
    $fontNotices = Join-Path $resources 'fonts'
    New-Item -ItemType Directory -Path $fontNotices | Out-Null
    Copy-Item -LiteralPath 'resources\fonts\LICENSE-noto-ofl.txt' -Destination $fontNotices
    $engineDir = Join-Path $resources '7zip'
    New-Item -ItemType Directory -Path $engineDir | Out-Null
    foreach ($item in @('manifest.json','NOTICE.txt','licenses')) {
        $source = Join-Path 'resources\7zip' $item
        if (-not (Test-Path -LiteralPath $source)) {throw "Bundled engine license material is missing from resources\7zip: $item. Run fetch-7zip.ps1 on a connected build machine."}
        Copy-Item -LiteralPath $source -Destination $engineDir -Recurse
    }
    $sourceEntry = $engineManifest.source
    $engineVersion = [string]$engineManifest.version
    if ($engineVersion -cnotmatch '^\d{2}\.\d{2}$' -or $null -eq $sourceEntry -or
        $sourceEntry.name -cne "7z$($engineVersion.Replace('.',''))-src.tar.xz" -or
        $sourceEntry.url -cne "https://github.com/ip7z/7zip/releases/download/$engineVersion/$($sourceEntry.name)" -or
        $sourceEntry.sha256 -cnotmatch '^[0-9a-f]{64}$') {
        throw '7-Zip 清单缺少与引擎版本一致的官方源码和 SHA-256。'
    }
    $sourceArchive = Join-Path 'resources\7zip' $sourceEntry.name
    $sourceSize = (Get-Item -LiteralPath $sourceArchive).Length
    Copy-Item -LiteralPath $sourceArchive -Destination $engineDir
    Assert-PayloadBytes (Join-Path $engineDir $sourceEntry.name) $sourceSize $sourceEntry.sha256
    $licenseDirectory = Join-Path $engineDir 'licenses'
    $engineNotice = Get-Item -LiteralPath (Join-Path $engineDir 'NOTICE.txt')
    if ($engineNotice.PSIsContainer -or $engineNotice.Length -le 0 -or
        -not (Test-Path -LiteralPath $licenseDirectory -PathType Container) -or
        -not (Get-ChildItem -LiteralPath $licenseDirectory -File | Where-Object {$_.Length -gt 0})) {
        throw '缺少 7-Zip 许可证正文或 NOTICE。'
    }
    Copy-Item -LiteralPath 'README.md','LICENSE','THIRD_PARTY_NOTICES.md','Cargo.lock' -Destination $folder
    Copy-Item -LiteralPath 'docs' -Destination $folder -Recurse
    Copy-Item -LiteralPath 'scripts\launch-software.cmd' -Destination $folder

    & $Step 'licenses'
    $noticeRoot = Join-Path $folder 'third-party-rust'
    New-Item -ItemType Directory -Path $noticeRoot | Out-Null
    $licenseIndex = @()
    # 源码归属清单补齐发布 crate 归档中遗漏的上游许可证。
    $sourceManifest = Get-Content -LiteralPath 'vendor\SOURCES.json' -Raw -Encoding UTF8 | ConvertFrom-Json
    $sourceIndex = @{}
    foreach ($sourcePackage in $sourceManifest.packages) {
        $sourceIndex["$($sourcePackage.name)@$($sourcePackage.version)"] = $sourcePackage
    }
    Copy-Item -LiteralPath 'vendor\SOURCES.json' -Destination (Join-Path $noticeRoot 'SOURCES.json')
    foreach ($package in $metadata.packages) {
        if ($metadata.workspace_members -contains $package.id) {continue}
        $dest = Join-Path $noticeRoot "$($package.name)-$($package.version)"
        $sourcePackage = $sourceIndex["$($package.name)@$($package.version)"]
        $licenseFileCount = Copy-PackageLicenseMaterials -Package $package -SourcePackage $sourcePackage -Destination $dest
        $supplements = @()
        if ($sourcePackage) {
            $supplements = @($sourcePackage.supplemental_materials)
            $supplementNumber = 0
            foreach ($relative in $supplements) {
                $supplementNumber += 1
                $source = Join-Path $root $relative
                if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {throw "Missing recorded upstream license: $relative"}
                # 完整来源由 SOURCES.json 保留；随包短名按清单顺序编号，避免 MAX_PATH 与重名覆盖。
                $shortName = "{0:D3}-{1}" -f $supplementNumber, (Split-Path -Path $relative -Leaf)
                $destination = Join-Path (Join-Path $dest 'supplemental') $shortName
                New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
                Copy-Item -LiteralPath $source -Destination $destination
            }
        }
        $licenseIndex += @{name=$package.name;version=$package.version;license=$package.license;repository=$package.repository;license_files=$licenseFileCount;supplemental_files=$supplements}
    }
    [IO.File]::WriteAllText((Join-Path $noticeRoot 'index.json'),($licenseIndex | ConvertTo-Json -Depth 5),$utf8)

    & $Step 'package-validation'
    Assert-PayloadBytes $deliveryManifest $manifestBytes.Length $manifestSha
    Assert-PayloadBytes (Join-Path $folder $backgroundName) $backgroundSize $backgroundSha
    & (Join-Path $PSScriptRoot 'prepare-xberg-runtime.ps1') -Destination $runtime -ValidateOnly
    Assert-PayloadExclusions -Directory $folder
    $lockPath = Join-Path $runtime 'jchtools-xberg-release.json'
    $lock = Get-Content -LiteralPath $lockPath -Raw -Encoding UTF8 | ConvertFrom-Json
    $selection = if ($Offline) {'offline-lock'} else {'online-latest'}
    $xberg = [ordered]@{
        tag=$lock.tag; source=$lock.source; manifest_sha256=$lock.manifest.sha256
        lock_sha256=(Get-FileHash -LiteralPath $lockPath -Algorithm SHA256).Hash.ToLowerInvariant(); selection=$selection
    }
    # 这里仅记录生成安装器之前可确认的事实，开发目录也包含同结构的构建信息。
    $now = [DateTime]::UtcNow
    $stamp = $now.ToString('yyyyMMdd-HHmmss', [Globalization.CultureInfo]::InvariantCulture)
    $purpose = if ($Official) {'official-input'} elseif ($Toolchain.iscc) {'non-release-installer-input'} else {'development'}
    $info = [ordered]@{
        created=$now.ToString('o'); version=$version; build_stamp_utc=$stamp; configuration=$configuration
        ui_mode=$uiMode; perf_tracing=[bool]$DebugBuild; target=$Target; purpose=$purpose; rustc=$Toolchain.rustc; toolchain=$Toolchain; xberg=$xberg
        installer='NOT VERIFIED'; windows_ui_manual='NOT VERIFIED'; multi_tb_benchmark='NOT VERIFIED'
    }
    [IO.File]::WriteAllText((Join-Path $folder 'BUILD-INFO.json'), ($info | ConvertTo-Json -Depth 8), $utf8)
    [pscustomobject]@{directory=$folder; version=$version; stamp=$stamp; configuration=$configuration; xberg=$xberg}
}
