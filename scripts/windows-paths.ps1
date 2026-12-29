function ConvertTo-WindowsFileSystemPath([string]$Path) {
    $Path = $Path.Replace('/','\')
    if ($Path.StartsWith('\\?\', [StringComparison]::Ordinal)) {return $Path}
    # 显式 extended-length 路径让 PowerShell 5.1 的创建、复制与校验不依赖
    # LongPathsEnabled；保留本地盘和 UNC 目标，不引入会绕过链接检查的别名。
    $fullPath = [IO.Path]::GetFullPath($Path)
    if ($fullPath.StartsWith('\\', [StringComparison]::Ordinal)) {return '\\?\UNC\' + $fullPath.Substring(2)}
    return '\\?\' + $fullPath
}

function Resolve-WindowsBuildPath([string]$Path) {
    # 目标可以尚不存在；按调用者的 PowerShell 位置解析，而非进程工作目录。
    $provider = $drive = $null
    $resolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath(
        $Path, [ref]$provider, [ref]$drive)
    if ($provider.Name -ne 'FileSystem') {throw "构建路径必须位于文件系统：$Path"}
    return [IO.Path]::GetFullPath($resolved)
}
