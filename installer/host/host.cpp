#include "host.h"
#include "resources.h"

#include <commctrl.h>
#include <cwchar>
#include <initializer_list>
#include <shellapi.h>
#include <shobjidl.h>
#include <shlobj.h>
#include <string_view>
#include <thread>

namespace {
constexpr wchar_t product[] = L"秒启工具箱";
constexpr wchar_t uninstallKey[] = L"Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{6F4A2B9C-8D3E-4C71-9A5B-0E2D7C8F1A34}_is1";
constexpr UINT workerDone = WM_APP + 1;
constexpr std::wstring_view diagnosticPrefix = L"/JchUpdateDiagnostic=";
constexpr std::wstring_view parentPrefix = L"/JchUpdateParent=";
constexpr std::wstring_view leasePrefix = L"/JchUpdateLease=";

std::wstring registryString(const wchar_t* key, const wchar_t* name) {
    wchar_t value[MAX_PATH]{};
    DWORD size = sizeof value;
    if (RegGetValueW(HKEY_CURRENT_USER, key, name, RRF_RT_REG_SZ, nullptr, value, &size) != ERROR_SUCCESS) return {};
    return value;
}

bool hasTask(std::wstring_view tasks, std::wstring_view name) {
    while (!tasks.empty()) {
        const auto comma = tasks.find(L',');
        if (tasks.substr(0, comma) == name) return true;
        if (comma == tasks.npos) return false;
        tasks.remove_prefix(comma + 1);
    }
    return false;
}

std::wstring defaultDirectory(const Options& options) {
    const auto registered = absoluteDirectory(registryString(uninstallKey, L"InstallLocation"));
    if (!registered.empty()) return registered;
    const auto active = absoluteDirectory(registryString(L"Software\\JchTools", L"InstallDir"));
    if (!active.empty()) {
        const auto name = active.substr(active.find_last_of(L'\\') + 1);
        for (std::wstring_view prefix : {L"JchTools-update-", L"秒启工具箱-update-"}) {
            if (name.size() > prefix.size() && name.compare(0, prefix.size(), prefix) == 0 &&
                name.find_first_not_of(L"0123456789", prefix.size()) == std::wstring::npos)
                return parentDirectory(active);
        }
        return active;
    }
    if (options.local.empty()) return {};
    const auto programs = options.local + L"\\Programs\\";
    const auto current = programs + product;
    const auto legacy = programs + L"JchTools";
    if (GetFileAttributesW((current + L"\\JchTools.exe").c_str()) == INVALID_FILE_ATTRIBUTES &&
        GetFileAttributesW((legacy + L"\\JchTools.exe").c_str()) != INVALID_FILE_ATTRIBUTES &&
        (GetFileAttributesW((legacy + L"\\snap-ocr-worker.exe").c_str()) != INVALID_FILE_ATTRIBUTES ||
         GetFileAttributesW((legacy + L"\\JchTools.Background.exe").c_str()) != INVALID_FILE_ATTRIBUTES))
        return legacy;
    return current;
}

bool hasPrefix(std::wstring_view value, std::wstring_view prefix) {
    return value.size() >= prefix.size() && _wcsnicmp(value.data(), prefix.data(), prefix.size()) == 0;
}

bool readOptions(Options& options) {
    wchar_t source[32768]{};
    const DWORD count = GetModuleFileNameW(nullptr, source, ARRAYSIZE(source));
    if (!count || count >= ARRAYSIZE(source)) return false;
    options.source.assign(source, count);
    options.local = localDirectory();
    options.directory = defaultDirectory(options);
    const auto tasks = registryString(uninstallKey, L"Inno Setup: Selected Tasks");
    if (!tasks.empty() || !registryString(uninstallKey, L"Inno Setup: Deselected Tasks").empty()) {
        options.desktop = hasTask(tasks, L"desktopicon");
        options.quickLaunch = hasTask(tasks, L"quicklaunchicon");
    }
    int argc = 0;
    LPWSTR* argv = CommandLineToArgvW(GetCommandLineW(), &argc);
    if (!argv) return false;
    for (int i = 1; i < argc; ++i) {
        const std::wstring_view arg(argv[i]);
        if (_wcsicmp(argv[i], L"/SILENT") == 0 || _wcsicmp(argv[i], L"/VERYSILENT") == 0) options.silent = true;
        else if (_wcsicmp(argv[i], L"/JchUpdate") == 0) options.update = true;
        else if (hasPrefix(arg, diagnosticPrefix)) options.diagnostic = arg.substr(diagnosticPrefix.size());
        else if (hasPrefix(arg, parentPrefix)) options.parent = arg.substr(parentPrefix.size());
        else if (hasPrefix(arg, leasePrefix)) options.lease = arg.substr(leasePrefix.size());
        else if (hasPrefix(arg, L"/DIR=")) {
            const auto path = absoluteDirectory(std::wstring(arg.substr(5)));
            if (path.size() > 3) options.directory = path;
        } else if (hasPrefix(arg, L"/TASKS=")) {
            options.desktop = hasTask(arg.substr(7), L"desktopicon");
            options.quickLaunch = hasTask(arg.substr(7), L"quicklaunchicon");
        }
    }
    LocalFree(argv);
    if (options.diagnostic.size() != 32 || options.diagnostic.find_first_not_of(L"0123456789abcdef") != std::wstring::npos)
        options.diagnostic.clear();
    if (!options.local.empty()) {
        const auto data = options.local + L"\\JchTools";
        const auto logs = data + L"\\logs";
        CreateDirectoryW(data.c_str(), nullptr);
        CreateDirectoryW(logs.c_str(), nullptr);
        FILETIME started{};
        GetSystemTimeAsFileTime(&started);
        const auto ticks = (static_cast<ULONGLONG>(started.dwHighDateTime) << 32) | started.dwLowDateTime;
        options.logPath = logs + L"\\installer-" + (options.diagnostic.empty() ? std::to_wstring(ticks) + L"-" +
            std::to_wstring(GetCurrentProcessId()) : options.diagnostic) + L".log";
    }
    return !options.source.empty();
}

void showDiskFull(HWND window, const std::wstring& volume) {
    const std::wstring copy = volume.empty() ? L"磁盘空间不足。请释放空间后重新安装。" :
        L"磁盘空间不足。请释放 " + volume + L" 上的空间后重新安装。";
    MessageBoxW(window, copy.c_str(), product, MB_OK | MB_ICONERROR);
}

void browseDirectory(HWND window) {
    IFileDialog* picker = nullptr;
    if (FAILED(CoCreateInstance(CLSID_FileOpenDialog, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&picker)))) return;
    FILEOPENDIALOGOPTIONS flags = 0;
    if (SUCCEEDED(picker->GetOptions(&flags))) picker->SetOptions(flags | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);
    picker->SetTitle(L"选择安装位置");
    wchar_t initial[MAX_PATH]{};
    GetDlgItemTextW(window, ID_PATH, initial, ARRAYSIZE(initial));
    IShellItem* item = nullptr;
    if (SUCCEEDED(SHCreateItemFromParsingName(initial, nullptr, IID_PPV_ARGS(&item)))) {
        picker->SetFolder(item);
        item->Release();
    }
    if (SUCCEEDED(picker->Show(window)) && SUCCEEDED(picker->GetResult(&item))) {
        PWSTR chosen = nullptr;
        if (SUCCEEDED(item->GetDisplayName(SIGDN_FILESYSPATH, &chosen))) {
            SetDlgItemTextW(window, ID_PATH, chosen);
            CoTaskMemFree(chosen);
        }
        item->Release();
    }
    picker->Release();
}

