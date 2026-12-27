use crate::config::{checked_routes, item_error, lock_path, next_revision, persist, request_key, routes, staged};
use crate::{http, Config};
use jchtools_foundation::app_exit::{self, ModuleLifetime, Phase};
use jchtools_foundation::background_runtime::{self, Status};
use jchtools_foundation::logging;
use jchtools_foundation::tool_catalog::CapabilityKey as Key;
use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

mod windows;
#[cfg(test)]
mod tests;

const MAX_CONNECTIONS: usize = 8;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const BUSY: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Length: 0\r\n\r\n";

#[derive(Default)]
struct Table {
    config: Config,
    keys: HashMap<String, (usize, bool)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    Dormant,
    Open,
    Paused,
    Stopped,
}

struct Connection<S> {
    socket: Option<S>,
    started: bool,
}

struct State<L, S> {
    gate: Gate,
    initialized: bool,
    table: Table,
    listeners: Option<L>,
    failure: Option<String>,
    generation: u64,
    next_listener: usize,
    connections: [Connection<S>; MAX_CONNECTIONS],
    lifetime: Option<ModuleLifetime>,
    lease: Option<File>,
}

impl<L, S> State<L, S> {
    fn new() -> Self {
        Self {
            gate: Gate::Dormant,
            initialized: false,
            table: Table::default(),
            listeners: None,
            failure: None,
            generation: 0,
            next_listener: 0,
            connections: std::array::from_fn(|_| Connection { socket: None, started: false }),
            lifetime: None,
            lease: None,
        }
    }

    fn port(&self) -> Option<u16> {
        self.listeners.as_ref().map(|_| self.table.config.port)
    }

    fn status(&self) -> (Status, String) {
        match self.gate {
            Gate::Dormant => return (Status::Disabled, "文件服务器未启动：仅随常驻后台运行".into()),
            Gate::Paused => return (Status::Stopping, "文件服务器暂停接收请求，等待退出决定".into()),
            Gate::Stopped => return (Status::Disabled, "文件服务器已停止".into()),
            Gate::Open => {}
        }
        if !self.initialized {
            return (Status::Starting, "正在加载文件服务器配置".into());
        }
        if let Some(reason) = &self.failure {
            return (Status::Failed, reason.clone());
        }
        if let Some(port) = self.port() {
            (Status::Ready, format!("文件服务器正在监听端口 {port}（所有接口）"))
        } else {
            (Status::Disabled, "文件服务器未配置发布项，未监听".into())
        }
    }

    fn publish(&self) {
        let (status, reason) = self.status();
        background_runtime::publish(
            Key::FileServer,
            status,
            Some(&reason[..reason.floor_char_boundary(400)]),
        );
    }

    fn accepting(&self) -> bool {
        self.gate == Gate::Open
    }

    fn available_slot(&self) -> Option<usize> {
        self.connections.iter().position(|connection| connection.socket.is_none())
    }

    fn finish(&mut self, slot: usize) {
        self.connections[slot] = Connection { socket: None, started: false };
        self.release_if_drained();
    }

    fn reserve(&mut self, slot: usize, socket: S) {
        self.connections[slot] = Connection { socket: Some(socket), started: false };
    }

    fn lookup(&mut self, generation: u64, slot: usize, key: Option<&str>) -> Option<(String, bool)> {
        let revision = self.table.config.revision;
        if self.gate == Gate::Stopped || generation != self.generation {
            tracing::debug!(event = "file_server_route_revoked", revision, "连接的发布入口已撤销");
            return None;
        }
        let Some(&(index, metadata)) = key.and_then(|key| self.table.keys.get(key)) else {
            tracing::debug!(event = "file_server_route_missing", revision, "请求未匹配发布项");
            return None;
        };
        self.connections[slot].started = true;
        let item = &self.table.config.items[index];
        tracing::debug!(event = "file_server_route_matched", revision, item_index = index, path = %item.path, metadata, "请求匹配发布项");
        Some((item.file.clone(), metadata))
    }

