#include "host.h"
#include "resources.h"

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <cwchar>
#include <string_view>
#include <vector>
#include <objbase.h>
#include <shobjidl.h>
#include <sddl.h>
#include <shlguid.h>
#include <shlobj.h>

namespace {
class Handle {
    HANDLE value_;
public:
    explicit Handle(HANDLE value = nullptr) : value_(value) {}
    ~Handle() { if (*this) CloseHandle(value_); }
    Handle(const Handle&) = delete;
    Handle& operator=(const Handle&) = delete;
    HANDLE get() const { return value_; }
    explicit operator bool() const { return value_ && value_ != INVALID_HANDLE_VALUE; }
};

class PrivateAccess {
    PSECURITY_DESCRIPTOR descriptor_ = nullptr;
public:
    PrivateAccess() {
        HANDLE raw = nullptr;
        if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw)) return;
        Handle token(raw);
        DWORD bytes = 0;
        GetTokenInformation(token.get(), TokenUser, nullptr, 0, &bytes);
        if (!bytes) return;
        std::vector<unsigned char> buffer(bytes);
        if (!GetTokenInformation(token.get(), TokenUser, buffer.data(), bytes, &bytes)) return;
        const auto* user = reinterpret_cast<const TOKEN_USER*>(buffer.data());
        LPWSTR sid = nullptr;
        if (!ConvertSidToStringSidW(user->User.Sid, &sid)) return;
        const auto permissions = std::wstring(L"D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;") + sid + L")";
        LocalFree(sid);
        ConvertStringSecurityDescriptorToSecurityDescriptorW(permissions.c_str(), SDDL_REVISION_1, &descriptor_, nullptr);
    }
    ~PrivateAccess() { if (descriptor_) LocalFree(descriptor_); }
    PrivateAccess(const PrivateAccess&) = delete;
    PrivateAccess& operator=(const PrivateAccess&) = delete;
    PSECURITY_DESCRIPTOR get() const { return descriptor_; }
};

std::wstring uniqueName() {
    GUID guid{};
    wchar_t id[39]{};
    if (FAILED(CoCreateGuid(&guid)) || !StringFromGUID2(guid, id, ARRAYSIZE(id))) return {};
    return std::wstring(L"JchTools-") + id;
}

std::wstring quoted(std::wstring_view argument) {
    std::wstring out = L"\"";
    size_t slashes = 0;
    for (const wchar_t c : argument) {
        if (c == L'\\') { ++slashes; continue; }
        out.append(c == L'"' ? slashes * 2 + 1 : slashes, L'\\');
        slashes = 0;
        out += c;
    }
    out.append(slashes * 2, L'\\');
    return out + L'"';
}

std::wstring volumeOf(const std::wstring& path) {
    wchar_t volume[MAX_PATH]{};
    if (GetVolumePathNameW(path.c_str(), volume, ARRAYSIZE(volume))) return volume;
    return path.size() >= 3 && path[1] == L':' ? path.substr(0, 3) : std::wstring{};
}

bool diskFull(DWORD error) { return error == ERROR_DISK_FULL || error == ERROR_HANDLE_DISK_FULL; }

bool samePath(const std::wstring& left, const std::wstring& right) {
    return _wcsicmp(left.c_str(), right.c_str()) == 0;
}

std::wstring systemTemp() {
    wchar_t temp[MAX_PATH]{};
    const DWORD length = GetTempPathW(ARRAYSIZE(temp), temp);
    return length && length < ARRAYSIZE(temp) ? absoluteDirectory(temp) : std::wstring{};
}

std::wstring existingPlainDirectory(std::wstring path) {
    std::wstring candidate;
    while (!path.empty()) {
        if (path.size() == 2 && path[1] == L':') path += L'\\';
        const DWORD attr = GetFileAttributesW(path.c_str());
        if (attr != INVALID_FILE_ATTRIBUTES) {
            if (!(attr & FILE_ATTRIBUTE_DIRECTORY) || attr & FILE_ATTRIBUTE_REPARSE_POINT) return {};
            if (candidate.empty()) candidate = path;
        } else if (GetLastError() != ERROR_FILE_NOT_FOUND && GetLastError() != ERROR_PATH_NOT_FOUND) return {};
        if (path.size() <= 3) break;
        path = parentDirectory(path);
    }
    return candidate;
}

bool logWritable(const std::wstring& path) {
    Handle file(CreateFileW(path.c_str(), FILE_APPEND_DATA, FILE_SHARE_READ, nullptr, OPEN_ALWAYS,
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT, nullptr));
    BY_HANDLE_FILE_INFORMATION info{};
    return file && GetFileInformationByHandle(file.get(), &info) &&
        !(info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT));
}

