use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use i_slint_core::window::{WindowAdapter, WindowInner};
use i_slint_core::InternalToken;
use slint::{ComponentHandle, Global, PlatformError, StrongHandle, Timer, TimerMode, Window};
use slint_interpreter::{
    CompilationResult, Compiler, ComponentDefinition, ComponentInstance, Value,
};

use crate::LiveSpec;

const ICON: &str = "resources/app-icon.png";
const SNAP_THEME: Member = ("SnapTheme", "apply-dark");
const EMBEDDED_BASE: &str = "https://jchtools.invalid/";
const POLL_INTERVAL: Duration = Duration::from_millis(250);

type Member = (&'static str, &'static str);
type Callback = Rc<dyn Fn(&[Value]) -> Value>;
type Snapshot = BTreeMap<PathBuf, (SystemTime, u64)>;

thread_local! {
    static HANDLES: RefCell<HashMap<u64, Weak<LiveInner>>> = RefCell::default();
    static COMPILED: RefCell<HashMap<&'static str, Compiled>> = RefCell::default();
}
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// 开发构建的窗口句柄；热重载只替换内部组件。
pub struct LiveWindow<T: LiveSpec>(Rc<LiveInner>, PhantomData<fn() -> T>);

struct LiveInner {
    id: u64,
    adapter: Rc<dyn WindowAdapter>,
    current: RefCell<ComponentInstance>,
    callbacks: RefCell<HashMap<Member, Callback>>,
    snap_dark: Cell<Option<bool>>,
    source: Source,
    timer: Timer,
}