    fn invalidate_pending(&mut self, close: &impl Fn(&S)) {
        self.generation += 1;
        for socket in self.connections.iter().filter(|connection| !connection.started).filter_map(|connection| connection.socket.as_ref()) {
            close(socket);
        }
    }

    fn release_if_drained(&mut self) {
        if self.gate == Gate::Stopped && self.connections.iter().all(|connection| connection.socket.is_none()) {
            self.lease = None;
            self.lifetime = None;
        }
    }
}

trait ListenerSet {
    fn activate(&mut self);
    fn resume(&self);
}

struct Runtime<L, S> {
    // Startup, commits and exit phases serialize here, independently of requests and status reads.
    operation: Mutex<()>,
    state: Mutex<State<L, S>>,
    cancelled: AtomicBool,
}

impl<L: ListenerSet, S> Runtime<L, S> {
    fn new() -> Self {
        Self {
            operation: Mutex::new(()),
            state: Mutex::new(State::new()),
            cancelled: AtomicBool::new(false),
        }
    }

    fn state(&self) -> MutexGuard<'_, State<L, S>> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn operation(&self) -> MutexGuard<'_, ()> {
        self.operation.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // Caller owns the operation lock. Resident restore runs on the existing host control worker.
    fn initialize(
        &self,
        acquire: impl FnOnce() -> Result<File, String>,
        load: impl FnOnce() -> Result<Config, String>,
        bind: impl FnOnce(u16) -> io::Result<L>,
    ) {
        {
            let state = self.state();
            if state.gate != Gate::Open || state.initialized {
                return;
            }
        }
        let _span = logging::operation_span("file_server", "restore").entered();
        let lease = match acquire() {
            Ok(lease) => lease,
            Err(error) => {
                tracing::warn!(event = "file_server_ownership_rejected", %error, "文件服务器未取得用户配置的独占权");
                let mut state = self.state();
                state.initialized = true;
                state.failure = Some(error);
                state.publish();
                return;
            }
        };
        let loaded = load().and_then(|config| Ok(Table { keys: routes(&config)?, config }));
        let mut failure = None;
        let mut listeners = None;
        if let Ok(table) = &loaded {
            if !table.keys.is_empty() {
                let port = table.config.port;
                match bind(port) {
                    Ok(bound) => listeners = Some(bound),
                    Err(error) => failure = Some(bind_failure(port, None, &error)),
                }
            }
        }
        let mut state = self.state();
        state.initialized = true;
        match loaded {
            Ok(table) => {
                state.lease = Some(lease);
                state.table = table;
                if let Some(listener) = &mut listeners {
                    listener.activate();
                }
                state.listeners = listeners;
                state.failure = failure;
                tracing::info!(event = "file_server_restore_finished", revision = state.table.config.revision, port = ?state.port(), "已恢复文件服务器配置");
            }
            Err(error) => {
                tracing::warn!(event = "file_server_restore_failed", %error, "无法恢复文件服务器配置");
                state.failure = Some(format!("文件服务器未监听：{error}"));
            }
        }
        state.publish();
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_with(
        &self,
        acquire: impl FnOnce() -> Result<File, String>,
        load: impl FnOnce() -> Result<Config, String>,
        read_draft: impl FnOnce() -> Result<Config, String>,
        bind: impl Fn(u16) -> io::Result<L>,
        write: impl FnOnce(&Config) -> Result<(), String>,
        close: impl Fn(&S),
        available: impl Fn(&str) -> Result<bool, String>,
    ) -> Result<(), String> {
        let _operation = self.operation();
        let mut config = read_draft()?;
        if self.state().gate != Gate::Open {
            return Err("文件服务器只在常驻后台运行，当前不接受配置".into());
        }
        self.initialize(acquire, load, &bind);
        let (base, previous_port) = {
            let state = self.state();
            if state.lease.is_none() {
                return Err(state.status().1);
            }
            (state.table.config.revision, state.port())
        };
        tracing::debug!(event = "file_server_config_checked", current_revision = base, submitted_revision = config.revision, requested_port = config.port, actual_port = ?previous_port, "校验文件服务器配置修订");
        config.revision = next_revision(base, config.revision)?;
        let keys = checked_routes(&config)?;
        for (key, &(index, metadata)) in &keys {
            if metadata {
                continue;
            }
            let item = &config.items[index];
            let unchanged = {
                let state = self.state();
                state.table.keys.get(key).is_some_and(|&(previous, metadata)| {
                    !metadata && state.table.config.items[previous].file == item.file
                })
            };
            if !unchanged {
                available(&item.file).map_err(|error| item_error(index, error))?;
            }
        }
        let keep_listener = !keys.is_empty() && previous_port == Some(config.port);
        let mut failure = None;
        let mut listeners = if keys.is_empty() || keep_listener {
            None
        } else {
            match bind(config.port) {
                Ok(bound) => Some(bound),
                Err(error) => {
                    let reason = bind_failure(config.port, previous_port, &error);
                    if previous_port.is_some() {
                        let mut state = self.state();
                        state.failure = Some(reason.clone());
                        state.publish();
                        return Err(reason);
                    }
                    failure = Some(reason);
                    None
                }
            }
        };
        write(&config)?;
        let mut state = self.state();
        if !keep_listener {
            if let Some(listener) = &mut listeners {
                listener.activate();
            }
            state.listeners = listeners;
            state.next_listener = 0;
            state.invalidate_pending(&close);
        }
        state.table = Table { config, keys };
        state.failure = failure;
        state.publish();
        tracing::info!(event = "file_server_config_committed", revision = state.table.config.revision, port = ?state.port(), requested_port = state.table.config.port, previous_port = ?previous_port, item_count = state.table.config.items.len(), "已保存并应用文件服务器配置");
        Ok(())
    }

    fn exit(&self, phase: Phase, close: impl Fn(&S)) -> Vec<String> {
        let _operation = self.operation();
        let mut state = self.state();
        match phase {
            Phase::Prepare => {
                if state.gate == Gate::Open {
                    state.gate = Gate::Paused;
                    state.publish();
                    tracing::info!(event = "file_server_intake_paused", port = ?state.port(), "暂停接收文件服务器请求");
                }
                if state.connections.iter().any(|connection| connection.socket.is_some()) {
                    return vec!["文件服务器正在处理请求".into()];
                }
            }
            Phase::Cancel if state.gate == Gate::Paused => {
                state.gate = Gate::Open;
                state.publish();
                if let Some(listeners) = &state.listeners {
                    listeners.resume();
                }
                tracing::info!(event = "file_server_intake_resumed", port = ?state.port(), "撤销退出，恢复接收文件服务器请求");
            }
            Phase::Stop if matches!(state.gate, Gate::Open | Gate::Paused) => {
                self.cancelled.store(true, Ordering::Release);
                state.gate = Gate::Stopped;
                let port = state.port();
                state.listeners = None;
                for socket in state.connections.iter().filter_map(|connection| connection.socket.as_ref()) {
                    close(socket);
                }
                state.release_if_drained();
                state.publish();
                tracing::info!(event = "file_server_stopped", ?port, "已释放文件服务器监听并取消连接");
            }
            _ => {}
        }
        Vec::new()
    }
}

fn acquire() -> Result<File, String> {
    lock(&lock_path()?)
}

fn lock(path: &Path) -> Result<File, String> {
    let open_error = |error: io::Error| format!("文件服务器未监听：无法锁定用户配置（{error}）");
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(path).map_err(open_error)?;
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => "文件服务器未监听：本用户的另一个会话正在管理文件服务器；请在该会话操作，或先退出该后台再重启本会话的后台".into(),
        TryLockError::Error(error) => open_error(error),
    })?;
    Ok(file)
}