bool lacksBytes(const Options& options, const std::wstring& path, uint64_t required) {
    ULARGE_INTEGER available{};
    if (!GetDiskFreeSpaceExW(path.c_str(), &available, nullptr, nullptr)) {
        logFact(options, L"space_query_unavailable error=" + std::to_wstring(GetLastError()) + L" path=" + path);
        return false;
    }
    if (available.QuadPart >= required) return false;
    logFact(options, L"space_insufficient available=" + std::to_wstring(available.QuadPart) +
        L" required=" + std::to_wstring(required) + L" path=" + path);
    return true;
}

DWORD writeAll(HANDLE file, const void* bytes, DWORD size) {
    const auto* data = static_cast<const unsigned char*>(bytes);
    for (DWORD offset = 0; offset < size;) {
        const DWORD chunk = (std::min)(size - offset, 1024UL * 1024UL);
        DWORD written = 0;
        if (!WriteFile(file, data + offset, chunk, &written, nullptr)) return GetLastError();
        if (!written) return ERROR_WRITE_FAULT;
        offset += written;
    }
    return FlushFileBuffers(file) ? ERROR_SUCCESS : GetLastError();
}

std::wstring readMarker(const std::wstring& path) {
    Handle file(CreateFileW(path.c_str(), GENERIC_READ, FILE_SHARE_READ, nullptr, OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN, nullptr));
    if (!file || GetFileType(file.get()) != FILE_TYPE_DISK) return {};
    BY_HANDLE_FILE_INFORMATION info{};
    if (!GetFileInformationByHandle(file.get(), &info) ||
        (info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) ||
        info.nFileSizeHigh || !info.nFileSizeLow || info.nFileSizeLow > 32768) return {};
    std::string utf8(info.nFileSizeLow, '\0');
    DWORD size = 0;
    if (!ReadFile(file.get(), utf8.data(), info.nFileSizeLow, &size, nullptr) || size != info.nFileSizeLow) return {};
    const int offset = utf8.compare(0, 3, "\xef\xbb\xbf") == 0 ? 3 : 0;
    const int count = static_cast<int>(size) - offset;
    if (count <= 0 || utf8.find_first_of("\r\n\0", 0, 3) != std::string::npos) return {};
    const int len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8.data() + offset, count, nullptr, 0);
    if (!len) return {};
    std::wstring text(static_cast<size_t>(len), L'\0');
    if (MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8.data() + offset, count, text.data(), len) != len) return {};
    return text;
}

bool regularExecutable(const std::wstring& path) {
    const DWORD attr = GetFileAttributesW(path.c_str());
    return attr != INVALID_FILE_ATTRIBUTES && !(attr & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT));
}

bool verifiedExecutable(const std::wstring& path) {
    const auto root = parentDirectory(path);
    if (root.empty() || path.size() <= root.size() + 1 ||
        _wcsicmp(path.c_str() + root.size() + 1, L"JchTools.exe") != 0 ||
        _wcsicmp(root.c_str(), absoluteDirectory(root).c_str()) != 0 || !regularExecutable(path)) return false;
    // 必须与工作进程提交的当前用户入口一致，不能凭旧文件或裸路径运行程序。
    wchar_t active[32768]{};
    DWORD size = sizeof active;
    return RegGetValueW(HKEY_CURRENT_USER, L"Software\\JchTools", L"InstallDir", RRF_RT_REG_SZ,
        nullptr, active, &size) == ERROR_SUCCESS && _wcsicmp(active, root.c_str()) == 0;
}

bool verifiedStartLink(const std::wstring& path, const std::wstring& executable) {
    if (!regularExecutable(path)) return false;
    IShellLinkW* link = nullptr;
    if (FAILED(CoCreateInstance(CLSID_ShellLink, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&link)))) return false;
    IPersistFile* persist = nullptr;
    bool verified = false;
    if (SUCCEEDED(link->QueryInterface(IID_PPV_ARGS(&persist)))) {
        wchar_t target[MAX_PATH]{}, args[32]{};
        verified = SUCCEEDED(persist->Load(path.c_str(), STGM_READ)) &&
            SUCCEEDED(link->GetPath(target, ARRAYSIZE(target), nullptr, 0)) &&
            SUCCEEDED(link->GetArguments(args, ARRAYSIZE(args))) && !*args && samePath(target, executable);
        persist->Release();
    }
    link->Release();
    return verified;
}