impl Drop for LiveInner {
    fn drop(&mut self) {
        let _ = HANDLES.try_with(|handles| handles.borrow_mut().remove(&self.id));
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Source {
    Checkout(PathBuf),
    Embedded,
}

struct Compiled {
    source: Source,
    snapshot: Snapshot,
    result: Rc<CompilationResult>,
}

impl<T: LiveSpec> LiveWindow<T> {
    pub fn new() -> Result<Self, PlatformError> {
        match checkout_root(T::FILE) {
            Some(root) => Self::open(Source::Checkout(root)),
            None => Self::new_embedded(),
        }
    }

    pub(crate) fn new_embedded() -> Result<Self, PlatformError> {
        Self::open(Source::Embedded)
    }

    /// 从明确指定的仓库根目录启动独立窗口，并监视其中的 UI 源码。
    pub fn new_from_root(root: PathBuf) -> Result<Self, PlatformError> {
        let root = std::path::absolute(root)
            .map_err(|error| PlatformError::Other(format!("无法确定 Slint 源码根目录：{error}")))?;
        Self::open(Source::Checkout(root))
    }

    fn open(source: Source) -> Result<Self, PlatformError> {
        let started = Instant::now();
        let snapshot = source.snapshot(T::FILE).map_err(PlatformError::Other)?;
        let cached = COMPILED.with(|cache| {
            cache.borrow().get(T::FILE).and_then(|compiled| {
                (compiled.source == source && compiled.snapshot == snapshot)
                    .then(|| Rc::clone(&compiled.result))
            })
        });
        let cache_hit = cached.is_some();
        let compiled = match cached {
            Some(compiled) => compiled,
            None => {
                let compiled = Rc::new(compile(&source, T::FILE).map_err(PlatformError::Other)?);
                cache_definition(T::FILE, &source, &snapshot, Rc::clone(&compiled));
                compiled
            }
        };
        let definition = component(&compiled, T::NAME).map_err(PlatformError::Other)?;
        let compile_ms = started.elapsed().as_secs_f64() * 1_000.0;
        let instance = definition.create()?;
        let window = Self(
            Rc::new(LiveInner {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                adapter: WindowInner::from_pub(instance.window()).window_adapter(),
                current: RefCell::new(instance),
                callbacks: RefCell::default(),
                snap_dark: Cell::default(),
                source,
                timer: Timer::default(),
            }),
            PhantomData,
        );
        HANDLES.with(|handles| {
            handles
                .borrow_mut()
                .insert(window.0.id, Rc::downgrade(&window.0));
        });
        window.watch(snapshot);
        tracing::info!(
            cache_hit,
            compile_ms,
            elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0,
            "Slint 开发窗口已就绪"
        );
        Ok(window)
    }

    fn watch(&self, mut snapshot: Snapshot) {
        if self.0.source == Source::Embedded {
            return;
        }
        let weak = Rc::downgrade(&self.0);
        let mut pending = false;
        self.0
            .timer
            .start(TimerMode::Repeated, POLL_INTERVAL, move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let Ok(next) = inner.source.snapshot(T::FILE) else {
                    return;
                };
                if next == snapshot {
                    if std::mem::take(&mut pending) {
                        let _ = Self(inner, PhantomData).reload_snapshot(&snapshot);
                    }
                } else {
                    // 等待一次安静的轮询，合并编辑器同时保存多个文件的改动。
                    snapshot = next;
                    pending = true;
                }
            });
    }

    /// 立即重载当前源；编译或绑定不兼容时继续使用上一次成功的界面。
    pub fn reload(&self) -> Result<(), String> {
        self.reload_snapshot(&self.0.source.snapshot(T::FILE)?)
    }

    fn reload_snapshot(&self, snapshot: &Snapshot) -> Result<(), String> {
        let started = Instant::now();
        let result = self.replace_component(snapshot);
        let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
        match &result {
            Ok(()) => tracing::info!(elapsed_ms, "Slint 热重载完成"),
            Err(error) => tracing::warn!(elapsed_ms, %error, "Slint 热重载失败，保留当前界面"),
        }
        result
    }

    fn replace_component(&self, snapshot: &Snapshot) -> Result<(), String> {
        let compiled = Rc::new(compile(&self.0.source, T::FILE)?);
        let definition = component(&compiled, T::NAME)?;
        let window = self.window();
        let candidate = definition
            .create_detached_with_existing_window(window, InternalToken)
            .map_err(|error| format!("无法创建 Slint 热重载组件：{error}"))?;
        let previous = self.0.current.borrow().clone_strong();
        for &(global, name) in T::INPUTS {
            let value = read_property(&previous, global, name)?;
            // 值相同时保留新版声明式绑定，而不是用一次宿主写入覆盖它。
            if read_property(&candidate, global, name)? != value {
                write_property(&candidate, global, name, value)?;
            }
        }
        for (&(global, name), callback) in self.0.callbacks.borrow().iter() {
            bind_callback(&candidate, global, name, Rc::clone(callback))?;
        }
        // 截图窗口通过函数设置配色，无法从组件的输入属性读回该状态。
        if let Some(dark) = self.0.snap_dark.get() {
            call_member(&candidate, SNAP_THEME.0, SNAP_THEME.1, &[Value::Bool(dark)])?;
        }

        let window_inner = WindowInner::from_pub(window);
        self.0.current.replace(candidate);
        let tree = self.0.current.borrow().as_item_tree(InternalToken);
        window_inner.set_component(&tree);
        if window_inner.is_visible() {
            // 让可见窗口的内部强引用也切换到新组件；不创建或隐藏窗口。
            if let Err(error) = window.show() {
                let tree = previous.as_item_tree(InternalToken);
                self.0.current.replace(previous);
                window_inner.set_component(&tree);
                if let Err(restore_error) = window.show() {
                    tracing::error!(%restore_error, "恢复 Slint 窗口失败");
                }
                return Err(format!("无法显示热重载后的 Slint 窗口：{error}"));
            }
        } else {
            window_inner.ensure_tree_instantiated();
        }
        cache_definition(T::FILE, &self.0.source, snapshot, compiled);
        Ok(())
    }

    pub(crate) fn weak_inner(&self) -> <Self as StrongHandle>::WeakInner {
        self.0.id
    }

    #[track_caller]
    pub(crate) fn read(&self, global: &'static str, name: &'static str) -> Value {
        checked(read_property(&self.0.current.borrow(), global, name))
    }

    #[track_caller]
    pub(crate) fn write(&self, global: &'static str, name: &'static str, value: Value) {
        checked(write_property(
            &self.0.current.borrow(),
            global,
            name,
            value,
        ));
    }

    #[track_caller]
    pub(crate) fn bind(
        &self,
        global: &'static str,
        name: &'static str,
        callback: impl Fn(&[Value]) -> Value + 'static,
    ) {
        let callback: Callback = Rc::new(callback);
        checked(bind_callback(
            &self.0.current.borrow(),
            global,
            name,
            Rc::clone(&callback),
        ));
        self.0
            .callbacks
            .borrow_mut()
            .insert((global, name), callback);
    }

    #[track_caller]
    pub(crate) fn call(&self, global: &'static str, name: &'static str, args: &[Value]) -> Value {
        // 调用 Slint 时可能重新进入宿主回调，不能跨调用持有 RefCell 借用。
        let instance = self.0.current.borrow().clone_strong();
        let result = checked(call_member(&instance, global, name, args));
        if (global, name) == SNAP_THEME {
            if let [Value::Bool(dark)] = args {
                self.0.snap_dark.set(Some(*dark));
            }
        }
        result
    }
}

impl<T: LiveSpec> StrongHandle for LiveWindow<T> {
    // slint::Weak 可跨线程传递和销毁。这里只存编号，非线程安全的 Rc 留在 GUI 线程。
    type WeakInner = u64;

