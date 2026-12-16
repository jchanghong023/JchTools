//! 引擎集成测试共用工具：跨进程会话锁。
//!
//! 生产语义是每登录会话至多一个 Xberg（xberg_runtime_windows 的进程扫描执法）。
//! cargo test 会并行运行多个测试二进制，各自派生真实代理与引擎时天然互斥——
//! 用 `.tmp/` 下的锁文件把「需要会话引擎」的测试串行化，互斥由 Windows
//! 独占文件句柄保证。句柄关闭时由系统删除锁文件，存活持有者不会因测试耗时被抢占。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

mod engine_session;
mod process_probe;
pub(super) use engine_session::SessionLock;

/// 仓库根（编译期定位 rustc 夹具源与 .tmp）。
const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// 取根 package 的会话锁；子 package 通过 `#[path]` 复用 engine_session 并显式传仓库根。
///
/// 最多等 180 秒，不按时龄抢占存活持有者；目录、打开或等待失败的 panic 规则不变。
pub(super) fn session_lock() -> SessionLock {
    engine_session::session_lock(Path::new(ROOT))
}

/// 清理本会话残留的引擎与代理（锁内调用）：上一轮失败的孤儿会占住
/// 会话单引擎执法，让下一轮从头就「已有 Xberg」。只结束可证明由测试派生的进程：
/// 引擎与 worker 按测试临时可执行路径过滤；主程序代理须拥有测试临时根下的引擎子进程。
pub(super) fn cleanup_stray_engines() {
    // 原生探测仅检查清场脚本可杀目标的必要条件：测试路径下的 xberg/worker。
    // 用户 GUI 单独存活不触发 PowerShell；查询不确定则保守进入原流程，
    // 最终所有权过滤、清场顺序与等待保持不变。
    if !process_probe::any_test_owned_engine_alive() {
        return;
    }
    // 0) 先停测试派生的截图服务本体：XB-22 常驻看护会把被杀的代理与引擎按自己的
    //    周期重新拉起，只杀代理/引擎永远赢不了。仅匹配测试临时根下的 worker。
    let stop_service = test_owned_service_kill_script();
    // 1) 再杀测试派生的代理。worker 自身位于测试临时根；主程序代理则须
    //    仍拥有一个路径位于测试临时根下的 xberg.exe 子进程，不能只凭
    //    内部命令行参数或与用户 GUI 相同的 JchTools.exe 路径判为测试进程。
    let script = test_owned_broker_kill_script();
    // 2) 清引擎，两遍（防监督者在窗口期重启）。只结束测试派生的 xberg.exe：
    //    可执行文件位于仓库 `.tmp\` 下，或系统临时目录的 tempfile 目录
    //    （`%TEMP%\.tmp*`——本仓测试经 tempfile::tempdir 安装模拟引擎）。
    //    不按映像名全杀：那会误杀用户自行运行的 Xberg（XB-23 同口径：
    //    不操作用户自行启动的其他 Xberg，含真实引擎测试目录）。
    let stop_engine = test_owned_engine_kill_script();
    // 四次清场共用一个 PowerShell 进程；各阶段独立作用域并尽力执行，
    // 任一阶段失败也继续后续扫描，每次仍重新查询 CIM 进程列表。
    let cleanup = format!(
        "& {{ try {{ {stop_service} }} catch {{ }} }}; \
         Start-Sleep -Milliseconds 300; \
         & {{ try {{ {script} }} catch {{ }} }}; \
         Start-Sleep -Milliseconds 400; \
         & {{ try {{ {stop_engine} }} catch {{ }} }}; \
         Start-Sleep -Milliseconds 300; \
         & {{ try {{ {stop_engine} }} catch {{ }} }}; \
         Start-Sleep -Milliseconds 300"
    );
    let _ = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &cleanup,
        ])
        .output();
}

/// 构造匹配测试隔离临时根下可执行文件的 PowerShell 条件（大小写不敏感）。
pub(super) fn test_owned_executable_filter() -> String {
    let prefixes = test_owned_engine_prefixes();
    let [a, b] = &prefixes[..] else {
        unreachable!("测试派生前缀集合固定为两项");
    };
    format!(
        "($_.ExecutablePath -and \
         ($_.ExecutablePath.ToLowerInvariant().StartsWith({a_path}) -or \
         $_.ExecutablePath.ToLowerInvariant().StartsWith({b_path})))",
        a_path = ps_quote(a),
        b_path = ps_quote(b),
    )
}

/// 构造只结束测试临时根下截图服务的 PowerShell 清场脚本。
pub(super) fn test_owned_service_kill_script() -> String {
    let owned_executable = test_owned_executable_filter();
    format!(
        "Get-CimInstance Win32_Process | Where-Object {{ $_.Name -eq 'snap-ocr-worker.exe' -and \
         {owned_executable} -and $_.CommandLine -match '--service' }} | \
         ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}"
    )
}