void removePrivateTree(const std::wstring& path) {
    // 清理本轮独占目录；遇到重解析点只删除链接本身。
    WIN32_FIND_DATAW item{};
    const HANDLE it = FindFirstFileW((path + L"\\*").c_str(), &item);
    if (it != INVALID_HANDLE_VALUE) {
        do {
            if (wcscmp(item.cFileName, L".") == 0 || wcscmp(item.cFileName, L"..") == 0) continue;
            const auto child = path + L"\\" + item.cFileName;
            if (item.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) {
                if (item.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) RemoveDirectoryW(child.c_str());
                else removePrivateTree(child);
            } else {
                DeleteFileW(child.c_str());
            }
        } while (FindNextFileW(it, &item));
        FindClose(it);
    }
    RemoveDirectoryW(path.c_str());
}

struct PrivateDirectory {
    std::wstring path;
    ~PrivateDirectory() { if (!path.empty()) removePrivateTree(path); }
};

std::vector<wchar_t> workerEnvironment(const std::wstring& directory) {
    LPWCH inherited = GetEnvironmentStringsW();
    if (!inherited) return {};
    std::vector<std::wstring> entries;
    for (const wchar_t* p = inherited; *p; p += wcslen(p) + 1) {
        if (_wcsnicmp(p, L"TEMP=", 5) && _wcsnicmp(p, L"TMP=", 4)) entries.emplace_back(p);
    }
    FreeEnvironmentStringsW(inherited);
    entries.push_back(L"TEMP=" + directory);
    entries.push_back(L"TMP=" + directory);
    std::sort(entries.begin(), entries.end(), [](const auto& a, const auto& b) { return _wcsicmp(a.c_str(), b.c_str()) < 0; });
    std::vector<wchar_t> block;
    for (const auto& value : entries) block.insert(block.end(), value.c_str(), value.c_str() + value.size() + 1);
    block.push_back(L'\0');
    return block;
}

struct PrivateDesktop {
    std::wstring name = uniqueName();
    HDESK handle = name.empty() ? nullptr : CreateDesktopW(name.c_str(), nullptr, nullptr, 0, GENERIC_ALL, nullptr);
    ~PrivateDesktop() { if (handle) CloseDesktop(handle); }
};

struct Modal { HWND window = nullptr; DWORD pid = 0; std::wstring kind, title; };
BOOL CALLBACK findUnexpectedDialog(HWND window, LPARAM raw) {
    if (!IsWindowVisible(window) || !IsWindowEnabled(window)) return TRUE;
    wchar_t kind[64]{};
    GetClassNameW(window, kind, ARRAYSIZE(kind));
    // 只认 Win32 消息框；Inno 在 Exec 等阶段会创建 TWindowDisabler-Window 等辅助窗口。
    if (wcscmp(kind, L"#32770") != 0) return TRUE;
    auto& modal = *reinterpret_cast<Modal*>(raw);
    modal.window = window;
    modal.kind = kind;
    wchar_t title[512]{};
    GetWindowTextW(window, title, ARRAYSIZE(title));
    modal.title = title;
    GetWindowThreadProcessId(window, &modal.pid);
    return FALSE;
}

std::wstring oneLine(const std::wstring& value, size_t limit = 240) {
    std::wstring result;
    result.reserve((std::min)(value.size(), limit));
    for (const wchar_t c : value) {
        if (result.size() >= limit) break;
        result.push_back(c < 0x20 || c == 0x7f ? L' ' : c);
    }
    return result;
}

struct DialogEvidence {
    bool diskFull = false;
    bool tempFailure = false;
    bool pathFailure = false;
    bool logFailure = false;
    bool hasStatic = false;
    std::wstring text;
};

bool containsDiskFullError(std::wstring_view message) {
    return message.find(L"错误 112:") != std::wstring_view::npos ||
        message.find(L"错误 39:") != std::wstring_view::npos ||
        message.find(L"错误 112：") != std::wstring_view::npos ||
        message.find(L"错误 39：") != std::wstring_view::npos ||
        message.find(L"磁盘空间不足") != std::wstring_view::npos;
}

