#requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$InstallDirectory,
    [Parameter(Mandatory = $true)][string]$ProgramDirectory,
    [Parameter(Mandatory = $true)][string]$CliPath,
    [uint32]$WaitParentId = 0
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
[Console]::OutputEncoding = New-Object Text.UTF8Encoding($false)

# 此脚本只读取进程与会话。空闲控制、冻结和交接由 Rust 控制器处理，
# 看不到退出证据不能报告成功，也不能结束进程或切换到另一个安装目录。
try {
    Import-Module CimCmdlets -ErrorAction Stop
    $root = [IO.Path]::GetFullPath($InstallDirectory).TrimEnd('\')
    $active = [IO.Path]::GetFullPath($ProgramDirectory).TrimEnd('\')
    if ($root.Length -le 3 -or $root -eq [IO.Path]::GetPathRoot($root)) {
        throw '拒绝在磁盘或共享根目录维护。'
    }
    if ($active -ine $root -and ([IO.Path]::GetDirectoryName($active) -ine $root -or
        [IO.Path]::GetFileName($active) -notmatch '^(JchTools|秒启工具箱)-update-[0-9]+$')) {
        throw '实际程序目录不属于本安装。'
    }
    $session = [Diagnostics.Process]::GetCurrentProcess().SessionId
    $images = @($root, $active) | Select-Object -Unique | ForEach-Object {
        Join-Path $_ 'JchTools.exe'
        Join-Path $_ 'JchTools.Background.exe'
        Join-Path $_ 'snap-ocr-worker.exe'
        Join-Path $_ 'jchocr.exe'
        Join-Path $_ 'xberg\xberg.exe'
        Join-Path $_ 'resources\7zip\7z.exe'
    }
    if ($CliPath -ne '-') { $images += [IO.Path]::GetFullPath($CliPath) }

    if ($WaitParentId -ne 0) {
        $initiator = $null
        try {
            try { $initiator = [Diagnostics.Process]::GetProcessById([int]$WaitParentId) }
            catch [ArgumentException] { } # Rust 已校验交接身份；此处只等待进程释放。
            if ($null -ne $initiator -and -not $initiator.HasExited) {
                if ($initiator.SessionId -ne $session -or
                    $initiator.MainModule.FileName -ine (Join-Path $active 'JchTools.exe')) {
                    throw '更新发起进程的会话或实际映像与本安装不一致。'
                }
                Write-Output "等待应用发起方释放程序文件 PID=$WaitParentId"
                if (-not $initiator.WaitForExit(10000)) {
                    throw '更新发起方未按期退出，未替换程序文件。'
                }
            }
        } finally {
            if ($null -ne $initiator) { $initiator.Dispose() }
        }
    }

    $filter = "Name='JchTools.exe' OR Name='JchTools.Background.exe' OR Name='snap-ocr-worker.exe' OR Name='jchocr.exe' OR Name='xberg.exe' OR Name='7z.exe'"
    $items = @(Get-CimInstance Win32_Process -Filter $filter -OperationTimeoutSec 8 `
        -Property Name,ProcessId,ParentProcessId,ExecutablePath,SessionId,CommandLine)
    $byId = @{}
    foreach ($item in $items) { $byId[[uint32]$item.ProcessId] = $item }
    $blockers = [Collections.Generic.List[string]]::new()
    foreach ($item in $items) {
        $id = $item.ProcessId
        if (-not $item.ExecutablePath) {
            if ($item.Name -ieq '7z.exe') { continue } # 非本产品专属映像；另行核对实际文件是否占用。
            # 其他登录会话中无权限读取路径的同名进程无法证明属于本安装，不据此阻塞本会话维护。
            if ($item.SessionId -ne $session) { continue }
            $blockers.Add("无法核实 $($item.Name) PID=$id 会话=$($item.SessionId) 的实际映像")
            continue
        }
        $image = [IO.Path]::GetFullPath($item.ExecutablePath)
        # 跨安装树的共享引擎可能来自用户资产目录；不能仅因路径不在程序目录就当成已退出。
        $sharedEngine = $item.Name -ieq 'xberg.exe' -and
            $item.CommandLine -match '\bworker\b.*--no-config-discovery.*--config-json'
        $owner = $byId[[uint32]$item.ParentProcessId]
        $ownedArchive = $item.Name -ieq '7z.exe' -and $null -ne $owner -and
            $images -icontains $owner.ExecutablePath
        if ($sharedEngine -and $null -ne $owner -and $owner.ExecutablePath -and
            $images -inotcontains $owner.ExecutablePath) {
            $sharedEngine = $false # 已确认来自其他安装的进程不是本轮替换对象。
        }
        if ($images -inotcontains $image -and -not $ownedArchive -and -not $sharedEngine) { continue }
        $process = $null
        try {
            try { $process = [Diagnostics.Process]::GetProcessById([int]$id) }
            catch [ArgumentException] { continue }
            if ($process.HasExited) { continue }
            $actual = $process.MainModule.FileName
            if ($actual -ine $image -or $process.SessionId -ne $item.SessionId) {
                $blockers.Add("进程身份发生变化 PID=$id，不能确认安全退出")
            } elseif ($process.SessionId -ne $session) {
                $blockers.Add("其他登录会话仍在使用 $actual PID=$id 会话=$($process.SessionId)")
            } else {
                $blockers.Add("仍在运行：$actual PID=$id 会话=$session")
            }
        } catch {
            $blockers.Add("不能核实进程 $image PID=$id：$($_.Exception.Message)")
        } finally {
            if ($null -ne $process) { $process.Dispose() }
        }
    }
    if ($blockers.Count -ne 0) {
        foreach ($blocker in $blockers) { Write-Output $blocker }
        throw ($blockers[0] + '。请等待任务终态，并从托盘正常退出秒启工具箱或关闭相关命令后重新发起维护。')
    }
    Write-Output "已复核实际映像与会话：安装根=$root 程序目录=$active 会话=$session；未发现仍在使用的组件。"
    exit 0
} catch {
    Write-Output ('JCHUPDATE_ERROR:' + $_.Exception.Message)
    exit 1
}
