#include "host.h"
#include "failure_policy.h"
#include "resources.h"

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <cwchar>
#include <string_view>
#include <utility>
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

std::wstring knownDirectory(REFKNOWNFOLDERID folderId) {
    PWSTR folder = nullptr;
    if (FAILED(SHGetKnownFolderPath(folderId, KF_FLAG_DONT_VERIFY, nullptr, &folder))) return {};
    std::wstring result(folder);
    CoTaskMemFree(folder);
    return result;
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
    bool spaceWarning = false;
    bool hasStatic = false;
    std::wstring text;
};

bool containsDiskFullError(std::wstring_view message) {
    // 文件路径也会出现在错误正文中，不能把目录名当作 Windows 错误。
    while (!message.empty()) {
        const auto end = message.find_first_of(L"\r\n");
        const auto line = message.substr(0, end);
        if (line == L"磁盘空间不足。" || line == L"磁盘空间不足" ||
            line.substr(0, 8) == L"错误 112: " || line.substr(0, 7) == L"错误 39: " ||
            line.substr(0, 7) == L"错误 112：" || line.substr(0, 6) == L"错误 39：")
            return true;
        for (const std::wstring_view operation : {L"CreateFile", L"WriteFile", L"MoveFileEx", L"CreateDirectory",
             L"FlushFileBuffers", L"SetEndOfFile"}) {
            if (line.substr(0, operation.size()) != operation) continue;
            const auto suffix = line.substr(operation.size());
            if (suffix == L" 失败；错误代码 112。" || suffix == L" 失败；错误代码 39。") return true;
        }
        if (end == message.npos) break;
        message.remove_prefix(end + 1);
    }
    return false;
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
    if (message.find(L"无法创建临时文件") != std::wstring_view::npos) evidence.tempFailure = true;
    if (message.find(L"可用空间才能安装") != std::wstring_view::npos &&
        message.find(L"选定驱动器") != std::wstring_view::npos) evidence.spaceWarning = true;
    for (std::wstring_view phrase : {L"在目标目录创建文件", L"无法创建目录", L"尝试复制下列文件",
        L"尝试重命名下列目标目录", L"尝试替换已存在的文件"}) {
        if (message.find(phrase) != std::wstring_view::npos) evidence.pathFailure = true;
    }
    if (message.find(L"日志文件") != std::wstring_view::npos ||
        message.find(L"log file") != std::wstring_view::npos) evidence.logFailure = true;
    if (containsDiskFullError(message)) evidence.diskFull = true;
    return TRUE;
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

enum class WorkerFact { unknown, logUnavailable, temporaryUnavailable, temporaryDiskFull,
    destinationUnavailable, destinationDiskFull };

struct WorkerReport {
    WorkerFact fact = WorkerFact::unknown;
    Result installed;
};

WorkerReport executeWorker(const Options& options, const std::wstring& directory, const std::wstring& executable,
    const std::wstring& destination, bool withLog, size_t attempt) {
    const auto facts = directory + L"\\facts-" + std::to_wstring(attempt);
    // 每轮有独立的回报目录；前一轮未清理的标记不可能成为这一轮的安装证据。
    if (!CreateDirectoryW(facts.c_str(), nullptr)) {
        const DWORD error = GetLastError();
        logFact(options, L"worker_facts_create_failed error=" + std::to_wstring(error) + L" path=" + facts);
        return {diskFull(error) ? WorkerFact::temporaryDiskFull : WorkerFact::temporaryUnavailable, {}};
    }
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
        + L" /JchInstallSource=" + quoted(options.directory) + L" /JchInstallFacts=" + quoted(facts);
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
        logFact(options, L"worker_create_failed error=" + std::to_wstring(error) + L" path=" + executable);
        if (error == ERROR_ACCESS_DENIED || error == ERROR_SHARING_VIOLATION ||
            error == ERROR_FILE_NOT_FOUND || error == ERROR_PATH_NOT_FOUND)
            return {WorkerFact::temporaryUnavailable, {}};
        return {};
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
    WorkerFact modalFact = WorkerFact::unknown;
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
            const bool spaceWarning = current.title == L"磁盘空间不足" && evidence.spaceWarning;
            const bool ownLoader = current.pid == started.dwProcessId;
            logFact(options, L"worker_modal_timeout pid=" + std::to_wstring(current.pid) +
                L" class=" + oneLine(current.kind) + L" title=" + oneLine(current.title) +
                L" text=" + oneLine(evidence.text) + L" static=" + (evidence.hasStatic ? L"1" : L"0") +
                L" loader=" + (ownLoader ? L"1" : L"0") +
                (evidence.diskFull ? L" disk_full=1" : L" disk_full=0"));
            TerminateJobObject(job.get(), 0);
            WaitForSingleObject(process.get(), 5000);
            terminated = true;
            const bool selected = samePath(readMarker(facts + L"\\deployment-root"), destination);
            const bool activating = !readMarker(facts + L"\\activation-started").empty();
            if (explicitLog && !selected && evidence.logFailure)
                modalFact = WorkerFact::logUnavailable;
            else if (!activating && evidence.tempFailure && (ownLoader || !evidence.pathFailure))
                modalFact = evidence.diskFull ? WorkerFact::temporaryDiskFull : WorkerFact::temporaryUnavailable;
            else if (!activating && selected && (spaceWarning || evidence.pathFailure))
                modalFact = spaceWarning || evidence.diskFull ? WorkerFact::destinationDiskFull : WorkerFact::destinationUnavailable;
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
    auto fact = readMarker(facts + L"\\installed.result");
    if (verifiedExecutable(fact) && verifiedStartLink(readMarker(facts + L"\\verified-start-link"), fact)) {
        const bool canLaunch = GetFileAttributesW((facts + L"\\no-launch").c_str()) == INVALID_FILE_ATTRIBUTES &&
            GetLastError() == ERROR_FILE_NOT_FOUND;
        logFact(options, L"worker_verified executable=" + fact + (canLaunch ? L" launch=allowed" : L" launch=blocked"));
        return {WorkerFact::unknown, {Outcome::completed, std::move(fact), {}, canLaunch}};
    }
    logFact(options, L"worker_no_verified_result marker=" + facts + L"\\installed.result fact=" + oneLine(fact));
    if (fact == L"temporary_disk_full") return {WorkerFact::temporaryDiskFull, {}};
    if (fact == L"destination_disk_full") return {WorkerFact::destinationDiskFull, {}};
    if (fact == L"destination_unavailable") return {WorkerFact::destinationUnavailable, {}};
    if (modalFact != WorkerFact::unknown) return {modalFact, {}};

    // Inno 静默结束时可能只留下原生安装阶段失败码；它本身不证明空间不足。
    if ((exit == 4 || exit == 5) && fact.empty() && samePath(readMarker(facts + L"\\deployment-root"), destination) &&
        readMarker(facts + L"\\activation-started").empty())
        return {WorkerFact::destinationUnavailable, {}};
    return {};
}

struct Candidates {
    std::vector<std::wstring> paths;
    install_policy::Failures failures;

    void add(const std::wstring& path) {
        auto absolute = absoluteDirectory(path);
        if (absolute.empty()) failures.other = true;
        else if (std::none_of(paths.begin(), paths.end(),
            [&](const auto& candidate) { return samePath(candidate, absolute); }))
            paths.push_back(std::move(absolute));
    }
};
} // namespace