BOOL CALLBACK collectDialogEvidence(HWND child, LPARAM raw) {
    wchar_t kind[16]{};
    if (!GetClassNameW(child, kind, ARRAYSIZE(kind)) || _wcsicmp(kind, L"Static") != 0) return TRUE;
    wchar_t text[2048]{};
    // 只读取本轮隔离桌面上的静态文本，绝不向对话框发送选择或关闭指令。
    if (!SendMessageTimeoutW(child, WM_GETTEXT, ARRAYSIZE(text), reinterpret_cast<LPARAM>(text),
        SMTO_ABORTIFHUNG | SMTO_BLOCK, 100, nullptr)) return TRUE;
    const std::wstring_view message(text);
    auto& evidence = *reinterpret_cast<DialogEvidence*>(raw);
    evidence.hasStatic = true;
    if (evidence.text.empty()) evidence.text = oneLine(std::wstring(message));
    constexpr std::wstring_view prefix = L"无法创建临时文件。安装程序已中止。";
    if (message.substr(0, prefix.size()) == prefix) {
        evidence.tempFailure = true;
        const auto tail = message.substr(prefix.size());
        const auto start = tail.find_first_not_of(L"\r\n");
        if (start != tail.npos) {
            const auto error = tail.substr(start);
            if (error.substr(0, 8) == L"错误 112: " || error.substr(0, 7) == L"错误 39: ") {
                evidence.diskFull = true;
                return FALSE;
            }
        }
    }
    if (message.find(L"无法创建临时文件") != std::wstring_view::npos) evidence.tempFailure = true;
    for (std::wstring_view phrase : {L"在目标目录创建文件", L"无法创建目录", L"尝试复制下列文件",
        L"尝试重命名下列目标目录", L"拒绝访问", L"设备未就绪", L"设备不识别此命令"}) {
        if (message.find(phrase) != std::wstring_view::npos) evidence.pathFailure = true;
    }
    if (message.find(L"日志文件") != std::wstring_view::npos ||
        message.find(L"log file") != std::wstring_view::npos) evidence.logFailure = true;
    if (containsDiskFullError(message)) {
        evidence.diskFull = true;
        return FALSE;
    }
    return TRUE;
}

bool dialogTitleIndicatesDiskFull(HWND window) {
    wchar_t title[512]{};
    if (!GetWindowTextW(window, title, ARRAYSIZE(title))) return false;
    return containsDiskFullError(title);
}

// 如 pinned 6.5.4 Shared.Struct.pas 所定义，仅读取引导器实际要解压的程序字节数。
DWORD loaderBytes(const std::wstring& executable) {
    HMODULE image = LoadLibraryExW(executable.c_str(), nullptr, LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE);
    if (!image) return 0;
    const auto resource = FindResourceW(image, MAKEINTRESOURCEW(11111), RT_RCDATA);
    DWORD size = 0;
    if (resource && SizeofResource(image, resource) == 64) {
        const auto* bytes = static_cast<const unsigned char*>(LockResource(LoadResource(image, resource)));
        constexpr unsigned char magic[] = {'r','D','l','P','t','S',0xcd,0xe6,0xd7,0x7b,0x0b,0x2a,2,0,0,0};
        if (bytes && memcmp(bytes, magic, sizeof magic) == 0) memcpy(&size, bytes + 32, sizeof size);
    }
    FreeLibrary(image);
    return size;
}

Result retryResult(Retry retry, const std::wstring& path, bool exhausted = false) {
    Result result;
    result.retry = retry;
    result.failedPath = path;
    if (exhausted) {
        result.outcome = Outcome::diskFull;
        result.volume = volumeOf(path);
    }
    return result;
}

