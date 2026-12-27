#define WIN32_LEAN_AND_MEAN
#define UNICODE
#include <windows.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#include "vft.h"

enum { FRAME_MILLISECONDS = 150, FRAME_TIMER = 1, STRIDE = (VFT_SIDE + 3) & ~3 };
static const wchar_t window_class[] = L"jchsend";
static const struct {
    BITMAPINFOHEADER header;
    RGBQUAD palette[4];
} bitmap = {
    { sizeof(BITMAPINFOHEADER), VFT_SIDE, -VFT_SIDE, 1, 8, BI_RGB,
      0, 0, 0, 4, 4 },
    { { 0, 0, 0, 0 }, { 85, 85, 85, 0 }, { 170, 170, 170, 0 }, { 255, 255, 255, 0 } },
};

static void error(const wchar_t *message)
{
    wchar_t line[160];
    int length = swprintf(line, sizeof(line) / sizeof(*line), L"jchsend：%ls\n", message);
    HANDLE stderr_handle = GetStdHandle(STD_ERROR_HANDLE);
    DWORD mode, written;
    if (GetConsoleMode(stderr_handle, &mode)) {
        WriteConsoleW(stderr_handle, line, (DWORD)length, &written, NULL);
    } else {
        char utf8[3 * (sizeof(line) / sizeof(*line))];
        int bytes = WideCharToMultiByte(CP_UTF8, 0, line, length, utf8, sizeof(utf8), NULL, NULL);
        WriteFile(stderr_handle, utf8, (DWORD)bytes, &written, NULL);
    }
}

static void system_error(const wchar_t *message, DWORD code)
{
    wchar_t detail[120];
    swprintf(detail, sizeof(detail) / sizeof(*detail), L"%ls（系统错误 %lu）", message, code);
    error(detail);
}

static int is_separator(wchar_t value)
{
    return value == L'\\' || value == L'/';
}

static int is_drive_path(const wchar_t *path)
{
    return ((path[0] >= L'A' && path[0] <= L'Z') || (path[0] >= L'a' && path[0] <= L'z')) &&
           path[1] == L':' && is_separator(path[2]);
}

static int is_absolute(const wchar_t *path)
{
    if (is_drive_path(path))
        return 1;
    if (!is_separator(path[0]) || !is_separator(path[1]))
        return 0;
    path += 2;
    if ((path[0] == L'.' || path[0] == L'?') && is_separator(path[1])) {
        if (path[0] == L'.')
            return 0; /* Win32 设备命名空间不是文件路径。 */
        path += 2;
        if (is_drive_path(path))
            return 1;
        if (_wcsnicmp(path, L"UNC\\", 4) != 0)
            return 0;
        path += 4;
    }
    size_t host = wcscspn(path, L"\\/");
    return host && path[host] && !is_separator(path[host + 1]) && path[host + 1];
}

static uint8_t *read_file(const wchar_t *path, unsigned *size)
{
    HANDLE handle = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                                NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    if (handle == INVALID_HANDLE_VALUE) {
        DWORD code = GetLastError();
        if (code == ERROR_FILE_NOT_FOUND || code == ERROR_PATH_NOT_FOUND)
            error(L"无法打开文件：文件或上级目录不存在");
        else if (code == ERROR_ACCESS_DENIED)
            error(L"无法打开文件：没有读取权限");
        else
            system_error(L"无法打开文件", code);
        return NULL;
    }

    BY_HANDLE_FILE_INFORMATION metadata;
    uint8_t *file = NULL;
    if (GetFileType(handle) != FILE_TYPE_DISK) {
        error(L"仅支持普通文件");
    } else if (!GetFileInformationByHandle(handle, &metadata)) {
        system_error(L"无法读取文件信息", GetLastError());
    } else if (metadata.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) {
        error(L"仅支持普通文件");
    } else if (metadata.nFileSizeHigh || metadata.nFileSizeLow > VFT_LIMIT) {
        error(L"文件不得超过 100,000,000 字节");
    } else {
        *size = metadata.nFileSizeLow;
        file = malloc(*size ? *size : 1);
        if (!file) {
            error(L"内存不足，无法读取文件");
        } else {
            DWORD offset = 0;
            while (offset < *size) {
                DWORD count;
                if (!ReadFile(handle, file + offset, *size - offset, &count, NULL)) {
                    system_error(L"读取文件失败", GetLastError());
                } else if (!count) {
                    error(L"未能读到完整文件");
                } else {
                    offset += count;
                    continue;
                }
                free(file);
                file = NULL;
                break;
            }
        }
    }
    CloseHandle(handle);
    return file;
}

struct playback {
    const struct vft_sender *sender;
    unsigned index, frames;
    int side;
    uint8_t cells[STRIDE * VFT_SIDE];
};

static void prepare_frame(struct playback *play)
{
    vft_frame(play->sender, play->index, play->cells);
    /* GDI 每行按 4 字节对齐；从末行向前移动，不覆盖尚未移动的单元。 */
    for (int y = VFT_SIDE - 1; y > 0; --y)
        memmove(play->cells + y * STRIDE, play->cells + y * VFT_SIDE, VFT_SIDE);
}