fn bind_failure(port: u16, previous_port: Option<u16>, error: &io::Error) -> String {
    tracing::warn!(event = "file_server_bind_failed", port, actual_port = ?previous_port, os_error = ?error.raw_os_error(), %error, "文件服务器监听失败");
    previous_port.map_or_else(
        || format!("文件服务器未监听：端口 {port} 不可用（{error}）；请修改端口后重试"),
        |previous| format!("端口 {port} 监听失败（{error}），原端口 {previous} 仍在监听；请修改端口后重试"),
    )
}

type NativeRuntime = Runtime<Listeners, TcpStream>;

struct Listeners {
    sockets: Vec<TcpListener>,
    signal: Arc<windows::Signal>,
    start: Option<mpsc::Sender<()>>,
}

impl ListenerSet for Listeners {
    fn activate(&mut self) {
        if let Some(start) = self.start.take() {
            let _ = start.send(());
        }
    }

    fn resume(&self) {
        self.signal.set();
    }
}

impl Drop for Listeners {
    fn drop(&mut self) {
        self.signal.set();
    }
}

#[must_use]
pub struct Controller {
    runtime: Arc<NativeRuntime>,
}

impl Controller {
    pub fn new() -> Self {
        Self { runtime: Arc::new(Runtime::new()) }
    }