Result executeWorker(const Options& options, const std::wstring& directory, const std::wstring& executable,
    const std::wstring& destination, bool strict, bool withLog, size_t attempt) {
    PrivateDesktop desktop;
    Handle job(CreateJobObjectW(nullptr, nullptr));
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION config{};
    config.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    auto environment = workerEnvironment(directory);
    if (!desktop.handle || !job || environment.empty() ||
        !SetInformationJobObject(job.get(), JobObjectExtendedLimitInformation, &config, sizeof config)) {
        logFact(options, L"worker_isolation_unavailable error=" + std::to_wstring(GetLastError()));
        return {};
    }
    std::wstring tasks;
    if (options.desktop) tasks = L"desktopicon";
    if (options.quickLaunch) tasks += tasks.empty() ? L"quicklaunchicon" : L",quicklaunchicon";
    auto command = quoted(executable) + L" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /LANG=chinesesimplified /DIR=" + quoted(destination)
        + L" /TASKS=" + quoted(tasks) + L" /JchUpdateSource=" + quoted(options.source)
        + L" /JchInstallSource=" + quoted(options.directory);
    if (strict) command += L" /JchInstallStrictRoot";
    if (options.update) command += L" /JchUpdate";
    if (!options.diagnostic.empty()) command += L" /JchUpdateDiagnostic=" + options.diagnostic;
    if (!options.parent.empty()) command += L" /JchUpdateParent=" + quoted(options.parent);
    if (!options.lease.empty()) command += L" /JchUpdateLease=" + quoted(options.lease);
    const auto log = options.logPath + (attempt == 1 ? std::wstring{} : L"." + std::to_wstring(attempt)) + L".inno.log";
    const bool explicitLog = withLog && !options.logPath.empty() && logWritable(log);
    if (explicitLog) command += L" /LOG=" + quoted(log);
    else if (withLog && !options.logPath.empty()) logFact(options, L"inno_log_unavailable path=" + log);
    STARTUPINFOW startup{};
    startup.cb = sizeof startup;
    startup.lpDesktop = desktop.name.data();
    PROCESS_INFORMATION started{};
    if (!CreateProcessW(executable.c_str(), command.data(), nullptr, nullptr, FALSE,
        CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW, environment.data(),
        directory.c_str(), &startup, &started)) {
        const DWORD error = GetLastError();
        logFact(options, L"worker_create_failed error=" + std::to_wstring(error));
        return diskFull(error) ? retryResult(Retry::temporary, directory, true) : Result{};
    }
    Handle process(started.hProcess), thread(started.hThread);
    if (!AssignProcessToJobObject(job.get(), process.get()) || ResumeThread(thread.get()) == static_cast<DWORD>(-1)) {
        const DWORD error = GetLastError();
        // 仅终止仍挂起且由本进程创建的工作进程。
        TerminateProcess(process.get(), 0);
        WaitForSingleObject(process.get(), 5000);
        logFact(options, L"worker_containment_failed error=" + std::to_wstring(error));
        return {};
    }
    logFact(options, L"worker_started pid=" + std::to_wstring(started.dwProcessId) + L" temp=" + directory +
        L" target=" + destination + (explicitLog ? L" log=" + log : L" log=unavailable"));
    Modal seen{};
    ULONGLONG deadline = 0;
    bool terminated = false;
    for (;;) {
        const DWORD status = WaitForSingleObject(process.get(), 250);
        if (status == WAIT_OBJECT_0) break;
        if (status != WAIT_TIMEOUT) return {};
        Modal current{};
        EnumDesktopWindows(desktop.handle, findUnexpectedDialog, reinterpret_cast<LPARAM>(&current));
        const auto now = GetTickCount64();
        if (!current.window || current.window != seen.window || current.pid != seen.pid) {
            seen = current;
            deadline = now + 8000;
        } else if (now >= deadline) {
            // 原生引导器或安装引擎可能停在消息框。只检查此轮的私有桌面并收回此轮作业。
            DialogEvidence evidence;
            EnumChildWindows(current.window, collectDialogEvidence, reinterpret_cast<LPARAM>(&evidence));
            if (dialogTitleIndicatesDiskFull(current.window)) evidence.diskFull = true;
            const bool ownLoader = current.pid == started.dwProcessId;
            logFact(options, L"worker_modal_timeout pid=" + std::to_wstring(current.pid) +
                L" class=" + oneLine(current.kind) + L" title=" + oneLine(current.title) +
                L" text=" + oneLine(evidence.text) + L" static=" + (evidence.hasStatic ? L"1" : L"0") +
                L" loader=" + (ownLoader ? L"1" : L"0") +
                (evidence.diskFull ? L" disk_full=1" : L" disk_full=0"));
            TerminateJobObject(job.get(), 0);
            WaitForSingleObject(process.get(), 5000);
            terminated = true;
            const auto selected = absoluteDirectory(readMarker(directory + L"\\deployment-root"));
            if (explicitLog && selected.empty() && evidence.logFailure) return retryResult(Retry::log, log);
            if (evidence.tempFailure || (ownLoader && evidence.diskFull))
                return retryResult(Retry::temporary, directory, evidence.diskFull);
            if (!selected.empty() && (evidence.diskFull || evidence.pathFailure))
                return retryResult(Retry::destination, selected, evidence.diskFull);
            break;
        }
    }
    DWORD exit = 0;
    if (terminated) {
        if (GetExitCodeProcess(process.get(), &exit))
            logFact(options, L"worker_terminated reason=modal_timeout internal=" + std::to_wstring(exit));
    } else if (GetExitCodeProcess(process.get(), &exit)) {
        logFact(options, L"worker_exited internal=" + std::to_wstring(exit));
    }
    const auto fact = readMarker(directory + L"\\installed.result");
    const auto selected = absoluteDirectory(readMarker(directory + L"\\deployment-root"));
    if (fact == L"disk_full" || fact == L"temporary_disk_full") {
        const auto reported = absoluteDirectory(readMarker(directory + L"\\disk-volume"));
        const bool temporary = fact == L"temporary_disk_full";
        const auto& actual = temporary ? directory : (!selected.empty() ? selected : destination);
        auto result = retryResult(temporary ? Retry::temporary : Retry::destination, actual, true);
        if (!reported.empty()) result.volume = volumeOf(reported);
        logFact(options, L"worker_disk_full volume=" + result.volume);
        return result;
    }
    if (fact == L"destination_unwritable") return retryResult(Retry::destination, selected.empty() ? destination : selected);
    Result result;
    if (verifiedExecutable(fact) && verifiedStartLink(readMarker(directory + L"\\verified-start-link"), fact)) {
        result.outcome = Outcome::completed;
        result.executable = fact;
        result.canLaunch = GetFileAttributesW((directory + L"\\no-launch").c_str()) == INVALID_FILE_ATTRIBUTES &&
            GetLastError() == ERROR_FILE_NOT_FOUND;
        logFact(options, L"worker_verified executable=" + fact + (result.canLaunch ? L" launch=allowed" : L" launch=blocked"));
    } else {
        logFact(options, L"worker_no_verified_result marker=" + directory + L"\\installed.result");
        // Inno 在静默模式下可能不显示文件写入对话框，只留下安装阶段失败代码。
        if (exit == 4 && !selected.empty() && fact.empty())
            return retryResult(Retry::destination, selected);
    }
    return result;
}
} // namespace