enum class Page { options, confirm, running, finished };

struct Wizard {
    HINSTANCE instance;
    Options& options;
    Page page = Page::options;
    Result result;
    std::thread worker;
    HFONT headingFont = nullptr;
    bool receipt = false;
};

void updateFont(HWND window, Wizard& wizard) {
    HWND heading = GetDlgItem(window, ID_HEADING);
    const auto font = reinterpret_cast<HFONT>(SendMessageW(window, WM_GETFONT, 0, 0));
    LOGFONTW metric{};
    if (!font || !GetObjectW(font, sizeof metric, &metric)) return;
    metric.lfHeight = MulDiv(metric.lfHeight, 15, 9);
    metric.lfWeight = FW_SEMIBOLD;
    if (const HFONT large = CreateFontIndirectW(&metric)) {
        SendMessageW(heading, WM_SETFONT, reinterpret_cast<WPARAM>(large), TRUE);
        if (wizard.headingFont) DeleteObject(wizard.headingFont);
        wizard.headingFont = large;
    }
}

void renderPage(HWND window, const Wizard& wizard) {
    const bool selection = wizard.page == Page::options;
    const bool confirm = wizard.page == Page::confirm;
    const bool running = wizard.page == Page::running;
    const bool finished = wizard.page == Page::finished;
    for (const int id : {ID_BROWSE, ID_DESKTOP, ID_QUICK_LAUNCH})
        ShowWindow(GetDlgItem(window, id), selection ? SW_SHOW : SW_HIDE);
    for (const int id : {ID_PATH_LABEL, ID_PATH})
        ShowWindow(GetDlgItem(window, id), selection || confirm ? SW_SHOW : SW_HIDE);
    SendDlgItemMessageW(window, ID_PATH, EM_SETREADONLY, !selection, 0);
    ShowWindow(GetDlgItem(window, ID_BACK), confirm ? SW_SHOW : SW_HIDE);
    ShowWindow(GetDlgItem(window, ID_RUN), finished && wizard.result.canLaunch ? SW_SHOW : SW_HIDE);
    ShowWindow(GetDlgItem(window, ID_PROGRESS), running ? SW_SHOW : SW_HIDE);
    ShowWindow(GetDlgItem(window, IDCANCEL), selection || confirm ? SW_SHOW : SW_HIDE);
    EnableWindow(GetDlgItem(window, IDOK), !running);
    EnableMenuItem(GetSystemMenu(window, FALSE), SC_CLOSE, MF_BYCOMMAND | (running ? MF_GRAYED : MF_ENABLED));
    SendDlgItemMessageW(window, ID_PROGRESS, PBM_SETMARQUEE, running, 40);
    SetDlgItemTextW(window, ID_HEADING, selection ? L"安装选项" : confirm ? L"准备安装" : running ? L"正在安装" : L"安装完成");
    SetDlgItemTextW(window, ID_COPY, selection ? L"选择秒启工具箱的安装位置和快捷方式。" : confirm ?
        L"安装会自动关闭旧主窗口并结束后台。正在进行的工作可能中断，请保存后点击「安装」。" : running ?
        L"正在部署并校验程序文件，请稍候。" : L"秒启工具箱已安装，可以从开始菜单打开。" );
    SetDlgItemTextW(window, IDOK, selection ? L"下一步(&N)" : confirm ? L"安装(&I)" : finished ? L"完成(&F)" : L"安装中");
    if (!running) {
        SendMessageW(window, DM_SETDEFID, IDOK, 0);
        SetFocus(GetDlgItem(window, selection ? ID_PATH : IDOK));
    }
}

