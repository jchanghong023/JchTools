#ifndef JCHSEND_XLIB_H
#define JCHSEND_XLIB_H

#if __has_include(<X11/Xlib.h>) && __has_include(<X11/Xutil.h>)
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#else
/* 无开发头文件时，只声明本程序调用的 libX11.so.6 公共 ABI。 */
typedef struct _XDisplay Display;
typedef struct _XGC *GC;
typedef unsigned long XID, Atom, Colormap, Drawable, Pixmap, Window;
typedef int Bool, Status;
#define False 0
#define Expose 12
#define DestroyNotify 17
#define ConfigureNotify 22
#define ClientMessage 33
#define ExposureMask (1L << 15)
#define StructureNotifyMask (1L << 17)
#define PMinSize (1L << 4)

typedef struct {
    long flags;
    int x, y, width, height;
    int min_width, min_height;
    int max_width, max_height;
    int width_inc, height_inc;
    struct { int x, y; } min_aspect, max_aspect;
    int base_width, base_height, win_gravity;
} XSizeHints;

typedef struct {
    short x, y;
    unsigned short width, height;
} XRectangle;

typedef struct {
    unsigned long pixel;
    unsigned short red, green, blue;
    char flags, pad;
} XColor;

typedef struct {
    int type;
    unsigned long serial;
    Bool send_event;
    Display *display;
    Window window;
    Atom message_type;
    int format;
    union { char b[20]; short s[10]; long l[5]; } data;
} XClientMessageEvent;

typedef struct {
    int type;
    Display *display;
    XID resourceid;
    unsigned long serial;
    unsigned char error_code, request_code, minor_code;
} XErrorEvent;

typedef union _XEvent {
    int type;
    XClientMessageEvent xclient;
    long pad[24];
} XEvent;

Display *XOpenDisplay(const char *name);
int XCloseDisplay(Display *display);
int XDefaultScreen(Display *display);
int XDisplayWidth(Display *display, int screen);
int XDisplayHeight(Display *display, int screen);
int XDefaultDepth(Display *display, int screen);
Window XRootWindow(Display *display, int screen);
Colormap XDefaultColormap(Display *display, int screen);
unsigned long XWhitePixel(Display *display, int screen);
unsigned long XBlackPixel(Display *display, int screen);
Status XAllocColor(Display *display, Colormap map, XColor *color);
Window XCreateSimpleWindow(Display *display, Window parent, int x, int y,
                           unsigned width, unsigned height, unsigned border_width,
                           unsigned long border, unsigned long background);
int XStoreName(Display *display, Window window, const char *name);
int XSelectInput(Display *display, Window window, long mask);
Atom XInternAtom(Display *display, const char *name, Bool only_if_exists);
Status XSetWMProtocols(Display *display, Window window, Atom *protocols, int count);
void XSetWMNormalHints(Display *display, Window window, XSizeHints *hints);
GC XCreateGC(Display *display, Drawable drawable, unsigned long mask, void *values);
int XSetForeground(Display *display, GC gc, unsigned long pixel);
Pixmap XCreatePixmap(Display *display, Drawable drawable, unsigned width,
                     unsigned height, unsigned depth);
int XFreePixmap(Display *display, Pixmap pixmap);
int XFillRectangle(Display *display, Drawable drawable, GC gc, int x, int y,
                   unsigned width, unsigned height);
int XFillRectangles(Display *display, Drawable drawable, GC gc, XRectangle *rects, int count);
int XCopyArea(Display *display, Drawable src, Drawable dst, GC gc, int x, int y,
              unsigned width, unsigned height, int dst_x, int dst_y);
int XSetGraphicsExposures(Display *display, GC gc, Bool exposures);
int XClearArea(Display *display, Window window, int x, int y, unsigned width,
               unsigned height, Bool exposures);
Status XGetGeometry(Display *display, Drawable drawable, Window *root, int *x,
                    int *y, unsigned *width, unsigned *height, unsigned *border,
                    unsigned *depth);
int XMapWindow(Display *display, Window window);
int XFlush(Display *display);
int XPending(Display *display);
int XNextEvent(Display *display, XEvent *event);
int XConnectionNumber(Display *display);
int (*XSetErrorHandler(int (*handler)(Display *, XErrorEvent *)))(Display *, XErrorEvent *);
int (*XSetIOErrorHandler(int (*handler)(Display *)))(Display *);
#endif

#endif
