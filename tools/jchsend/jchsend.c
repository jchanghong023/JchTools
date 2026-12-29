#define _POSIX_C_SOURCE 200809L

#include "vft.h"
#include "xlib.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

/* x86-64 的 glibc 2.17 没有新版 fstat 符号；用同一 struct stat 的旧入口。 */
#if defined(__GLIBC__) && defined(__x86_64__)
extern int __fxstat(int version, int fd, struct stat *metadata);
#define file_stat(fd, metadata) __fxstat(1, fd, metadata)
#else
#define file_stat fstat
#endif

enum { FRAME_MILLISECONDS = 150, RECT_BATCH = 512 };

static void error(const char *message)
{
    fprintf(stderr, "jchsend：%s\n", message);
}

static void system_error(const char *message)
{
    fprintf(stderr, "jchsend：%s（系统错误 %d）\n", message, errno);
}

/* 文件大小只用于预分配；多留一个字节，恰好达到上限时仍能区分 EOF 和超限。 */
static uint8_t *read_contents(int fd, off_t hint, unsigned *size)
{
    unsigned capacity = hint > 0 && hint <= VFT_LIMIT ? (unsigned)hint + 1 : 4096;
    uint8_t *file = malloc(capacity);
    if (!file) {
        error("内存不足，无法读取文件");
        return NULL;
    }
    unsigned used = 0;
    for (;;) {
        ssize_t n = read(fd, file + used, capacity - used);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            system_error("读取文件失败");
            break;
        }
        if (n == 0) {
            *size = used;
            return file;
        }
        used += (unsigned)n;
        if (used > VFT_LIMIT) {
            error("文件不得超过 100,000,000 字节");
            break;
        }
        if (used == capacity) {
            capacity = capacity > VFT_LIMIT / 2 ? VFT_LIMIT + 1 : capacity * 2;
            uint8_t *grown = realloc(file, capacity);
            if (!grown) {
                error("内存不足，无法读取文件");
                break;
            }
            file = grown;
        }
    }
    free(file);
    return NULL;
}

/* 先验证并读入普通文件；O_NONBLOCK 避免误传 FIFO 时卡在打开文件。 */
static uint8_t *read_file(const char *path, unsigned *size)
{
    int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        if (errno == ENOENT || errno == ENOTDIR)
            error("无法打开文件：文件或上级目录不存在");
        else if (errno == EACCES || errno == EPERM)
            error("无法打开文件：没有读取权限");
        else
            system_error("无法打开文件");
        return NULL;
    }
    struct stat metadata;
    uint8_t *file = NULL;
    if (file_stat(fd, &metadata) < 0) {
        system_error("无法读取文件信息");
    } else if (!S_ISREG(metadata.st_mode)) {
        error("仅支持普通文件");
    } else {
        file = read_contents(fd, metadata.st_size, size);
    }
    close(fd);
    return file;
}

struct screen {
    Display *display;
    Window window;
    GC gc;
    Pixmap pixmap;
    unsigned depth, width, height, scale;
    unsigned long palette[4];
};

static void draw_matrix(const struct screen *screen, const uint8_t *cells)
{
    const int scale = (int)screen->scale;
    const unsigned side = VFT_SIDE * screen->scale;
    XSetForeground(screen->display, screen->gc, screen->palette[3]);
    XFillRectangle(screen->display, screen->pixmap, screen->gc, 0, 0, side, side);

    /* 合并同色水平单元；在服务端 pixmap 上绘制，最后一次性呈现完整帧。 */
    XRectangle rects[3][RECT_BATCH];
    int count[3] = {0};
    for (int y = VFT_QUIET; y < VFT_SIDE - VFT_QUIET; ++y) {
        const uint8_t *row = cells + y * VFT_SIDE;
        for (int x = VFT_QUIET; x < VFT_SIDE - VFT_QUIET;) {
            unsigned color = row[x];
            int end = x + 1;
            while (end < VFT_SIDE - VFT_QUIET && row[end] == color)
                ++end;
            if (color < 3) {
                rects[color][count[color]++] = (XRectangle){
                    (short)(x * scale), (short)(y * scale),
                    (unsigned short)((end - x) * scale), (unsigned short)scale,
                };
                if (count[color] == RECT_BATCH) {
                    XSetForeground(screen->display, screen->gc, screen->palette[color]);
                    XFillRectangles(screen->display, screen->pixmap, screen->gc,
                                    rects[color], count[color]);
                    count[color] = 0;
                }
            }
            x = end;
        }
    }
    for (int color = 0; color < 3; ++color) {
        if (count[color]) {
            XSetForeground(screen->display, screen->gc, screen->palette[color]);
            XFillRectangles(screen->display, screen->pixmap, screen->gc, rects[color], count[color]);
        }
    }
}