static LRESULT CALLBACK window_proc(HWND window, UINT message, WPARAM wparam, LPARAM lparam)
{
    struct playback *play = (struct playback *)GetWindowLongPtrW(window, GWLP_USERDATA);
    switch (message) {
    case WM_NCCREATE:
        SetWindowLongPtrW(window, GWLP_USERDATA, (LONG_PTR)((CREATESTRUCTW *)lparam)->lpCreateParams);
        break;
    case WM_PAINT: {
        PAINTSTRUCT paint;
        HDC dc = BeginPaint(window, &paint);
        int rows = StretchDIBits(dc, 0, 0, play->side, play->side, 0, 0, VFT_SIDE, VFT_SIDE,
                                 play->cells, (const BITMAPINFO *)&bitmap, DIB_RGB_COLORS, SRCCOPY);
        EndPaint(window, &paint);
        if (rows == (int)GDI_ERROR) {
            error(L"无法绘制动态码");
            PostQuitMessage(1);
        }
        return 0;
    }
    case WM_TIMER:
        if (wparam == FRAME_TIMER) {
            play->index = (play->index + 1) % play->frames;
            prepare_frame(play);
            InvalidateRect(window, NULL, FALSE);
            return 0;
        }
        break;
    case WM_DESTROY:
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcW(window, message, wparam, lparam);
}

static int playback(const struct vft_sender *sender)
{
    SetProcessDPIAware();
    HINSTANCE instance = GetModuleHandleW(NULL);
    WNDCLASSW wc = {0};
    wc.lpfnWndProc = window_proc;
    wc.hInstance = instance;
    wc.hCursor = LoadCursorW(NULL, IDC_ARROW);
    wc.lpszClassName = window_class;
    if (!RegisterClassW(&wc)) {
        system_error(L"无法注册动态码窗口", GetLastError());
        return 1;
    }

    RECT work;
    if (!SystemParametersInfoW(SPI_GETWORKAREA, 0, &work, 0)) {
        system_error(L"无法获取桌面可用区域", GetLastError());
        return 1;
    }
    struct playback play = { .sender = sender, .frames = vft_frames(sender) };
    const DWORD style = WS_CAPTION | WS_SYSMENU;
    RECT outer = {0};
    if (!AdjustWindowRect(&outer, style, FALSE)) {
        system_error(L"无法计算动态码窗口尺寸", GetLastError());
        return 1;
    }
    int border_width = outer.right - outer.left;
    int border_height = outer.bottom - outer.top;
    int width = (int)(work.right - work.left) - border_width;
    int height = (int)(work.bottom - work.top) - border_height;
    int scale = (width < height ? width : height) / VFT_SIDE;
    play.side = VFT_SIDE * (scale < 1 ? 1 : scale > 4 ? 4 : scale);
    prepare_frame(&play);
    HWND window = CreateWindowExW(0, window_class, L"", style, CW_USEDEFAULT, CW_USEDEFAULT,
                                 play.side + border_width, play.side + border_height,
                                 NULL, NULL, instance, &play);
    if (!window) {
        system_error(L"无法创建动态码窗口", GetLastError());
        return 1;
    }
    if (play.frames > 1 && !SetTimer(window, FRAME_TIMER, FRAME_MILLISECONDS, NULL)) {
        system_error(L"无法启动动态码播放", GetLastError());
        DestroyWindow(window);
        return 1;
    }
    ShowWindow(window, SW_SHOWNORMAL);
    SetForegroundWindow(window);

    MSG message;
    int result;
    while ((result = GetMessageW(&message, NULL, 0, 0)) > 0)
        DispatchMessageW(&message);
    if (result < 0) {
        system_error(L"等待窗口消息失败", GetLastError());
        return 1;
    }
    return (int)message.wParam;
}

int wmain(int argc, wchar_t **argv)
{
    if (argc != 2 || !is_absolute(argv[1])) {
        error(L"仅接受一个文件绝对路径：jchsend C:\\路径\\文件");
        return 1;
    }
    unsigned size;
    uint8_t *file = read_file(argv[1], &size);
    if (!file)
        return 1;

    const wchar_t *basename = argv[1];
    for (const wchar_t *p = argv[1]; *p; ++p)
        if (is_separator(*p))
            basename = p + 1;
    char utf8[VFT_BASENAME + 1];
    int length = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, basename, -1,
                                    utf8, sizeof(utf8), NULL, NULL);
    if (!length) {
        if (GetLastError() == ERROR_INSUFFICIENT_BUFFER)
            error(L"文件名编码后不得超过 765 字节");
        else
            error(L"文件名无法编码为 UTF-8");
        free(file);
        return 1;
    }
    struct vft_sender sender;
    vft_prepare(&sender, file, size, utf8, (unsigned)(length - 1));
    int result = playback(&sender);
    free(file);
    return result;
}