    fn upgrade_from_weak_inner(id: &Self::WeakInner) -> Option<Self> {
        HANDLES
            .try_with(|handles| {
                handles
                    .borrow()
                    .get(id)?
                    .upgrade()
                    .map(|inner| Self(inner, PhantomData))
            })
            .ok()
            .flatten()
    }
}

impl<T: LiveSpec> ComponentHandle for LiveWindow<T> {
    fn as_weak(&self) -> slint::Weak<Self> {
        slint::Weak::new(self.weak_inner())
    }

    fn clone_strong(&self) -> Self {
        Self(Rc::clone(&self.0), PhantomData)
    }

    fn show(&self) -> Result<(), PlatformError> {
        self.window().show()
    }

    fn hide(&self) -> Result<(), PlatformError> {
        self.window().hide()
    }

    fn window(&self) -> &Window {
        self.0.adapter.window()
    }

    fn run(&self) -> Result<(), PlatformError> {
        self.show()?;
        slint::run_event_loop()?;
        self.hide()
    }

    fn global<'a, G: Global<'a, Self>>(&'a self) -> G {
        G::get(self)
    }
}

impl Source {
    fn snapshot(&self, entry: &str) -> Result<Snapshot, String> {
        let mut snapshot = Snapshot::new();
        if let Self::Checkout(root) = self {
            let collect = || -> io::Result<Snapshot> {
                let shared = Path::new("ui");
                if let Some(dir) = Path::new(entry).parent().filter(|dir| *dir != shared) {
                    collect_sources(&root.join(dir), &mut snapshot)?;
                    for file in ["theme.slint", "widgets.slint", "model.slint"] {
                        record_file(root.join(shared).join(file), &mut snapshot)?;
                    }
                } else {
                    collect_sources(&root.join(shared), &mut snapshot)?;
                }
                record_file(root.join(ICON), &mut snapshot)?;
                Ok(snapshot)
            };
            return collect().map_err(|error| format!("无法扫描 Slint 源码：{error}"));
        }
        Ok(snapshot)
    }
}

fn checkout_root(entry: &str) -> Option<PathBuf> {
    let root = PathBuf::from(option_env!("JCH_LIVE_ROOT")?);
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let canonical_root = root.canonicalize().ok()?;
    // 安装包或复制到仓库外的调试程序不能依赖构建机器上的源码。
    (["target", ".tmp"]
        .iter()
        .any(|output| exe.starts_with(canonical_root.join(output)))
        && root.join(entry).is_file())
    .then_some(root)
}

fn collect_sources(dir: &Path, snapshot: &mut Snapshot) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_sources(&path, snapshot)?;
        } else if path.extension().is_some_and(|ext| ext == "slint") {
            record_file(path, snapshot)?;
        }
    }
    Ok(())
}

