#requires -Version 5.1
[CmdletBinding(DefaultParameterSetName = 'Upgrade')]
param(
    [Parameter(Mandatory = $true)][string]$InstallDirectory,
    [Parameter(Mandatory = $true, ParameterSetName = 'Upgrade')][string]$CliPath,
    [Parameter(ParameterSetName = 'Upgrade')][switch]$AppUpdate,
    [Parameter(Mandatory = $true, ParameterSetName = 'Uninstall')][switch]$Uninstall,
    [Parameter(Mandatory = $true)][string]$ControllerPath
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
[Console]::OutputEncoding = New-Object Text.UTF8Encoding($false)
Import-Module CimCmdlets -ErrorAction Stop
$installPrefix = [IO.Path]::GetFullPath($InstallDirectory).TrimEnd('\') + '\'
$workingDirectory = $InstallDirectory
$maintenanceSession = [Diagnostics.Process]::GetCurrentProcess().SessionId
if ($Uninstall) {
    $activeMain = [IO.Path]::GetFullPath($ControllerPath)
    $workingDirectory = [IO.Path]::GetDirectoryName($activeMain)
    $installedImages = @(
        $installPrefix + 'JchTools.exe'
        $installPrefix + 'snap-ocr-worker.exe'
        $activeMain
        [IO.Path]::Combine($workingDirectory, 'snap-ocr-worker.exe')
    )
} else {
    $installedCli = [IO.Path]::GetFullPath($CliPath)
}
if ($installPrefix -eq [IO.Path]::GetPathRoot($installPrefix)) {
    throw '安装目录不能是磁盘或共享根目录，未关闭任何进程。'
}

function Test-InstalledImage([string]$ImagePath) {
    if (-not $ImagePath) { return $false }
    $path = [IO.Path]::GetFullPath($ImagePath)
    if ($Uninstall) { return $installedImages -icontains $path }
    return $path.StartsWith($installPrefix, [StringComparison]::OrdinalIgnoreCase) -or
        $path.Equals($installedCli, [StringComparison]::OrdinalIgnoreCase)
}

function Get-InstalledProcesses {
    Get-CimInstance Win32_Process -Property ProcessId,ExecutablePath,CommandLine |
        Where-Object { Test-InstalledImage $_.ExecutablePath }
}

function Get-ManagedService($ProcessInfo) {
    if ([IO.Path]::GetFileName($ProcessInfo.ExecutablePath) -ine 'JchTools.exe') { return '' }
    if (-not $ProcessInfo.CommandLine) { throw '无法读取主程序的角色，避免误终止维护服务。' }
    if ($ProcessInfo.CommandLine -match '--(codeagent|scheduled-tasks|system-pressure|meeting-booking)-service(?:\s|"|$)') {
        return $Matches[1].ToLowerInvariant()
    }
    return ''
}

function Close-InstalledProcess($ProcessInfo) {
    $process = $null
    try {
        try { $process = [Diagnostics.Process]::GetProcessById([int]$ProcessInfo.ProcessId) }
        catch [ArgumentException] { return } # 枚举后已经自然退出。
        # 固定进程句柄后再次核对真实映像；不按名称、父 PID 或历史 PID 杀进程。
        $null = $process.Handle
        if ($process.HasExited) { return }
        if ($process.SessionId -ne $maintenanceSession) { throw '其他登录会话正在使用本安装，未结束其进程。' }
        $actualImage = $process.MainModule.FileName
        if (-not (Test-InstalledImage $actualImage) -or
            ($Uninstall -and $actualImage -ine $ProcessInfo.ExecutablePath)) {
            throw '进程身份发生变化，未终止不属于安装目标的进程。'
        }
        Write-Output "正在结束本次安装所属旧进程 PID=$($process.Id)"
        $process.Kill()
        if (-not $process.WaitForExit(5000)) {
            Write-Output "旧客户端尚未退出 PID=$($process.Id)，保留旧目录。"
        }
    } catch {
        $cause = $_.Exception.GetBaseException()
        if ($cause -is [ComponentModel.Win32Exception] -and $cause.NativeErrorCode -eq 5) {
            Write-Output "旧客户端访问受限 PID=$($ProcessInfo.ProcessId)，保留旧目录。"
            return
        }
        throw
    } finally {
        if ($null -ne $process) { $process.Dispose() }
    }
}

# 新版截图入口也是统一宿主，不能沿用旧版「关闭截图客户进程」的强制终止路径。
function Stop-BackgroundHost($ProcessInfo) {
    if ([IO.Path]::GetFileName($ProcessInfo.ExecutablePath) -ine 'snap-ocr-worker.exe') { return $false }
    $process = $null
    $controller = $null
    try {
        try { $process = [Diagnostics.Process]::GetProcessById([int]$ProcessInfo.ProcessId) }
        catch [ArgumentException] { return $true }
        $null = $process.Handle
        if ($process.HasExited) { return $true }
        if ($process.SessionId -ne $maintenanceSession) { throw '其他登录会话正在使用统一后台，未发送维护请求。' }
        $image = $process.MainModule.FileName
        if (-not (Test-InstalledImage $image) -or $image -ine $ProcessInfo.ExecutablePath) {
            throw '无法核实统一后台归属，未发送维护请求。'
        }
        $controller = Start-Process -FilePath $image -ArgumentList '--maintenance-stop' `
            -WorkingDirectory ([IO.Path]::GetDirectoryName($image)) -WindowStyle Hidden -Wait -PassThru
        if ($controller.ExitCode -eq 2) { return $false } # 旧版明确不支持统一后台维护命令。
        if ($controller.ExitCode -ne 0 -or -not $process.WaitForExit(10000)) {
            throw '统一后台仍有任务或未能安全退出，请在工具箱中停止任务后重试。'
        }
        return $true
    } finally {
        if ($null -ne $controller) { $controller.Dispose() }
        if ($null -ne $process) { $process.Dispose() }
    }
}

function Stop-ManagedService([string]$Service, [uint32]$ExpectedPid = 0) {
    $serviceDirectory = $workingDirectory
    if ($Service -eq 'meeting-booking') {
        # 升级可能使用子目录。只将已核实的运行镜像所在目录交给控制器。
        $targets = @(Get-InstalledProcesses | Where-Object { (Get-ManagedService $_) -eq $Service })
        if ($targets.Count -eq 0) { return }
        if ($targets.Count -ne 1) { throw '无法确认会议预约后台的唯一安装目录。' }
        $serviceDirectory = [IO.Path]::GetDirectoryName($targets[0].ExecutablePath)
        $bookingProcess = Get-Process -Id $targets[0].ProcessId -ErrorAction SilentlyContinue
        if ($null -eq $bookingProcess) { return }
    }
    $stopArgs = @("--$Service-service", '--stop')
    if ($AppUpdate -and $Service -eq 'scheduled-tasks') {
        $stopArgs = @("--$Service-service", '--stop-if-idle', [string]$ExpectedPid)
    }
    $controller = Start-Process -FilePath $ControllerPath -ArgumentList $stopArgs `
        -WorkingDirectory $serviceDirectory -WindowStyle Hidden -Wait -PassThru
    try {
        if ($controller.ExitCode -ne 0) { throw "后台 $Service 未能安全退出。" }
        if ($Service -eq 'meeting-booking' -and -not $bookingProcess.WaitForExit(10000)) {
            throw '等待会议预约后台退出超时。'
        }
    } finally { $controller.Dispose() }
}

# 同一用户的程序副本共享用户状态。仅在角色与安装镜像均匹配时发停止请求；
# 同一角色如果还存在其他镜像，无法证明停止请求只会送达本安装，拒绝卸载。
function Stop-UninstallProcesses {
    $owned = @{}
    $other = @{}
    $processes = @(Get-CimInstance Win32_Process -Filter "Name = 'JchTools.exe' OR Name = 'snap-ocr-worker.exe'" `
        -Property ProcessId,ExecutablePath,CommandLine)
    foreach ($processInfo in $processes) {
        if (Test-InstalledImage $processInfo.ExecutablePath) {
            $service = Get-ManagedService $processInfo
            if ($service) { $owned[$service] = $true }
            elseif ([IO.Path]::GetFileName($processInfo.ExecutablePath) -ieq 'snap-ocr-worker.exe') {
                if (-not (Stop-BackgroundHost $processInfo)) { Close-InstalledProcess $processInfo }
            }
        } elseif ($processInfo.ExecutablePath -and $processInfo.CommandLine) {
            $service = Get-ManagedService $processInfo
            if ($service) { $other[$service] = $true }
        }
    }
    foreach ($service in $owned.Keys) {
        if ($other.ContainsKey($service)) { throw "无法区分本安装与其他副本的 $service 后台。" }
        Stop-ManagedService $service
    }
    foreach ($processInfo in @(Get-InstalledProcesses)) {
        if ([IO.Path]::GetFileName($processInfo.ExecutablePath) -ieq 'snap-ocr-worker.exe' -or
            (Get-ManagedService $processInfo)) {
            throw '本安装的后台仍在运行，不能删除程序。'
        }
    }
}

function Stop-AppUpdateServices {
    $services = @{}
    foreach ($processInfo in @(Get-InstalledProcesses)) {
        $service = Get-ManagedService $processInfo
        if (-not $service) {
            throw '秒启工具箱、截图后台或 OCR 命令仍在运行。请等待任务结束并正常退出后重试。'
        }
        if ($service -eq 'meeting-booking' -or $service -eq 'system-pressure') {
            throw '会议预约或系统压力记录仍在运行，请等待任务结束或在主界面安全停止后重试。'
        }
        if ($services.ContainsKey($service)) {
            throw "无法确认本安装的唯一 $service 后台，已停止更新。"
        }
        $services[$service] = $processInfo.ProcessId
    }
    if ($services.Count -ne 0) {
        $instances = @(Get-CimInstance Win32_Process -Filter "Name = 'JchTools.exe'" `
            -Property ProcessId,ExecutablePath,CommandLine)
        foreach ($processInfo in $instances) {
            if ((Test-InstalledImage $processInfo.ExecutablePath)) { continue }
            if (-not $processInfo.ExecutablePath -or -not $processInfo.CommandLine) {
                throw '另一个客户端的安装位置或角色不可核验，已停止更新。'
            }
            $service = Get-ManagedService $processInfo
            if ($service -and $services.ContainsKey($service)) {
                throw "无法区分本安装与其他副本的 $service 后台，已停止更新。"
            }
        }
        # 先让定时后台自己判定空闲；有活动任务时不先停其他服务。
        foreach ($service in @('scheduled-tasks', 'codeagent')) {
            if ($services.ContainsKey($service)) { Stop-ManagedService $service ($services[$service]) }
        }
    }
    if (@(Get-InstalledProcesses).Count -ne 0) {
        throw '本安装仍在使用中，请正常退出后重试。'
    }
}

try {
    if ($Uninstall) {
        Stop-UninstallProcesses
        exit 0
    }
    if ($AppUpdate) {
        Stop-AppUpdateServices
        exit 0
    }
    $services = @{}
    foreach ($processInfo in @(Get-InstalledProcesses)) {
        $null = Stop-BackgroundHost $processInfo
    }
    # 先结束 GUI 及推理/截图等客户进程，防止它们在维护期间再次启动后台。
    foreach ($processInfo in @(Get-InstalledProcesses)) {
        $service = Get-ManagedService $processInfo
        if ($service) { $services[$service] = $true }
        elseif (-not (Stop-BackgroundHost $processInfo)) { Close-InstalledProcess $processInfo }
    }
    foreach ($service in @('codeagent', 'scheduled-tasks', 'system-pressure', 'meeting-booking')) {
        if (-not $services.ContainsKey($service)) { continue }
        # 只运行本次安装包的控制器，不执行可能不认识 --stop 的旧版镜像。
        # 仅对已确认属于本次安装目标的服务发停止请求，不干扰其他副本。
        Stop-ManagedService $service
    }
    # 收尾处理初次快照之后的残留客户进程；受保护服务必须已经自然退出。
    foreach ($processInfo in @(Get-InstalledProcesses)) {
        if (Get-ManagedService $processInfo) { throw '维护服务仍在运行，已停止安装，不强制覆盖旧文件。' }
        if (-not (Stop-BackgroundHost $processInfo)) { Close-InstalledProcess $processInfo }
    }
    $remaining = @(Get-InstalledProcesses)
    foreach ($processInfo in $remaining) {
        if (Get-ManagedService $processInfo) { throw '维护服务重新启动，已停止安装。' }
    }
    # 仅普通客户端残留时通知安装器改用独立目录，不覆盖仍在运行的组件。
    if ($remaining.Count -ne 0) { exit 10 }
    Write-Output '本次安装所属旧进程已全部退出，可以替换文件。'
    exit 0
} catch {
    if ($AppUpdate) { Write-Output "JCHUPDATE_ERROR:$($_.Exception.Message)" }
    Write-Error $_ -ErrorAction Continue
    exit 1
}