    pub fn resident(&mut self) {
        let _operation = self.runtime.operation();
        let mut state = self.runtime.state();
        if state.gate != Gate::Dormant {
            return;
        }
        let span = logging::operation_span("file_server", "resident");
        let _entered = span.enter();
        state.gate = Gate::Open;
        let runtime = Arc::downgrade(&self.runtime);
        let lifetime = if app_exit::hosting_modules() {
            app_exit::listen_named_module("文件服务器", move |phase| {
                Ok(runtime.upgrade().map_or_else(Vec::new, |runtime| runtime.exit(phase, shutdown)))
            })
        } else {
            Err("文件服务器只能在统一常驻后台启动".into())
        };
        match lifetime {
            Ok(lifetime) => {
                state.lifetime = Some(lifetime);
                state.publish();
                drop(state);
                self.runtime.initialize(acquire, Config::load, |port| bind(&self.runtime, port));
            }
            Err(error) => {
                tracing::warn!(event = "file_server_activation_failed", %error, "无法激活文件服务器");
                state.initialized = true;
                state.failure = Some(error);
                state.publish();
            }
        }
    }

    pub fn apply(&mut self, id: &str) -> Result<(), String> {
        let _span = logging::operation_span("file_server", "apply").entered();
        let result = self.runtime.apply_with(acquire, Config::load, || staged(id), |port| bind(&self.runtime, port), persist, shutdown, crate::availability);
        if let Err(error) = &result {
            tracing::warn!(event = "file_server_config_rejected", %error, "拒绝文件服务器配置");
        }
        result
    }

    pub fn status(&self) -> String {
        self.runtime.state().status().1
    }

    pub fn stop(&mut self) {
        self.runtime.exit(Phase::Stop, shutdown);
    }
}

impl Default for Controller {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.stop();
    }
}

fn bind(runtime: &Arc<NativeRuntime>, port: u16) -> io::Result<Listeners> {
    let (sockets, signal) = windows::bind(port)?;
    let sockets = sockets.into_iter().map(TcpListener::from).collect();
    let signal = Arc::new(signal);
    let (start, active) = mpsc::channel();
    let worker_signal = Arc::clone(&signal);
    let runtime = Arc::clone(runtime);
    let span = tracing::Span::current();
    thread::Builder::new().name("file-server-listener".into()).spawn(move || {
        if active.recv().is_ok() {
            let _entered = span.enter();
            if let Err(error) = dispatch(&runtime, &worker_signal, port) {
                let _operation = runtime.operation();
                let mut state = runtime.state();
                if state.listeners.as_ref().is_some_and(|listener| Arc::ptr_eq(&listener.signal, &worker_signal)) {
                    state.listeners = None;
                    state.invalidate_pending(&shutdown);
                    state.failure = Some(bind_failure(port, None, &error));
                    state.publish();
                }
            }
        }
    })?;
    Ok(Listeners { sockets, signal, start: Some(start) })
}

fn shutdown(stream: &TcpStream) {
    let _ = stream.shutdown(Shutdown::Both);
}

struct Work {
    runtime: Arc<NativeRuntime>,
    slot: usize,
    generation: u64,
}