void closeWizard(HWND window, Wizard& wizard, Outcome outcome) {
    if (!wizard.receipt) {
        publishReceipt(wizard.options, outcome);
        wizard.receipt = true;
    }
    EndDialog(window, outcome == Outcome::diskFull ? 112 : 0);
}

INT_PTR CALLBACK wizardProc(HWND window, UINT message, WPARAM wParam, LPARAM lParam) {
    auto* wizard = reinterpret_cast<Wizard*>(GetWindowLongPtrW(window, DWLP_USER));
    if (message == WM_INITDIALOG) {
        wizard = reinterpret_cast<Wizard*>(lParam);
        SetWindowLongPtrW(window, DWLP_USER, lParam);
        const auto icon = LoadIconW(wizard->instance, MAKEINTRESOURCEW(ID_APP_ICON));
        SendMessageW(window, WM_SETICON, ICON_SMALL, reinterpret_cast<LPARAM>(icon));
        SendMessageW(window, WM_SETICON, ICON_BIG, reinterpret_cast<LPARAM>(icon));
        SendDlgItemMessageW(window, ID_PATH, EM_SETLIMITTEXT, MAX_PATH - 1, 0);
        SetDlgItemTextW(window, ID_PATH, wizard->options.directory.c_str());
        CheckDlgButton(window, ID_DESKTOP, wizard->options.desktop ? BST_CHECKED : BST_UNCHECKED);
        CheckDlgButton(window, ID_QUICK_LAUNCH, wizard->options.quickLaunch ? BST_CHECKED : BST_UNCHECKED);
        CheckDlgButton(window, ID_RUN, BST_CHECKED);
        updateFont(window, *wizard);
        renderPage(window, *wizard);
        return FALSE;
    }
    if (!wizard) return FALSE;
    if (message == WM_DPICHANGED_AFTERPARENT || message == WM_DPICHANGED) {
        updateFont(window, *wizard);
        return FALSE;
    }
    if (message == WM_CLOSE) {
        if (wizard->page != Page::running) closeWizard(window, *wizard, Outcome::closed);
        return TRUE;
    }
    if (message == workerDone) {
        wizard->worker.join();
        switch (wizard->result.outcome) {
        case Outcome::diskFull:
            showDiskFull(window, wizard->result.volume);
            closeWizard(window, *wizard, Outcome::diskFull);
            break;
        case Outcome::completed:
            if (wizard->result.canLaunch) launchBackground(wizard->options, wizard->result.executable);
            wizard->page = Page::finished;
            renderPage(window, *wizard);
            break;
        default:
            closeWizard(window, *wizard, Outcome::closed);
            break;
        }
        return TRUE;
    }
    if (message != WM_COMMAND) return FALSE;
    const int command = LOWORD(wParam);
    if (command == IDOK) {
        if (wizard->page == Page::options) {
            wchar_t typed[MAX_PATH]{};
            GetDlgItemTextW(window, ID_PATH, typed, ARRAYSIZE(typed));
            auto directory = absoluteDirectory(typed);
            if (directory.size() <= 3) directory = defaultDirectory(wizard->options);
            wizard->options.directory = directory;
            SetDlgItemTextW(window, ID_PATH, directory.c_str());
            wizard->options.desktop = IsDlgButtonChecked(window, ID_DESKTOP) == BST_CHECKED;
            wizard->options.quickLaunch = IsDlgButtonChecked(window, ID_QUICK_LAUNCH) == BST_CHECKED;
            wizard->page = Page::confirm;
            renderPage(window, *wizard);
        } else if (wizard->page == Page::confirm) {
            wizard->page = Page::running;
            renderPage(window, *wizard);
            try {
                wizard->worker = std::thread([wizard, window] {
                    try { wizard->result = runWorker(wizard->instance, wizard->options); }
                    catch (...) { publishReceipt(wizard->options, Outcome::closed); }
                    PostMessageW(window, workerDone, 0, 0);
                });
                wizard->receipt = true; // 工作线程在清理前提交结果。
            } catch (...) {
                closeWizard(window, *wizard, Outcome::closed);
            }
        } else if (wizard->page == Page::finished) {
            if (wizard->result.canLaunch && IsDlgButtonChecked(window, ID_RUN) == BST_CHECKED)
                launchInstalled(wizard->options, wizard->result.executable);
            closeWizard(window, *wizard, Outcome::completed);
        }
        return TRUE;
    }
    if (command == IDCANCEL) {
        if (wizard->page != Page::running) closeWizard(window, *wizard, Outcome::cancelled);
        return TRUE;
    }
    if (command == ID_BROWSE && wizard->page == Page::options) { browseDirectory(window); return TRUE; }
    if (command == ID_BACK && wizard->page == Page::confirm) {
        wizard->page = Page::options;
        renderPage(window, *wizard);
        return TRUE;
    }
    return FALSE;
}
} // namespace

