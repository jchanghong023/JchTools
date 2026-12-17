#requires -Version 5.1
# 仅供构建机下载。系统代理对象按每一跳 URL 判断例外，避免继承终端中过期的代理。
function Invoke-JchHttpsDownload {
    param(
        [Parameter(Mandatory)][uri]$Uri,
        [Parameter(Mandatory)][hashtable]$Headers,
        [string]$OutFile
    )
    Add-Type -AssemblyName System.Net.Http
    $handler = [Net.Http.HttpClientHandler]::new()
    $handler.AllowAutoRedirect = $false
    $handler.UseCookies = $false
    $handler.Proxy = [Net.WebRequest]::GetSystemWebProxy()
    $client = [Net.Http.HttpClient]::new($handler)
    try {
        $client.Timeout = [TimeSpan]::FromMinutes(10)
        for ($hop = 0; $hop -le 8; $hop++) {
            if ($Uri.Scheme -ne 'https' -or $Uri.UserInfo) { throw '拒绝不安全的 HTTPS 下载地址。' }
            $request = [Net.Http.HttpRequestMessage]::new([Net.Http.HttpMethod]::Get, $Uri)
            $response = $null
            try {
                foreach ($key in $Headers.Keys) {
                    if ($hop -gt 0 -and $key -eq 'Authorization') { continue }
                    $request.Headers.Add([string]$key, [string]$Headers[$key])
                }
                $response = $client.SendAsync($request, [Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
                if ([int]$response.StatusCode -in 301,302,303,307,308) {
                    if (-not $response.Headers.Location) { throw 'HTTPS 跳转缺少目标。' }
                    $Uri = [uri]::new($Uri, $response.Headers.Location)
                    continue
                }
                if ([int]$response.StatusCode -ne 200) { throw "HTTPS 下载失败，HTTP $([int]$response.StatusCode)" }
                if ($OutFile) {
                    $stream = [IO.File]::Create($OutFile)
                    try {
                        $copy = $response.Content.CopyToAsync($stream)
                        if (-not $copy.Wait($client.Timeout)) { throw 'HTTPS 响应体读取超时。' }
                        $copy.GetAwaiter().GetResult() | Out-Null
                    }
                    finally { $stream.Dispose() }
                    return
                }
                $body = $response.Content.ReadAsStringAsync()
                if (-not $body.Wait($client.Timeout)) { throw 'HTTPS 元数据读取超时。' }
                return ($body.GetAwaiter().GetResult() | ConvertFrom-Json)
            } finally {
                if ($response) { $response.Dispose() }
                $request.Dispose()
            }
        }
        throw 'HTTPS 下载跳转过多。'
    } finally { $client.Dispose() }
}