impl Drop for Work {
    fn drop(&mut self) {
        self.runtime.state().finish(self.slot);
    }
}

fn dispatch(runtime: &Arc<NativeRuntime>, signal: &Arc<windows::Signal>, port: u16) -> io::Result<()> {
    loop {
        {
            let state = runtime.state();
            let Some(listeners) = state.listeners.as_ref().filter(|listeners| Arc::ptr_eq(&listeners.signal, signal)) else {
                return Ok(());
            };
            signal.reset(listeners.sockets.iter().map(windows::raw))?;
        }
        loop {
            let mut state = runtime.state();
            if !state.listeners.as_ref().is_some_and(|listeners| Arc::ptr_eq(&listeners.signal, signal)) {
                return Ok(());
            }
            if !state.accepting() {
                break;
            }
            let Some((mut stream, peer)) = accept(&mut state, port) else {
                break;
            };
            let request_id = logging::new_operation_id();
            let span = tracing::info_span!("operation", component = "file_server", operation = "request", operation_id = %request_id, %peer, port);
            let Some(slot) = state.available_slot() else {
                let revision = state.table.config.revision;
                drop(state);
                let _span = span.enter();
                let response_sent = stream.set_nonblocking(true).is_ok() && reject_busy(&mut stream);
                tracing::warn!(event = "file_server_overloaded", revision, response_sent, "连接过载，拒绝文件服务器请求");
                continue;
            };
            let socket = match stream.try_clone() {
                Ok(socket) => socket,
                Err(error) => {
                    drop(state);
                    let _span = span.enter();
                    tracing::warn!(event = "file_server_connection_failed", %error, "无法接管文件服务器连接");
                    continue;
                }
            };
            state.reserve(slot, socket);
            let work = Work { runtime: Arc::clone(runtime), slot, generation: state.generation };
            drop(state);
            let request_span = span.clone();
            if let Err(error) = thread::Builder::new().name("file-server-request".into()).spawn(move || {
                let _entered = request_span.enter();
                transfer(stream, work);
            }) {
                let _entered = span.enter();
                tracing::warn!(event = "file_server_connection_failed", %error, "无法启动文件服务器传输线程");
            }
        }
        signal.wait()?;
    }
}

fn accept(state: &mut State<Listeners, TcpStream>, port: u16) -> Option<(TcpStream, SocketAddr)> {
    let listeners = &state.listeners.as_ref()?.sockets;
    for _ in 0..listeners.len() {
        let i = state.next_listener;
        state.next_listener = (i + 1) % listeners.len();
        match listeners[i].accept() {
            Ok(connection) => return Some(connection),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => tracing::warn!(event = "file_server_accept_failed", port, %error, "文件服务器接收连接失败"),
        }
    }
    None
}

fn reject_busy(stream: &mut impl Write) -> bool {
    stream.write(BUSY).is_ok_and(|n| n == BUSY.len())
}

impl http::RequestStream for TcpStream {
    fn check_peer(&self) -> io::Result<()> {
        if windows::peer_readable(windows::raw(self))? {
            if let Some(error) = self.take_error()? {
                return Err(error);
            }
            // 不消费请求数据；对方正常半关闭写端仍可接收文件。
            self.peek(&mut [0])?;
        }
        Ok(())
    }
}

fn transfer(mut stream: TcpStream, work: Work) {
    let result = windows::detach(windows::raw(&stream))
        .and_then(|()| stream.set_nonblocking(false))
        .and_then(|()| stream.set_read_timeout(Some(IO_TIMEOUT)))
        .and_then(|()| stream.set_write_timeout(Some(IO_TIMEOUT)));
    if let Err(error) = result {
        tracing::warn!(event = "file_server_connection_failed", %error, "无法为文件服务器连接设置超时");
    } else {
        http::serve(&mut stream, |target| {
            let key = request_key(target);
            work.runtime.state().lookup(work.generation, work.slot, key.as_deref())
        }, &work.runtime.cancelled);
    }
    drop(stream);
    drop(work);
}