static unsigned cell_size(unsigned width, unsigned height)
{
    unsigned scale = (width < height ? width : height) / VFT_SIDE;
    return scale > 8 ? 8 : scale;
}

static void present(const struct screen *s)
{
    unsigned side = VFT_SIDE * s->scale;
    if (side > s->width || side > s->height)
        return;
    XCopyArea(s->display, s->pixmap, s->window, s->gc, 0, 0, side, side,
              ((int)s->width - (int)side) / 2, ((int)s->height - (int)side) / 2);
    XFlush(s->display);
}

static void set_size(struct screen *s, const uint8_t *cells)
{
    Window root;
    int x, y;
    unsigned border, depth;
    if (!XGetGeometry(s->display, s->window, &root, &x, &y,
                      &s->width, &s->height, &border, &depth))
        return;
    unsigned scale = cell_size(s->width, s->height);
    if (scale && scale != s->scale) {
        XFreePixmap(s->display, s->pixmap);
        s->scale = scale;
        s->pixmap = XCreatePixmap(s->display, s->window, VFT_SIDE * scale, VFT_SIDE * scale, s->depth);
        draw_matrix(s, cells);
    }
    XClearArea(s->display, s->window, 0, 0, 0, 0, False);
    if (!scale)
        XFlush(s->display);
}

static int64_t now_ms(void)
{
    struct timespec time;
    clock_gettime(CLOCK_MONOTONIC, &time);
    return (int64_t)time.tv_sec * 1000 + time.tv_nsec / 1000000;
}