std::wstring localDirectory() {
    PWSTR folder = nullptr;
    if (FAILED(SHGetKnownFolderPath(FOLDERID_LocalAppData, KF_FLAG_DONT_VERIFY, nullptr, &folder))) return {};
    std::wstring result(folder);
    CoTaskMemFree(folder);
    return result;
}

std::wstring parentDirectory(const std::wstring& path) {
    const auto split = path.find_last_of(L'\\');
    return split == std::wstring::npos ? std::wstring{} : path.substr(0, split);
}

std::wstring absoluteDirectory(const std::wstring& path) {
    if (path.size() < 3 || path[1] != L':' || (path[2] != L'\\' && path[2] != L'/') ||
        path.find_first_of(L"\"*?<>|\r\n", 3) != std::wstring::npos || path.find(L':', 2) != std::wstring::npos) return {};
    wchar_t full[MAX_PATH]{};
    const DWORD count = GetFullPathNameW(path.c_str(), ARRAYSIZE(full), full, nullptr);
    if (!count || count >= ARRAYSIZE(full)) return {};
    std::wstring result(full, count);
    while (result.size() > 3 && result.back() == L'\\') result.pop_back();
    return result;
}

void prepareLogging(Options& options) {
    const auto disabled = options.local.empty();
    const auto primary = disabled ? std::wstring{} : options.local + L"\\JchTools\\logs";
    const auto localTemp = disabled ? std::wstring{} : options.local + L"\\Temp";
    if (!primary.empty()) {
        CreateDirectoryW((options.local + L"\\JchTools").c_str(), nullptr);
        CreateDirectoryW(primary.c_str(), nullptr);
    }
    FILETIME started{};
    GetSystemTimeAsFileTime(&started);
    const auto ticks = (static_cast<ULONGLONG>(started.dwHighDateTime) << 32) | started.dwLowDateTime;
    const auto id = options.diagnostic.empty() ? std::to_wstring(ticks) + L"-" +
        std::to_wstring(GetCurrentProcessId()) : options.diagnostic;
    for (const auto& base : {primary, localTemp, systemTemp()}) {
        if (base.empty() || !samePath(existingPlainDirectory(base), base)) continue;
        const auto path = base + L"\\installer-" + id + L".log";
        if (logWritable(path)) {
            options.logPath = path;
            if (base != primary) logFact(options, L"log_directory_fallback primary=" + primary + L" actual=" + base);
            return;
        }
    }
}

void logFact(const Options& options, const std::wstring& fact) {
    if (options.logPath.empty()) return;
    SYSTEMTIME utc{};
    GetSystemTime(&utc);
    wchar_t date[32]{};
    swprintf_s(date, L"%04u-%02u-%02uT%02u:%02u:%02uZ", static_cast<unsigned>(utc.wYear), static_cast<unsigned>(utc.wMonth),
        static_cast<unsigned>(utc.wDay), static_cast<unsigned>(utc.wHour), static_cast<unsigned>(utc.wMinute), static_cast<unsigned>(utc.wSecond));
    const auto line = std::wstring(date) + L" pid=" + std::to_wstring(GetCurrentProcessId()) + L" " + fact + L"\r\n";
    const int count = WideCharToMultiByte(CP_UTF8, 0, line.data(), static_cast<int>(line.size()), nullptr, 0, nullptr, nullptr);
    if (!count) return;
    std::string utf8(count, '\0');
    WideCharToMultiByte(CP_UTF8, 0, line.data(), static_cast<int>(line.size()), utf8.data(), count, nullptr, nullptr);
    Handle file(CreateFileW(options.logPath.c_str(), FILE_APPEND_DATA, FILE_SHARE_READ, nullptr, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr));
    if (file) {
        DWORD written = 0;
        WriteFile(file.get(), utf8.data(), static_cast<DWORD>(count), &written, nullptr);
    }
}