int WINAPI wWinMain(HINSTANCE instance, HINSTANCE, LPWSTR, int) {
    // 工作进程继承无关键错误框策略；它自身的对话框仍只能出现在私有桌面。
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    Options options;
    try {
        if (!readOptions(options)) return 0;
        logFact(options, L"host_started source=" + options.source + (options.silent ? L" mode=silent" : L" mode=wizard"));
        // 相同更新尝试的第二个启动者不能抢写第一个启动者的回执。
        HANDLE attempt = nullptr;
        if (!options.diagnostic.empty()) {
            attempt = CreateMutexW(nullptr, FALSE, (L"Local\\JchTools.InstallerAttempt." + options.diagnostic).c_str());
            if (attempt && GetLastError() == ERROR_ALREADY_EXISTS) { CloseHandle(attempt); return 0; }
        }
        // 一个用户会话内任一安装向导只能拥有一个确认入口；内层 Inno 保留自己的互斥量。
        const HANDLE lock = CreateMutexW(nullptr, FALSE, L"Local\\JchTools.InstallerHost");
        if (!lock || GetLastError() == ERROR_ALREADY_EXISTS) {
            if (lock) CloseHandle(lock);
            publishReceipt(options, Outcome::closed);
            if (attempt) CloseHandle(attempt);
            return 0;
        }
        int status = 0;
        if (options.silent) {
            const auto result = runWorker(instance, options);
            if (result.outcome == Outcome::completed && result.canLaunch)
                launchBackground(options, result.executable);
            status = result.outcome == Outcome::diskFull ? 112 : 0;
        } else {
            const auto com = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            INITCOMMONCONTROLSEX common{sizeof common, ICC_PROGRESS_CLASS};
            InitCommonControlsEx(&common);
            Wizard wizard{instance, options, Page::options, {}, {}, nullptr, false};
            status = static_cast<int>(DialogBoxParamW(instance, MAKEINTRESOURCEW(ID_WIZARD), nullptr, wizardProc,
                reinterpret_cast<LPARAM>(&wizard)));
            if (wizard.worker.joinable()) wizard.worker.join();
            if (wizard.headingFont) DeleteObject(wizard.headingFont);
            if (SUCCEEDED(com)) CoUninitialize();
            if (!wizard.receipt) publishReceipt(options, Outcome::closed);
        }
        CloseHandle(lock);
        if (attempt) CloseHandle(attempt);
        return status == 112 ? 112 : 0;
    } catch (...) {
        publishReceipt(options, Outcome::closed);
        return 0;
    }
}
