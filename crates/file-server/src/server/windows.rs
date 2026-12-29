use std::io;
use std::mem::{size_of, MaybeUninit};
use std::os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket};
use std::ptr;
use std::sync::LazyLock;
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Networking::WinSock::{
    bind as bind_address, listen, setsockopt, WSACloseEvent, WSACreateEvent, WSAEnumNetworkEvents,
    WSAEventSelect, WSAGetLastError, WSAPoll, WSAResetEvent, WSASetEvent, WSASocketW, WSAStartup,
    WSAWaitForMultipleEvents, AF_INET, AF_INET6, FD_ACCEPT, INVALID_SOCKET, IPPROTO_IPV6,
    IPPROTO_TCP, IPV6_V6ONLY, POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, SOCKADDR_IN, SOCKADDR_IN6,
    SOCKET, SOCKET_ERROR, SOCK_STREAM, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, WSADATA, WSAEADDRNOTAVAIL,
    WSAEAFNOSUPPORT, WSAEINVAL, WSAENOPROTOOPT, WSAEOPNOTSUPP, WSAEPROTONOSUPPORT, WSAEVENT,
    WSANETWORKEVENTS, WSAPOLLFD, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED, WSA_INFINITE,
    WSA_INVALID_EVENT,
};

// Match the process-wide lifetime of std's own Winsock initialization: an accepted socket may
// outlive the listener (including during a port change), so per-listener cleanup isn't safe.
static WINSOCK: LazyLock<Result<(), i32>> = LazyLock::new(|| {
    let mut data = MaybeUninit::<WSADATA>::uninit();
    // SAFETY: WSAStartup writes WSADATA to this correctly sized allocation.
    let code = unsafe { WSAStartup(0x0202, data.as_mut_ptr()) };
    if code == 0 { Ok(()) } else { Err(code) }
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stack {
    Dual,
    V6,
    V4,
}

enum BindError {
    Unavailable(io::Error),
    NeedsSplit,
    Failed(io::Error),
}

impl BindError {
    fn address(error: io::Error) -> Self {
        if matches!(error.raw_os_error(), Some(WSAEAFNOSUPPORT | WSAEPROTONOSUPPORT | WSAEADDRNOTAVAIL)) {
            Self::Unavailable(error)
        } else {
            Self::Failed(error)
        }
    }
}

fn bind_all<S>(mut bind: impl FnMut(Stack) -> Result<S, BindError>) -> io::Result<Vec<S>> {
    match bind(Stack::Dual) {
        Ok(socket) => return Ok(vec![socket]),
        Err(BindError::Failed(error)) => return Err(error),
        Err(BindError::Unavailable(_) | BindError::NeedsSplit) => {}
    }
    let ipv6 = match bind(Stack::V6) {
        Ok(socket) => Some(socket),
        Err(BindError::Unavailable(_)) => None,
        Err(BindError::Failed(error)) => return Err(error),
        Err(BindError::NeedsSplit) => unreachable!("only dual stack can require splitting"),
    };
    match bind(Stack::V4) {
        Ok(ipv4) => Ok(ipv6.into_iter().chain(Some(ipv4)).collect()),
        Err(BindError::Unavailable(error)) if ipv6.is_none() => Err(error),
        Err(BindError::Unavailable(_)) => Ok(ipv6.into_iter().collect()),
        Err(BindError::Failed(error)) => Err(error),
        Err(BindError::NeedsSplit) => unreachable!("only dual stack can require splitting"),
    }
}

pub(super) fn bind(port: u16) -> io::Result<(Vec<OwnedSocket>, Signal)> {
    (*WINSOCK).map_err(io::Error::from_raw_os_error)?;
    let signal = Signal::new()?;
    let sockets = bind_all(|stack| bind_one(stack, port))?;
    for socket in &sockets {
        // SAFETY: socket and event remain owned by the returned listener set.
        if unsafe { WSAEventSelect(raw(socket), signal.0, FD_ACCEPT.cast_signed()) } == SOCKET_ERROR {
            return Err(last_error());
        }
    }
    Ok((sockets, signal))
}

// The listener set and its dispatcher share this event, so retirement can close sockets and
// wake the dispatcher without closing a handle while the dispatcher is parked on it.
pub(super) struct Signal(WSAEVENT);

impl Signal {
    fn new() -> io::Result<Self> {
        // SAFETY: this call has no inputs, and returns an ordinary manual-reset event handle.
        let event = unsafe { WSACreateEvent() };
        if event == WSA_INVALID_EVENT { Err(last_error()) } else { Ok(Self(event)) }
    }

    pub(super) fn set(&self) {
        // SAFETY: this event is alive through the signal's shared ownership.
        unsafe { WSASetEvent(self.0) };
    }

    pub(super) fn wait(&self) -> io::Result<()> {
        let handle = self.0 as HANDLE;
        // SAFETY: the input array consists of one live handle; this is a non-alertable wait.
        if unsafe { WSAWaitForMultipleEvents(1, &handle, 0, WSA_INFINITE, 0) } == WAIT_OBJECT_0 {
            Ok(())
        } else {
            Err(last_error())
        }
    }

    pub(super) fn reset(&self, sockets: impl Iterator<Item = SOCKET>) -> io::Result<()> {
        // SAFETY: the caller keeps both the event and every registered socket alive.
        if unsafe { WSAResetEvent(self.0) } == 0 {
            return Err(last_error());
        }
        // Reset the shared event before clearing each socket's own recorded readiness.
        // Passing zero prevents enumeration from clearing another socket's concurrent signal.
        for socket in sockets {
            let mut events = MaybeUninit::<WSANETWORKEVENTS>::uninit();
            // SAFETY: WinSock writes into the correctly sized events buffer.
            if unsafe { WSAEnumNetworkEvents(socket, WSA_INVALID_EVENT, events.as_mut_ptr()) } == SOCKET_ERROR {
                return Err(last_error());
            }
        }
        Ok(())
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the event and no references to it remain.
        unsafe { WSACloseEvent(self.0) };
    }
}

pub(super) fn detach(socket: SOCKET) -> io::Result<()> {
    // SAFETY: the caller owns the accepted socket. This removes inherited event selection
    // before switching that connection from non-blocking mode to timed blocking I/O.
    if unsafe { WSAEventSelect(socket, WSA_INVALID_EVENT, 0) } == SOCKET_ERROR {
        Err(last_error())
    } else {
        Ok(())
    }
}

pub(super) fn peer_readable(fd: SOCKET) -> io::Result<bool> {
    let mut socket = WSAPOLLFD { fd, events: POLLRDNORM, revents: 0 };
    // SAFETY: 调用方在同步轮询期间持有连接，描述符数组只有一个元素。
    if unsafe { WSAPoll(&raw mut socket, 1, 0) } == SOCKET_ERROR {
        return Err(last_error());
    }
    if socket.revents & POLLNVAL != 0 {
        return Err(io::ErrorKind::NotConnected.into());
    }
    Ok(socket.revents & (POLLRDNORM | POLLHUP | POLLERR) != 0)
}

#[allow(clippy::cast_possible_truncation)] // RawSocket and SOCKET use the native Winsock handle width.
pub(super) fn raw(socket: &impl AsRawSocket) -> SOCKET {
    socket.as_raw_socket() as SOCKET
}

fn last_error() -> io::Error {
    // SAFETY: reads the calling thread's Winsock error.
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
}

#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // size and backlog fit the C ABI's signed int
fn option(socket: SOCKET, level: i32, name: i32, value: i32) -> io::Result<()> {
    // SAFETY: socket is owned by the caller, and the option buffer contains a valid i32.
    let status = unsafe { setsockopt(socket, level, name, ptr::from_ref(&value).cast(), size_of::<i32>() as i32) };
    if status == SOCKET_ERROR { Err(last_error()) } else { Ok(()) }
}

fn create_listener<T>(stack: Stack, create: impl FnOnce(i32, u32) -> T) -> T {
    let family = if stack == Stack::V4 {
        AF_INET
    } else {
        AF_INET6
    };
    // 接受的连接继承监听套接字属性；阻塞读写超时也要求启用重叠 I/O。
    create(
        i32::from(family),
        WSA_FLAG_NO_HANDLE_INHERIT | WSA_FLAG_OVERLAPPED,
    )
}

#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // size and backlog fit the C ABI's signed int
fn bind_one(stack: Stack, port: u16) -> Result<OwnedSocket, BindError> {
    let socket = create_listener(stack, |family, flags| {
        // SAFETY: 不提供协议结构，其余参数指定 TCP 套接字。
        unsafe { WSASocketW(family, SOCK_STREAM, IPPROTO_TCP, ptr::null(), 0, flags) }
    });
    if socket == INVALID_SOCKET {
        return Err(BindError::address(last_error()));
    }
    // SAFETY: WSASocketW just returned this socket and no other owner exists.
    let owned = unsafe { OwnedSocket::from_raw_socket(socket as _) };
    option(socket, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, 1).map_err(BindError::Failed)?;
    // A new IPv6 socket on Windows defaults to IPV6_V6ONLY.
    if stack == Stack::Dual {
        if let Err(error) = option(socket, IPPROTO_IPV6, IPV6_V6ONLY, 0) {
            return Err(if matches!(error.raw_os_error(), Some(WSAENOPROTOOPT | WSAEOPNOTSUPP | WSAEINVAL)) {
                BindError::NeedsSplit
            } else {
                BindError::Failed(error)
            });
        }
    }
    let status = if stack == Stack::V4 {
        let addr = SOCKADDR_IN { sin_family: AF_INET, sin_port: port.to_be(), ..Default::default() };
        // SAFETY: the family and size match the initialized IPv4 address.
        unsafe { bind_address(socket, ptr::from_ref(&addr).cast(), size_of::<SOCKADDR_IN>() as i32) }
    } else {
        let addr = SOCKADDR_IN6 { sin6_family: AF_INET6, sin6_port: port.to_be(), ..Default::default() };
        // SAFETY: the family and size match the initialized IPv6 address.
        unsafe { bind_address(socket, ptr::from_ref(&addr).cast(), size_of::<SOCKADDR_IN6>() as i32) }
    };
    if status == SOCKET_ERROR {
        return Err(BindError::address(last_error()));
    }
    // SAFETY: the socket has been bound and is still owned by `owned`.
    if unsafe { listen(socket, super::MAX_CONNECTIONS as i32) } == SOCKET_ERROR {
        return Err(BindError::Failed(last_error()));
    }
    Ok(owned)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn listeners_support_blocking_io_timeouts_without_handle_inheritance() {
        for stack in [Stack::Dual, Stack::V6, Stack::V4] {
            let result = create_listener(stack, |_, flags| {
                if flags & WSA_FLAG_OVERLAPPED == 0 {
                    Err("连接不能执行阻塞读写超时")
                } else if flags & WSA_FLAG_NO_HANDLE_INHERIT == 0 {
                    Err("监听句柄可被子进程继承")
                } else {
                    Ok(())
                }
            });
            assert_eq!(result, Ok(()), "{stack:?}");
        }
    }

    #[test]
    fn dual_stack_does_not_reserve_any_redundant_socket() {
        assert_eq!(bind_all(|stack| Ok(stack)).unwrap(), [Stack::Dual]);
    }

    #[test]
    fn split_stack_requires_every_available_family() {
        let unavailable = || BindError::Unavailable(io::Error::from_raw_os_error(WSAEAFNOSUPPORT));
        assert_eq!(bind_all(|stack| match stack {
            Stack::Dual => Err(BindError::NeedsSplit),
            stack => Ok(stack),
        }).unwrap(), [Stack::V6, Stack::V4]);
        assert_eq!(bind_all(|stack| match stack {
            Stack::V4 => Ok(stack),
            _ => Err(unavailable()),
        }).unwrap(), [Stack::V4]);
        assert_eq!(bind_all(|stack| match stack {
            Stack::Dual => Err(BindError::NeedsSplit),
            Stack::V6 => Ok(stack),
            Stack::V4 => Err(unavailable()),
        }).unwrap(), [Stack::V6]);
        assert_eq!(bind_all::<()>(|_| Err(unavailable())).unwrap_err().raw_os_error(), Some(WSAEAFNOSUPPORT));
        for failing in [Stack::Dual, Stack::V6, Stack::V4] {
            let error = bind_all(|stack| if stack == failing {
                Err(BindError::Failed(io::ErrorKind::AddrInUse.into()))
            } else if stack == Stack::Dual {
                Err(BindError::NeedsSplit)
            } else {
                Ok(stack)
            }).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        }
    }

    #[test]
    fn only_protocol_unavailability_permits_partial_binding() {
        assert!(matches!(BindError::address(io::Error::from_raw_os_error(WSAEAFNOSUPPORT)), BindError::Unavailable(_)));
        assert!(matches!(BindError::address(io::ErrorKind::AddrInUse.into()), BindError::Failed(_)));
    }
}