void publishReceipt(const Options& options, Outcome outcome) {
    const char* value = outcome == Outcome::completed ? "completed" : outcome == Outcome::cancelled ? "cancelled" :
        outcome == Outcome::diskFull ? "disk_full" : "closed";
    logFact(options, L"terminal=" + std::wstring(value, value + strlen(value)));
    if (options.diagnostic.empty()) return;
    const auto path = parentDirectory(options.source) + L"\\installer-" + options.diagnostic + L".result";
    const auto staging = path + L"." + std::to_wstring(GetCurrentProcessId()) + L".tmp";
    DWORD error = ERROR_SUCCESS;
    {
        Handle file(CreateFileW(staging.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, nullptr));
        if (!file) { logFact(options, L"receipt_create_failed error=" + std::to_wstring(GetLastError())); return; }
        error = writeAll(file.get(), value, static_cast<DWORD>(strlen(value)));
    }
    if (error == ERROR_SUCCESS && !MoveFileExW(staging.c_str(), path.c_str(), MOVEFILE_WRITE_THROUGH)) error = GetLastError();
    if (error != ERROR_SUCCESS) {
        DeleteFileW(staging.c_str());
        logFact(options, L"receipt_publish_failed error=" + std::to_wstring(error));
    }
}

Result runWorker(HINSTANCE instance, const Options& options) {
    const HRSRC resource = FindResourceW(instance, MAKEINTRESOURCEW(ID_WORKER), RT_RCDATA);
    const DWORD size = resource ? SizeofResource(instance, resource) : 0;
    const void* payload = resource ? LockResource(LoadResource(instance, resource)) : nullptr;
    if (!size || !payload) {
        logFact(options, L"worker_resource_missing");
        publishReceipt(options, Outcome::closed);
        return {};
    }
    const std::wstring candidates[] = {
        systemTemp(), options.local.empty() ? std::wstring{} : options.local + L"\\Temp",
        options.local, existingPlainDirectory(options.directory),
    };
    const HRESULT com = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    struct ComScope { HRESULT status; ~ComScope() { if (SUCCEEDED(status)) CoUninitialize(); } } comScope{com};
    PWSTR roaming = nullptr;
    std::wstring otherRoot;
    if (SUCCEEDED(SHGetKnownFolderPath(FOLDERID_RoamingAppData, KF_FLAG_DONT_VERIFY, nullptr, &roaming))) {
        otherRoot = std::wstring(roaming) + L"\\秒启工具箱";
        CoTaskMemFree(roaming);
    }
    const std::wstring destinations[] = {
        options.directory, options.local.empty() ? std::wstring{} : options.local + L"\\Programs\\秒启工具箱",
        options.local.empty() ? std::wstring{} : options.local + L"\\秒启工具箱", otherRoot,
    };
    size_t destination = 0, attempt = 0;
    std::vector<std::wstring> rejected;
    const auto name = uniqueName();
    PrivateAccess access;
    if (name.empty() || !access.get()) {
        logFact(options, L"worker_temp_security_unavailable error=" + std::to_wstring(GetLastError()));
        publishReceipt(options, Outcome::closed);
        return {};
    }
    SECURITY_ATTRIBUTES attributes{sizeof attributes, access.get(), FALSE};
    Result spaceFailure;
    bool hasSpaceFailure = false;
    for (size_t i = 0; i < ARRAYSIZE(candidates); ++i) {
        const auto& base = candidates[i];
        if (base.empty() || std::any_of(candidates, candidates + i,
            [&](const auto& inspected) { return samePath(inspected, base); })) continue;
        if (lacksBytes(options, base, size)) {
            spaceFailure = retryResult(Retry::temporary, base, true);
            hasSpaceFailure = true;
            continue;
        }
        const auto dir = base + (base.back() == L'\\' ? L"" : L"\\") + name;
        if (!CreateDirectoryW(dir.c_str(), &attributes)) {
            const DWORD error = GetLastError();
            if (diskFull(error)) {
                spaceFailure = retryResult(Retry::temporary, base, true);
                hasSpaceFailure = true;
            }
            logFact(options, L"worker_temp_create_failed error=" + std::to_wstring(error) + L" path=" + dir);
            continue;
        }
        PrivateDirectory owned{dir};
        const auto executable = dir + L"\\worker.exe";
        DWORD error;
        {
            Handle file(CreateFileW(executable.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, nullptr));
            error = file ? writeAll(file.get(), payload, size) : GetLastError();
        }
        if (error != ERROR_SUCCESS) {
            if (diskFull(error)) {
                spaceFailure = retryResult(Retry::temporary, base, true);
                hasSpaceFailure = true;
            }
            logFact(options, L"worker_extract_failed error=" + std::to_wstring(error) + L" path=" + executable);
            continue;
        }
        const DWORD required = loaderBytes(executable);
        if (!required) {
            logFact(options, L"worker_loader_resource_invalid");
            publishReceipt(options, Outcome::closed);
            return {};
        }
        if (lacksBytes(options, dir, required)) {
            spaceFailure = retryResult(Retry::temporary, base, true);
            hasSpaceFailure = true;
            continue;
        }
        bool withLog = true;
        while (destination < ARRAYSIZE(destinations)) {
            const auto& target = destinations[destination];
            if (target.empty() || std::any_of(rejected.begin(), rejected.end(),
                [&](const auto& failed) { return samePath(failed, target); })) {
                ++destination;
                continue;
            }
            for (const auto* marker : {L"installed.result", L"disk-volume", L"no-launch", L"deployment-root", L"verified-start-link"})
                DeleteFileW((dir + L"\\" + marker).c_str());
            const Result result = executeWorker(options, dir, executable, target, destination != 0, withLog, ++attempt);
            if (result.retry == Retry::none) {
                publishReceipt(options, result.outcome);
                return result;
            }
            logFact(options, L"worker_retry path=" + result.failedPath +
                L" stage=" + std::to_wstring(static_cast<unsigned>(result.retry)));
            if (result.retry == Retry::log) {
                withLog = false;
                continue;
            }
            if (result.outcome == Outcome::diskFull) {
                spaceFailure = result;
                hasSpaceFailure = true;
            }
            if (result.retry == Retry::temporary) break;
            rejected.push_back(target);
            if (!samePath(target, result.failedPath)) rejected.push_back(result.failedPath);
            ++destination;
        }
        if (destination == ARRAYSIZE(destinations)) break;
    }
    if (hasSpaceFailure) {
        logFact(options, L"worker_fallback_exhausted disk_full=1 volume=" + spaceFailure.volume);
        publishReceipt(options, Outcome::diskFull);
        return spaceFailure;
    }
    logFact(options, L"worker_fallback_exhausted disk_full=0");
    publishReceipt(options, Outcome::closed);
    return {};
}