/// 构造只结束测试派生代理的 PowerShell 清场脚本。
pub(super) fn test_owned_broker_kill_script() -> String {
    let owned_executable = test_owned_executable_filter();
    format!(
        "$ownedTestEngineBrokerIds = @(Get-CimInstance Win32_Process | \
         Where-Object {{ $_.Name -eq 'xberg.exe' -and {owned_executable} }} | \
         ForEach-Object {{ $_.ParentProcessId }}); \
         Get-CimInstance Win32_Process | Where-Object {{ \
         (($_.Name -eq 'JchTools.exe' -and $_.CommandLine -match '--xberg-broker' -and \
         $_.ProcessId -in $ownedTestEngineBrokerIds) -or \
         ($_.Name -eq 'snap-ocr-worker.exe' -and {owned_executable} -and \
         $_.CommandLine -match '--xberg-broker')) }} | \
         ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}"
    )
}

/// 构造「只结束测试派生 xberg.exe」的 PowerShell 清场脚本。
fn test_owned_engine_kill_script() -> String {
    let owned_executable = test_owned_executable_filter();
    format!(
        "Get-CimInstance Win32_Process | Where-Object {{ \
         $_.Name -eq 'xberg.exe' -and {owned_executable} }} | \
         ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}"
    )
}

/// 测试派生引擎路径前缀（小写、反斜杠、正斜杠已归一）：仓库根 `.tmp\` 与
/// `%TEMP%\.tmp`（tempfile::tempdir 的目录前缀）。与
/// [`is_test_owned_engine_path`] 及清场脚本共用同一集合。
fn test_owned_engine_prefixes() -> Vec<String> {
    let repo_tmp = format!("{ROOT}\\.tmp\\").to_lowercase().replace('/', "\\");
    let temp_root = std::env::temp_dir()
        .to_string_lossy()
        .to_lowercase()
        .replace('/', "\\");
    let temp_root = temp_root.trim_end_matches('\\').to_string();
    vec![repo_tmp, format!("{temp_root}\\.tmp")]
}

/// 判定 xberg.exe 可执行路径是否为本仓测试派生（前缀匹配，大小写不敏感、
/// 正斜杠归一）。用户自行运行的 Xberg（任意其他路径）一律不命中。
// 供 process_probe 的原生必要性探测与 tests/engine_cleanup_filter.rs 的过滤
// 判定共用；非 Windows 探测与只编译不启用的测试二进制不直接调用，故按需消警。
#[allow(dead_code)]
pub(super) fn is_test_owned_engine_path(path: &str) -> bool {
    let normalized = path.to_lowercase().replace('/', "\\");
    test_owned_engine_prefixes()
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
}

/// PowerShell 单引号字面量转义（单引号翻倍）。
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// 重入层标记：持有这些标记的进程是外层测试进程的 re-exec 子层，外层已持有
/// 回收 Job（子层经派生自动归属同一 Job）；子层若再自建 Job，其退出会关闭自有
/// Job 句柄、误杀必须比它活得久的常驻代理（capture-pipe 等测试钉死的语义），
/// 因此跳过自建。
fn reexec_layer() -> bool {
    std::env::var_os("JT_XBERG_PIPE_MID").is_some()
        || std::env::var_os("JCHTOOLS_SHARED_CLIENT_ROOT").is_some()
        || std::env::var_os("JT_BACKGROUND_CASE").is_some()
}

/// 回收 Job 句柄（isize 规避裸句柄的 Send 限制；故意静态持有到进程退出，
/// 句柄随进程关闭即触发 KILL_ON_JOB_CLOSE 全树回收）。
static REAPER_JOB: OnceLock<isize> = OnceLock::new();