fn record_file(path: PathBuf, snapshot: &mut Snapshot) -> io::Result<()> {
    match fs::metadata(&path) {
        Ok(meta) => {
            snapshot.insert(path, (meta.modified()?, meta.len()));
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn cache_definition(
    file: &'static str,
    source: &Source,
    snapshot: &Snapshot,
    result: Rc<CompilationResult>,
) {
    COMPILED.with(|cache| {
        cache.borrow_mut().insert(
            file,
            Compiled {
                source: source.clone(),
                snapshot: snapshot.clone(),
                result,
            },
        );
    });
}

fn component(compiled: &CompilationResult, name: &str) -> Result<ComponentDefinition, String> {
    compiled
        .component(name)
        .ok_or_else(|| format!("Slint 入口未导出 {name}"))
}

fn compile(source: &Source, entry: &str) -> Result<CompilationResult, String> {
    let mut compiler = Compiler::default();
    compiler.set_style("fluent".into());
    compiler.set_edition((1, 19));
    let result = match source {
        Source::Checkout(root) => {
            // 读取资源字节而不是走文件名图像缓存，图标改动也能立即生效。
            compiler.set_resource_loader(
                |path| {
                    Box::pin(async move {
                        let path = path
                            .into_native_path()
                            .ok_or_else(|| io::Error::other("Slint 开发模式仅支持本地资源"))?;
                        fs::read(path)
                    })
                },
                InternalToken,
            );
            spin_on::spin_on(compiler.build_from_path(root.join(entry)))
        }
        Source::Embedded => {
            // 虚拟路径让相对导入保持原来的目录结构，同时不会命中磁盘上的同名项目。
            compiler.set_file_loader(|path| {
                let source = path
                    .to_str()
                    .and_then(|path| path.strip_prefix(EMBEDDED_BASE))
                    .and_then(crate::embedded_source);
                Box::pin(async move { Some(source.map(str::to_owned).ok_or_else(missing_asset)) })
            });
            compiler.set_resource_loader(
                |path| {
                    Box::pin(async move {
                        if path.to_url().is_some_and(|url| {
                            url.as_str().strip_prefix(EMBEDDED_BASE) == Some(ICON)
                        }) {
                            Ok(include_bytes!("../../../resources/app-icon.png").to_vec())
                        } else {
                            Err(missing_asset())
                        }
                    })
                },
                InternalToken,
            );
            let code = crate::embedded_source(entry)
                .ok_or_else(|| format!("缺少内嵌 Slint 入口 {entry}"))?;
            spin_on::spin_on(
                compiler
                    .build_from_source(code.to_owned(), format!("{EMBEDDED_BASE}{entry}").into()),
            )
        }
    };
    if result.has_errors() {
        let diagnostic = result
            .diagnostics()
            .map(|item| item.to_string())
            .collect::<Vec<_>>();
        return Err(format!("Slint UI 编译失败：\n{}", diagnostic.join("\n")));
    }
    Ok(result)
}

fn missing_asset() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "缺少内嵌 Slint 资源")
}

fn read_property(instance: &ComponentInstance, global: &str, name: &str) -> Result<Value, String> {
    let result = if global.is_empty() {
        instance.get_property(name)
    } else {
        instance.get_global_property(global, name)
    };
    result.map_err(|error| format!("无法读取 Slint 属性 {global}/{name}：{error}"))
}

fn write_property(
    instance: &ComponentInstance,
    global: &str,
    name: &str,
    value: Value,
) -> Result<(), String> {
    let result = if global.is_empty() {
        instance.set_property(name, value)
    } else {
        instance.set_global_property(global, name, value)
    };
    result.map_err(|error| format!("无法设置 Slint 属性 {global}/{name}：{error}"))
}

fn bind_callback(
    instance: &ComponentInstance,
    global: &str,
    name: &str,
    callback: Callback,
) -> Result<(), String> {
    let invoke = move |args: &[Value]| callback(args);
    let result = if global.is_empty() {
        instance.set_callback(name, invoke)
    } else {
        instance.set_global_callback(global, name, invoke)
    };
    result.map_err(|error| format!("无法绑定 Slint 回调 {global}/{name}：{error}"))
}

fn call_member(
    instance: &ComponentInstance,
    global: &str,
    name: &str,
    args: &[Value],
) -> Result<Value, String> {
    let result = if global.is_empty() {
        instance.invoke(name, args)
    } else {
        instance.invoke_global(global, name, args)
    };
    result.map_err(|error| format!("无法调用 Slint 成员 {global}/{name}：{error}"))
}

#[track_caller]
fn checked<T>(result: Result<T, String>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{error}"),
    }
}