void launchInstalled(const Options& options, const std::wstring& executable) {
    if (!verifiedExecutable(executable)) return;
    auto command = quoted(executable);
    const auto workDir = parentDirectory(executable);
    STARTUPINFOW startup{};
    startup.cb = sizeof startup;
    PROCESS_INFORMATION process{};
    if (CreateProcessW(executable.c_str(), command.data(), nullptr, nullptr, FALSE, CREATE_DEFAULT_ERROR_MODE, nullptr,
        workDir.c_str(), &startup, &process)) {
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    } else logFact(options, L"app_launch_skipped error=" + std::to_wstring(GetLastError()) + L" path=" + executable);
}

void launchBackground(const Options& options, const std::wstring& executable) {
    if (!verifiedExecutable(executable)) {
        logFact(options, L"background_launch_skipped reason=install_unverified");
        return;
    }
    const auto workDir = parentDirectory(executable);
    const auto background = workDir + L"\\JchTools.Background.exe";
    if (!regularExecutable(background)) {
        logFact(options, L"background_launch_skipped reason=missing_image path=" + background);
        return;
    }
    auto command = quoted(background) + L" --service";
    STARTUPINFOW startup{};
    startup.cb = sizeof startup;
    PROCESS_INFORMATION process{};
    if (CreateProcessW(background.c_str(), command.data(), nullptr, nullptr, FALSE, CREATE_DEFAULT_ERROR_MODE, nullptr,
        workDir.c_str(), &startup, &process)) {
        logFact(options, L"background_launched pid=" + std::to_wstring(process.dwProcessId) + L" path=" + background);
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    } else {
        logFact(options, L"background_launch_skipped error=" + std::to_wstring(GetLastError()) + L" path=" + background);
    }
}