static int playback(Display *display, const struct vft_sender *sender)
{
    struct screen s = { .display = display };
    int screen = XDefaultScreen(display);
    s.depth = (unsigned)XDefaultDepth(display, screen);
    s.palette[0] = XBlackPixel(display, screen);
    s.palette[3] = XWhitePixel(display, screen);
    for (int i = 1; i < 3; ++i) {
        unsigned short level = (unsigned short)(i * 21845);
        XColor shade = { .red = level, .green = level, .blue = level };
        if (!XAllocColor(display, XDefaultColormap(display, screen), &shade) ||
            shade.pixel == s.palette[i - 1] || shade.pixel == s.palette[3]) {
            error("当前 X11 屏幕无法显示动态码所需的四级灰度");
            return 1;
        }
        s.palette[i] = shade.pixel;
    }

    unsigned width = (unsigned)XDisplayWidth(display, screen);
    unsigned height = (unsigned)XDisplayHeight(display, screen);
    if (width < VFT_SIDE || height < VFT_SIDE) {
        error("当前 X11 屏幕小于动态码最小绘制尺寸");
        return 1;
    }
    s.scale = cell_size(width, height >= VFT_SIDE + 80 ? height - 80 : height);
    if (s.scale > 4)
        s.scale = 4;
    s.width = s.height = VFT_SIDE * s.scale;
    s.window = XCreateSimpleWindow(display, XRootWindow(display, screen), 0, 0,
                                   s.width, s.height, 0, s.palette[0], s.palette[3]);
    XStoreName(display, s.window, "");
    XSizeHints size_hints = { .flags = PMinSize, .min_width = VFT_SIDE, .min_height = VFT_SIDE };
    XSetWMNormalHints(display, s.window, &size_hints);
    XSelectInput(display, s.window, ExposureMask | StructureNotifyMask);
    Atom protocols = XInternAtom(display, "WM_PROTOCOLS", False);
    Atom close_window = XInternAtom(display, "WM_DELETE_WINDOW", False);
    if (!XSetWMProtocols(display, s.window, &close_window, 1)) {
        error("无法设置 X11 窗口关闭协议");
        return 1;
    }
    s.gc = XCreateGC(display, s.window, 0, NULL);
    XSetGraphicsExposures(display, s.gc, False);
    s.pixmap = XCreatePixmap(display, s.window, s.width, s.height, s.depth);

    uint8_t cells[VFT_SIDE * VFT_SIDE];
    unsigned index = 0, frames = vft_frames(sender);
    vft_frame(sender, index, cells);
    draw_matrix(&s, cells);
    XMapWindow(display, s.window);
    present(&s);

    struct pollfd connection = { .fd = XConnectionNumber(display), .events = POLLIN };
    int64_t deadline = now_ms() + FRAME_MILLISECONDS;
    for (;;) {
        int redraw = 0, resized = 0;
        while (XPending(display)) {
            XEvent event;
            XNextEvent(display, &event);
            if (event.type == DestroyNotify ||
                (event.type == ClientMessage && event.xclient.message_type == protocols &&
                 event.xclient.format == 32 && (Atom)event.xclient.data.l[0] == close_window))
                return 0;
            if (event.type == ConfigureNotify)
                resized = 1;
            else if (event.type == Expose)
                redraw = 1;
        }
        if (resized) {
            set_size(&s, cells);
            redraw = 1;
        }
        /* 某些窗口管理器不遵循最小尺寸；此时清空画面并暂停，恢复后继续。 */
        int animate = frames > 1 && s.width >= VFT_SIDE && s.height >= VFT_SIDE;
        if (animate && now_ms() >= deadline) {
            index = (index + 1) % frames;
            vft_frame(sender, index, cells);
            draw_matrix(&s, cells);
            redraw = 1;
            deadline = now_ms() + FRAME_MILLISECONDS;
        }
        if (redraw)
            present(&s);
        /* 查询窗口尺寸时，Xlib 可能已从连接读入后续事件。 */
        if (resized && XPending(display))
            continue;
        int64_t wait = animate ? deadline - now_ms() : -1;
        if (animate && wait < 0)
            wait = 0;
        if (poll(&connection, 1, (int)wait) < 0 && errno != EINTR) {
            system_error("等待 X11 事件失败");
            return 1;
        }
        if (connection.revents & (POLLERR | POLLHUP | POLLNVAL)) {
            error("X11 会话已断开");
            return 1;
        }
    }
}

static int display_error(Display *display, XErrorEvent *event)
{
    (void)display;
    fprintf(stderr, "jchsend：X11 拒绝窗口请求（请求 %u，错误 %u）\n",
            (unsigned)event->request_code, (unsigned)event->error_code);
    _Exit(1);
}

static int display_disconnected(Display *display)
{
    (void)display;
    error("X11 会话已断开");
    _Exit(1);
}

int main(int argc, char **argv)
{
    if (argc != 2 || argv[1][0] != '/') {
        error("仅接受一个文件绝对路径：jchsend /路径/文件");
        return 1;
    }
    unsigned size;
    uint8_t *file = read_file(argv[1], &size);
    if (!file)
        return 1;
    const char *basename = strrchr(argv[1], '/') + 1;
    size_t basename_size = strlen(basename);
    if (basename_size > VFT_BASENAME) {
        error("文件名编码后不得超过 765 字节");
        free(file);
        return 1;
    }
    struct vft_sender sender;
    vft_prepare(&sender, file, size, basename, (unsigned)basename_size);
    Display *display = XOpenDisplay(NULL);
    if (!display) {
        error("无法连接 X11 会话，请从已有 X11 会话启动");
        free(file);
        return 1;
    }
    XSetIOErrorHandler(display_disconnected);
    XSetErrorHandler(display_error);
    int result = playback(display, &sender);
    XCloseDisplay(display);
    free(file);
    return result;
}