std::wstring localDirectory() { return knownDirectory(FOLDERID_LocalAppData); }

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
    const HRESULT com = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    struct ComScope { HRESULT status; ~ComScope() { if (SUCCEEDED(status)) CoUninitialize(); } } comScope{com};

    Candidates temporary, destinations;
    temporary.add(systemTemp());
    destinations.add(options.directory);
    const auto suffix = L"-" + std::to_wstring(GetCurrentProcessId());
    const auto roaming = knownDirectory(FOLDERID_RoamingAppData);
    const auto programs = knownDirectory(FOLDERID_UserProgramFiles);
    if (!options.local.empty()) {
        temporary.add(options.local + L"\\Temp");
        destinations.add(options.local + L"\\Programs\\秒启工具箱");
        destinations.add(options.local + L"\\Programs\\秒启工具箱" + suffix);
        destinations.add(options.local + L"\\秒启工具箱" + suffix);
    } else destinations.failures.other = true;
    temporary.add(options.local);
    temporary.add(existingPlainDirectory(options.directory));
    if (!roaming.empty()) destinations.add(roaming + L"\\秒启工具箱" + suffix);
    if (!programs.empty()) destinations.add(programs + L"\\秒启工具箱" + suffix);
    if (!options.local.empty()) destinations.add(options.local + L"\\秒启工具箱");
    if (!roaming.empty()) destinations.add(roaming + L"\\秒启工具箱");
    if (roaming.empty() || programs.empty()) destinations.failures.other = true;
    size_t destination = 0, attempt = 0;
    bool withLog = true;
    const auto name = uniqueName();
    PrivateAccess access;
    if (name.empty() || !access.get()) {
        logFact(options, L"worker_temp_security_unavailable error=" + std::to_wstring(GetLastError()));
        publishReceipt(options, Outcome::closed);
        return {};
    }
    SECURITY_ATTRIBUTES attributes{sizeof attributes, access.get(), FALSE};
    const std::wstring* fullTemporary = nullptr;
    const std::wstring* fullTarget = nullptr;
    for (const auto& base : temporary.paths) {
        if (destination == destinations.paths.size()) break;
        const auto recordTempFailure = [&](bool diskFull) {
            temporary.failures.record(diskFull);
            if (diskFull) fullTemporary = &base;
        };
        if (!samePath(existingPlainDirectory(base), base)) {
            logFact(options, L"worker_temp_not_plain path=" + base);
            recordTempFailure(false);
            continue;
        }
        const auto dir = base + (base.back() == L'\\' ? L"" : L"\\") + name;
        if (!CreateDirectoryW(dir.c_str(), &attributes)) {
            const DWORD error = GetLastError();
            recordTempFailure(diskFull(error));
            logFact(options, L"worker_temp_create_failed error=" + std::to_wstring(error) + L" path=" + dir);
            continue;
        }
        PrivateDirectory owned{dir};
        const auto executable = dir + L"\\worker.exe";
        DWORD error;
        {
            Handle file(CreateFileW(executable.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, nullptr));
            if (!file) error = GetLastError();
            else if (lacksBytes(options, dir, size)) {
                recordTempFailure(true);
                continue;
            } else error = writeAll(file.get(), payload, size);
        }
        if (error != ERROR_SUCCESS) {
            recordTempFailure(diskFull(error));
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
            recordTempFailure(true);
            continue;
        }
        while (destination < destinations.paths.size()) {
            const auto& target = destinations.paths[destination];
            auto report = executeWorker(options, dir, executable, target, withLog, ++attempt);
            if (report.fact == WorkerFact::unknown) {
                publishReceipt(options, report.installed.outcome);
                return std::move(report.installed);
            }
            logFact(options, L"worker_retry target=" + target + L" temp=" + base +
                L" fact=" + std::to_wstring(static_cast<unsigned>(report.fact)));
            if (report.fact == WorkerFact::logUnavailable) {
                withLog = false;
                continue;
            }
            if (report.fact == WorkerFact::temporaryDiskFull || report.fact == WorkerFact::temporaryUnavailable) {
                recordTempFailure(report.fact == WorkerFact::temporaryDiskFull);
                break;
            }
            const bool shortage = report.fact == WorkerFact::destinationDiskFull;
            destinations.failures.record(shortage);
            if (shortage) fullTarget = &target;
            ++destination;
        }
    }
    using install_policy::SpaceSite;
    const auto shortage = install_policy::necessarySpace(temporary.failures, destinations.failures,
        destination == destinations.paths.size());
    Result result;
    if (shortage != SpaceSite::none) {
        result.outcome = Outcome::diskFull;
        result.volume = volumeOf(shortage == SpaceSite::temporary ? *fullTemporary : *fullTarget);
    }
    logFact(options, L"worker_fallback_exhausted temporary_attempts=" + std::to_wstring(temporary.failures.tried) +
        L" destination_attempts=" + std::to_wstring(destinations.failures.tried) +
        L" non_space_temporary=" + std::to_wstring(temporary.failures.other) +
        L" non_space_destination=" + std::to_wstring(destinations.failures.other) + L" volume=" + result.volume);
    publishReceipt(options, result.outcome);
    return result;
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

bool launchBackground(const Options& options, const std::wstring& executable) {
    if (!verifiedExecutable(executable)) {
        logFact(options, L"background_launch_skipped reason=install_unverified");
        return false;
    }
    const auto workDir = parentDirectory(executable);
    const auto background = workDir + L"\\JchTools.Background.exe";
    if (!regularExecutable(background)) {
        logFact(options, L"background_launch_skipped reason=missing_image path=" + background);
        return false;
    }
    auto command = quoted(background) + L" --service";
    STARTUPINFOW startup{};
    startup.cb = sizeof startup;
    PROCESS_INFORMATION process{};
    if (CreateProcessW(background.c_str(), command.data(), nullptr, nullptr, FALSE, CREATE_DEFAULT_ERROR_MODE, nullptr,
        workDir.c_str(), &startup, &process)) {
        logFact(options, L"background_launch_submitted pid=" + std::to_wstring(process.dwProcessId) + L" path=" + background);
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
        return true;
    }
    logFact(options, L"background_launch_skipped error=" + std::to_wstring(GetLastError()) + L" path=" + background);
    return false;
}