/// 测试进程孤儿回收根修（缺陷 2026-10-03 两次复现：`--xberg-broker` 代理无
/// 自退条件，扫描式清场与收尾 PID 杀灭均可漏杀，漏杀者存活并锁住构建产物）：
/// 把当前测试进程挂进 JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE 的 Job Object。此后
/// 本测试二进制派生的全部后代（re-exec 层、代理、引擎）经派生自动归属；测试
/// 二进制无论以何种方式退出（正常、panic、超时被 taskkill /T），Windows 连根
/// 回收整棵进程树——漏杀在结构上不可能发生。嵌套 Job 在 Win8+ 合法（CI 步骤
/// 外层 Job 不受影响）；任一调用失败时打印警告并降级为既有扫描清场，不使
/// 测试失败。
pub(super) fn ensure_child_reaper() {
    if reexec_layer() {
        return;
    }
    REAPER_JOB.get_or_init(|| {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: 创建未命名 Job Object，不传任何外部指针。
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            eprintln!("警告：孤儿回收 Job 创建失败，降级为既有扫描清场");
            return 0;
        }
        // SAFETY: JOBOBJECT_EXTENDED_LIMIT_INFORMATION 是纯 C POD 结构，全零初始化合法。
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: job 为刚创建的有效句柄；limits 为本栈纯数据结构，仅本次调用读取。
        let configured = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                u32::try_from(std::mem::size_of_val(&limits)).unwrap(),
            )
        };
        if configured == 0 {
            eprintln!("警告：孤儿回收 Job 参数设置失败，降级为既有扫描清场");
            // SAFETY: job 尚未归属任何进程且仅本函数持有，关闭无回收副作用。
            unsafe { CloseHandle(job) };
            return 0;
        }
        // SAFETY: 无参调用，返回本进程伪句柄，不涉及外部资源。
        let current = unsafe { GetCurrentProcess() };
        // SAFETY: 把自身进程挂入刚配置的 Job；嵌套归属在 Win8+ 合法，失败仅降级。
        let assigned = unsafe { AssignProcessToJobObject(job, current) };
        if assigned == 0 {
            eprintln!("警告：测试进程挂入回收 Job 失败，降级为既有扫描清场");
            // SAFETY: 归属未生效时 job 无成员且仅本函数持有，关闭无副作用。
            unsafe { CloseHandle(job) };
            return 0;
        }
        job as isize
    });
}

/// 非 test-hooks 或动态源仍实际编译：每个完整源路径在当前测试进程内只编译一次。
/// 产物按进程 PID 落在 .tmp/mock-engines/，不会缓存测试结果。
static MOCK_ENGINE_CACHE: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();

/// 仅 Windows test-hooks 使用构建期共享产物；未知动态源保留运行期编译。
fn precompiled_mock_engine(source: &str) -> Option<&'static Path> {
    #[cfg(all(windows, feature = "test-hooks"))]
    {
        let artifact = match source {
            "tests/fixtures/shared_xberg.rs" => env!("JCHTOOLS_TEST_SHARED_ENGINE"),
            "tests/fixtures/shared_xberg_nocap.rs" => env!("JCHTOOLS_TEST_LEGACY_ENGINE"),
            "tests/fixtures/shared_xberg_unknownid.rs" => env!("JCHTOOLS_TEST_UNKNOWN_ENGINE"),
            "tests/fixtures/review_boundary.rs" => env!("JCHTOOLS_TEST_REVIEW_ENGINE"),
            _ => return None,
        };
        Some(Path::new(artifact))
    }
    #[cfg(not(all(windows, feature = "test-hooks")))]
    {
        let _ = source;
        None
    }
}

/// 把模拟引擎复制到用例自己的 `dest`；已知夹具共享不可变构建产物而非每进程 rustc。
pub(super) fn mock_engine_copy(source: &str, dest: &Path) {
    let runtime_compiled;
    let compiled = if let Some(path) = precompiled_mock_engine(source) {
        path
    } else {
        let cache = MOCK_ENGINE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        runtime_compiled = {
            let mut map = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(path) = map.get(source) {
                path.clone()
            } else {
                let path = compile_mock_engine(source);
                map.insert(source.to_string(), path.clone());
                path
            }
        };
        &runtime_compiled
    };
    // 本机安全软件可能在 .exe 刚创建时短暂占用目标文件；有限重试只覆盖夹具复制，
    // 不放宽任何用例断言，也不改变重启/替换的产品路径。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match std::fs::copy(compiled, dest) {
            Ok(_) => break,
            Err(error)
                if error.raw_os_error() == Some(32) && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(error) => panic!(
                "复制模拟引擎失败（{source} -> {}）：{error}",
                dest.display()
            ),
        }
    }
}

/// 编译模拟引擎到 .tmp/mock-engines/<pid>-<stem>.exe（cwd 固定为仓库根，
/// 与夹具源相对路径的既有口径一致）。
fn compile_mock_engine(source: &str) -> PathBuf {
    let stem = Path::new(source)
        .file_stem()
        .map_or_else(|| "mock".into(), |name| name.to_string_lossy().into_owned());
    let out = Path::new(ROOT)
        .join(".tmp/mock-engines")
        .join(format!("{}-{stem}.exe", std::process::id()));
    let _ = std::fs::create_dir_all(out.parent().unwrap());
    let status = std::process::Command::new("rustc")
        .current_dir(ROOT)
        // 与主包一样静态链接 CRT，避免资产存在性夹具中的占位 VCRUNTIME DLL
        // 被 Windows 加载器当作模拟引擎依赖，造成与协议无关的启动失败。
        .args([
            "--edition=2021",
            "-C",
            "target-feature=+crt-static",
            source,
            "-o",
        ])
        .arg(&out)
        .status()
        .unwrap_or_else(|error| panic!("无法启动 rustc（{source}）：{error}"));
    assert!(status.success(), "模拟引擎编译失败（{source}）：{status:?}");
    out
}
