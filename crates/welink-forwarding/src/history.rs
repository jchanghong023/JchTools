use crate::Message;
use std::{fmt::Write as _, path::PathBuf};

const NO_GROUP: &str = "当前账号找不到 redomp 群聊记录，请检查 WeLink 登录账号";
const QUERY_FAILED: &str = "读取 WeLink 历史库失败，请检查设置中的 DB Key 和 WeLink 客户端版本";
const INVALID_IDS: &str = "待发记录号无效";

pub(super) use native::Database as NativeDatabase;

pub(super) struct History<D = NativeDatabase> {
    pub(super) account: PathBuf,
    pub(super) group: String,
    pub(super) group_name: String,
    db: D,
}

pub(super) trait ReadRows {
    fn rows<const N: usize>(&self, operation: &str, sql: &str) -> Result<Vec<[String; N]>, String>;
}

impl History {
    pub(super) fn open(key: &str) -> Result<Self, String> {
        native::open(key)
    }
}

pub(super) fn client_pid() -> Result<Option<u32>, String> {
    native::client_pid()
}

impl<D: ReadRows> History<D> {
    pub(super) fn select(db: D, account: PathBuf) -> Result<Self, String> {
        // 与原转发一致：按最新的匹配名称记录选群，不以最新一次改名筛掉旧匹配。
        let groups = db.rows::<2>(
            "select_group",
            "SELECT GROUPID,GROUPNAME FROM RecordTab GROUP BY GROUPID,GROUPNAME ORDER BY max(RECORD_ID) DESC",
        )?;
        let [group, group_name] = groups
            .into_iter()
            .find(|[id, name]| {
                !id.is_empty()
                    && id.bytes().all(|byte| byte.is_ascii_digit())
                    && is_forwarding_group_name(name)
            })
            .ok_or(NO_GROUP)?;
        Ok(Self {
            account,
            group,
            group_name,
            db,
        })
    }

    pub(super) fn tail(&self) -> Result<u64, String> {
        let sql = format!(
            "SELECT max(RECORD_ID) FROM RecordTab WHERE GROUPID='{}'",
            self.group
        );
        let [[id]]: [[String; 1]; 1] = self
            .db
            .rows::<1>("history_tail", &sql)?
            .try_into()
            .map_err(|_| QUERY_FAILED)?;
        if id.is_empty() {
            Ok(0)
        } else {
            record_id(&id)
        }
    }

    pub(super) fn after(&self, cursor: u64) -> Result<Vec<u64>, String> {
        let sql = format!(
            "SELECT RECORD_ID FROM RecordTab WHERE GROUPID='{}' AND RECORD_ID > {cursor} ORDER BY RECORD_ID",
            self.group,
        );
        self.db
            .rows::<1>("scan_new_records", &sql)?
            .into_iter()
            .map(|[id]| record_id(&id))
            .collect()
    }

    pub(super) fn messages(&self, ids: &[u64]) -> Result<Vec<Message>, String> {
        let [first, rest @ ..] = ids else {
            return Err(INVALID_IDS.into());
        };
        if ids.contains(&0) {
            return Err(INVALID_IDS.into());
        }
        let mut sql = format!(
            "SELECT RECORD_ID,UTCSTAMP,SHOWTEXT,CONTENT,FILELIST FROM RecordTab WHERE GROUPID='{}' AND RECORD_ID IN ({first}",
            self.group,
        );
        for id in rest {
            write!(sql, ",{id}").map_err(|_| INVALID_IDS)?;
        }
        sql.push_str(") ORDER BY RECORD_ID");
        let rows = self.db.rows::<5>("project_pending_records", &sql)?;
        if rows.len() != ids.len() {
            return Err("待发记录缺失，已保留待发编号".into());
        }
        rows.into_iter()
            .map(|[id, time, mut text, content, files]| {
                let time = time.trim();
                let time = if time.is_empty() {
                    0
                } else {
                    time.parse().map_err(|_| QUERY_FAILED)?
                };
                if text.is_empty() {
                    if let Some((_, cdata)) = content.split_once("<![CDATA[") {
                        if let Some((fallback, _)) = cdata.split_once("]]>") {
                            text.push_str(fallback);
                        }
                    }
                }
                Ok(Message {
                    id: record_id(&id)?,
                    time,
                    text,
                    files,
                })
            })
            .collect()
    }
}

fn is_forwarding_group_name(name: &str) -> bool {
    name.chars()
        .filter(|&c| !c.is_whitespace() && !matches!(c, '-' | '_' | '\u{feff}'))
        .map(|c| c.to_ascii_lowercase())
        .eq("redomp".chars())
}

fn record_id(value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|&id| id > 0)
        .ok_or_else(|| QUERY_FAILED.into())
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
mod native {
    use super::{History, ReadRows};

    const UNSUPPORTED: &str = "WeLink 黄区转发仅支持 Windows 11 x64";

    pub(crate) struct Database;

    impl ReadRows for Database {
        fn rows<const N: usize>(&self, _: &str, _: &str) -> Result<Vec<[String; N]>, String> {
            Err(UNSUPPORTED.into())
        }
    }

    pub(super) fn open(_: &str) -> Result<History, String> {
        Err(UNSUPPORTED.into())
    }

    pub(super) fn client_pid() -> Result<Option<u32>, String> {
        Err(UNSUPPORTED.into())
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod native {
    use super::{History, ReadRows, QUERY_FAILED};
    use jchtools_foundation::logging::elapsed_ms;
    use std::{
        ffi::{c_char, c_int, c_void, CStr, CString, OsString},
        fs,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::MetadataExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::{Component, Path, PathBuf, Prefix},
        ptr::{null, null_mut, NonNull},
        sync::atomic::{AtomicU64, Ordering},
        time::{Instant, SystemTime},
    };
    use windows_sys::{
        core::GUID,
        Win32::{
            Foundation::{
                FreeLibrary, GetLastError, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, HMODULE,
                INVALID_HANDLE_VALUE,
            },
            Storage::FileSystem::{GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT},
            System::{
                Com::CoTaskMemFree,
                Diagnostics::ToolHelp::{
                    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                    TH32CS_SNAPPROCESS,
                },
                LibraryLoader::{
                    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                },
                WindowsProgramming::GetUserNameW,
            },
            UI::Shell::{
                FOLDERID_LocalAppData, FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86,
                FOLDERID_RoamingAppData, SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY,
            },
        },
    };

    #[link(name = "kernel32")]
    extern "system" {
        fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
    }

    const CLIENT_QUERY_FAILED: &str = "无法确认当前会话的 WeLink 客户端，请检查 Windows 会话后重试";
    pub(super) const SDK_FAILED: &str =
        "无法加载 WeLink x64 数据库组件，请检查 WeLink 安装及其依赖";
    pub(super) const NO_HISTORY: &str =
        "找不到 WeLink 历史库，请先登录当前 Windows 用户的 WeLink 客户端";
    const SQLITE_OPEN_READONLY: c_int = 1;
    const BUSY_TIMEOUT_MS: c_int = 1000;
    static HISTORY_REQUEST: AtomicU64 = AtomicU64::new(1);

    type Db = *mut c_void;
    type Callback =
        unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;
    type Open = unsafe extern "C" fn(*const c_char, *mut Db, c_int, *const c_char) -> c_int;
    type Key = unsafe extern "C" fn(Db, *const c_void, c_int) -> c_int;
    type BusyTimeout = unsafe extern "C" fn(Db, c_int) -> c_int;
    type Close = unsafe extern "C" fn(Db) -> c_int;
    type Exec = unsafe extern "C" fn(
        Db,
        *const c_char,
        Option<Callback>,
        *mut c_void,
        *mut *mut c_char,
    ) -> c_int;

    pub(crate) struct Library(HMODULE);

    impl Drop for Library {
        fn drop(&mut self) {
            // SAFETY: 模块句柄只由此对象拥有，连接已先关闭。
            unsafe { FreeLibrary(self.0) };
        }
    }

    struct Sqlite {
        open: Open,
        set_key: Key,
        timeout: BusyTimeout,
        close: Close,
        exec: Exec,
    }

    pub(crate) struct Database<L = Library> {
        handle: NonNull<c_void>,
        close: Close,
        exec: Exec,
        _library: L,
    }

    impl<L> Drop for Database<L> {
        fn drop(&mut self) {
            // SAFETY: 连接只由该对象持有，无未结束的语句或回调；库仍然加载。
            let code = unsafe { (self.close)(self.handle.as_ptr()) };
            if code != 0 {
                native_failure("sqlite3_close", code);
            }
        }
    }

    pub(super) fn open(key: &str) -> Result<History, String> {
        open_with(key, history_root, user_name, driver_path, Database::open)
    }

    fn open_with<D: ReadRows>(
        key: &str,
        history_root: impl FnOnce() -> Option<PathBuf>,
        user_name: impl FnOnce() -> Result<String, String>,
        driver_path: impl FnOnce() -> Option<PathBuf>,
        connect: impl FnOnce(&Path, &Path, &str) -> Result<D, String>,
    ) -> Result<History<D>, String> {
        interaction("open_history", || {
            if key.trim().is_empty() {
                return Err("未配置 WeLink DB Key，请前往设置".into());
            }
            let root = history_root().ok_or(NO_HISTORY)?;
            let files = child_files(&root, "history.db");
            let username = user_name()?;
            let file = newest(files.iter().filter(|(file, _)| {
                file.parent()
                    .and_then(Path::file_name)
                    .is_some_and(|name| name.to_string_lossy().to_lowercase() == username)
            }))
            .or_else(|| newest(files.iter()))
            .ok_or(NO_HISTORY)?;
            let account = file.parent().ok_or(NO_HISTORY)?.to_path_buf();
            let dll =
                driver_path().ok_or("未找到已安装的 WeLink 数据库组件，请检查 WeLink 安装")?;
            History::select(connect(file, &dll, key)?, account)
        })
    }

    pub(super) fn history_root() -> Option<PathBuf> {
        Some(
            local_folder(&FOLDERID_RoamingAppData)?
                .join("WeLink_Desktop")
                .join("appdata")
                .join("IM"),
        )
    }

    pub(super) fn driver_path() -> Option<PathBuf> {
        driver_in(local_folder)
    }

    fn driver_in(mut folder_path: impl FnMut(&GUID) -> Option<PathBuf>) -> Option<PathBuf> {
        [
            (&FOLDERID_ProgramFilesX86, None),
            (&FOLDERID_ProgramFiles, None),
            (&FOLDERID_LocalAppData, Some("Programs")),
        ]
        .into_iter()
        .find_map(|(folder, subdir)| {
            let mut base = folder_path(folder)?;
            if let Some(subdir) = subdir {
                base.push(subdir);
            }
            let root = base.join("WeLink_Desktop");
            if !plain_directory(&root) {
                return None;
            }
            let direct = candidate(root.join("wxsqlite.dll"));
            let files = files_in_children(&root, "wxsqlite.dll");
            newest(direct.iter().chain(files.iter())).cloned()
        })
    }

    pub(super) fn local_folder(folder: &GUID) -> Option<PathBuf> {
        let mut raw = null_mut();
        // SAFETY: 固定的系统已知目录标识和可写的输出槽；不验证或创建重定向目录。
        let status = unsafe {
            SHGetKnownFolderPath(folder, KF_FLAG_DONT_VERIFY as u32, null_mut(), &raw mut raw)
        };
        let result = if status < 0 || raw.is_null() {
            native_failure("SHGetKnownFolderPath", status);
            None
        } else {
            let mut len = 0;
            // SAFETY: 已知目录 API 成功时返回仍由调用方拥有的字符串，逐个读取至 NUL。
            while unsafe { *raw.wrapping_add(len) } != 0 {
                len += 1;
            }
            // SAFETY: 前面的扫描确认了 NUL 前的有效 UTF-16 单元数。
            let wide = unsafe { std::slice::from_raw_parts(raw, len) };
            let path = PathBuf::from(OsString::from_wide(wide));
            local_fixed_path(&path).then_some(path)
        };
        // SAFETY: API 的输出由调用方以 CoTaskMemFree 释放（空指针也可传入）。
        unsafe { CoTaskMemFree(raw.cast()) };
        result
    }

    pub(super) fn local_fixed_path(path: &Path) -> bool {
        const DRIVE_FIXED: u32 = 3;
        let mut parts = path.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return false;
        };
        let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
            return false;
        };
        if parts.next() != Some(Component::RootDir)
            || !parts.all(|part| matches!(part, Component::Normal(_)))
        {
            return false;
        }
        let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
        // SAFETY: root 包含完整且 NUL 结尾的本地卷根；不访问重定向的网络卷。
        (unsafe { GetDriveTypeW(root.as_ptr()) }) == DRIVE_FIXED
    }

    pub(super) fn user_name() -> Result<String, String> {
        const USER_QUERY_FAILED: &str = "无法确认当前 Windows 用户，请检查登录后重试";
        let mut name = [0u16; 257]; // UNLEN + NUL
        let mut size = u32::try_from(name.len()).map_err(|_| USER_QUERY_FAILED)?;
        // SAFETY: name 为 size 个 UTF-16 单元的可写缓冲区。
        if unsafe { GetUserNameW(name.as_mut_ptr(), &raw mut size) } == 0 {
            // SAFETY: 读取紧接失败的 Win32 调用的线程错误码。
            native_failure("GetUserNameW", unsafe { GetLastError() });
            return Err(USER_QUERY_FAILED.into());
        }
        Ok(String::from_utf16_lossy(&name[..size as usize - 1]).to_lowercase())
    }

    pub(super) fn plain_directory(path: &Path) -> bool {
        // 先检查父目录，避免探测数据时跟随联接、符号链接或安装目录的重定向。
        path.parent().is_none_or(plain_directory)
            && fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !reparse(&meta))
    }

    pub(super) fn reparse(meta: &fs::Metadata) -> bool {
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    pub(super) fn candidate(file: PathBuf) -> Option<(PathBuf, SystemTime)> {
        let meta = fs::symlink_metadata(&file).ok()?;
        if !meta.is_file() || reparse(&meta) {
            return None;
        }
        Some((file, meta.modified().ok()?))
    }

    pub(super) fn child_files(root: &Path, filename: &str) -> Vec<(PathBuf, SystemTime)> {
        if plain_directory(root) {
            files_in_children(root, filename)
        } else {
            Vec::new()
        }
    }

    pub(super) fn files_in_children(root: &Path, filename: &str) -> Vec<(PathBuf, SystemTime)> {
        fs::read_dir(root)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let meta = entry.metadata().ok()?;
                (meta.is_dir() && !reparse(&meta)).then(|| entry.path().join(filename))
            })
            .filter_map(candidate)
            .collect()
    }

    pub(super) fn newest<'a>(
        files: impl Iterator<Item = &'a (PathBuf, SystemTime)>,
    ) -> Option<&'a PathBuf> {
        // 保留同一时间戳时原有的目录枚举顺序（正向 max_by_key 会选最后一个）。
        files
            .reduce(|first, next| if next.1 > first.1 { next } else { first })
            .map(|(path, _)| path)
    }

    impl Database {
        pub(super) fn open(file: &Path, dll: &Path, key: &str) -> Result<Self, String> {
            let file = CString::new(file.to_str().ok_or(NO_HISTORY)?).map_err(|_| NO_HISTORY)?;
            Self::open_path(&file, dll, key)
        }

        fn open_path(file: &CStr, dll: &Path, key: &str) -> Result<Self, String> {
            let dll: Vec<_> = dll.as_os_str().encode_wide().chain(Some(0)).collect();
            let key_len = c_int::try_from(key.len()).map_err(|_| "WeLink DB Key 长度无效")?;
            // SAFETY: DLL 路径已验证；依赖只从 DLL 目录和 System32 加载。
            let search = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32;
            let lib = unsafe { LoadLibraryExW(dll.as_ptr(), null_mut(), search) };
            if lib.is_null() {
                // SAFETY: 读取紧接失败的 Win32 调用的线程错误码。
                native_failure("LoadLibraryExW", unsafe { GetLastError() });
                return Err(SDK_FAILED.into());
            }
            let library = Library(lib);
            macro_rules! symbol {
                ($name:literal, $signature:ty) => {{
                    // SAFETY: 已加载的库；公开的 SQLite C ABI 导出名为 NUL 结尾。
                    let procedure = unsafe { GetProcAddress(library.0, concat!($name, "\0").as_ptr().cast()) };
                    let Some(procedure) = procedure else {
                        // SAFETY: 读取紧接失败的 Win32 调用的线程错误码。
                        native_failure($name, unsafe { GetLastError() });
                        return Err(SDK_FAILED.into());
                    };
                    // SAFETY: 此导出对应指定的 SQLite C 函数签名；库在连接期间保持加载。
                    unsafe {
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, $signature>(
                            procedure,
                        )
                    }
                }};
            }
            let sqlite = Sqlite {
                open: symbol!("sqlite3_open_v2", Open),
                set_key: symbol!("sqlite3_key", Key),
                timeout: symbol!("sqlite3_busy_timeout", BusyTimeout),
                close: symbol!("sqlite3_close", Close),
                exec: symbol!("sqlite3_exec", Exec),
            };
            Self::connect(file, key, key_len, sqlite, library)
        }
    }

    impl<L> Database<L> {
        fn connect(
            file: &CStr,
            key: &str,
            key_len: c_int,
            Sqlite {
                open,
                set_key,
                timeout,
                close,
                exec,
            }: Sqlite,
            library: L,
        ) -> Result<Self, String> {
            let mut handle = null_mut();
            let flags = SQLITE_OPEN_READONLY;
            // SAFETY: 路径为 UTF-8 NUL 结尾；连接输出槽可写；只请求 SQLite 的只读访问。
            let code = unsafe { open(file.as_ptr(), &raw mut handle, flags, null()) };
            let db = NonNull::new(handle).map(|handle| Self {
                handle,
                close,
                exec,
                _library: library,
            });
            if code != 0 || db.is_none() {
                native_failure("sqlite3_open_v2", code);
                return Err("无法只读打开 WeLink 历史库，请检查客户端和目录权限".into());
            }
            let db = db.ok_or("WeLink 数据库未返回可用的只读连接")?;
            // SAFETY: key 的指针和长度只借给制造商 SDK；连接和借用在同步调用期间均有效。
            let code = unsafe { set_key(db.handle.as_ptr(), key.as_ptr().cast(), key_len) };
            if code != 0 {
                native_failure("sqlite3_key", code);
                return Err("无法应用 WeLink DB Key，请在设置中检查并重新保存密钥".into());
            }
            // SAFETY: 连接有效；超时使用 SQLite C ABI 规定的毫秒数。
            let code = unsafe { timeout(db.handle.as_ptr(), BUSY_TIMEOUT_MS) };
            if code != 0 {
                native_failure("sqlite3_busy_timeout", code);
                return Err(QUERY_FAILED.into());
            }
            Ok(db)
        }
    }

    impl<L> ReadRows for Database<L> {
        fn rows<const N: usize>(
            &self,
            operation: &str,
            sql: &str,
        ) -> Result<Vec<[String; N]>, String> {
            interaction(operation, || {
                let sql = CString::new(sql).map_err(|_| QUERY_FAILED)?;
                let mut rows: Vec<[String; N]> = Vec::new();
                // SAFETY: sqlite3_exec 同步调用回调；上下文与连接在调用期间有效，不请求原始错误正文。
                let code = unsafe {
                    (self.exec)(
                        self.handle.as_ptr(),
                        sql.as_ptr(),
                        Some(collect::<N>),
                        (&raw mut rows).cast(),
                        null_mut(),
                    )
                };
                if code != 0 {
                    native_failure("sqlite3_exec", code);
                    return Err(QUERY_FAILED.into());
                }
                Ok(rows)
            })
        }
    }

    unsafe extern "C" fn collect<const N: usize>(
        ctx: *mut c_void,
        n: c_int,
        values: *mut *mut c_char,
        _: *mut *mut c_char,
    ) -> c_int {
        if usize::try_from(n) != Ok(N) {
            return 1;
        }
        // SAFETY: SQLite 保证 N 个列指针在回调期间有效。
        let values = unsafe { std::slice::from_raw_parts(values, N) };
        // SAFETY: Database::rows 将有效且独占的行集合借给同步回调。
        let rows = unsafe { &mut *ctx.cast::<Vec<[String; N]>>() };
        rows.push(std::array::from_fn(|index| {
            let value = values[index];
            if value.is_null() {
                String::new()
            } else {
                // SAFETY: 非空 SQLite 回调列均为 NUL 结尾的临时 UTF-8 字符串，在回调内复制。
                unsafe { CStr::from_ptr(value) }
                    .to_string_lossy()
                    .into_owned()
            }
        }));
        0
    }

    pub(super) fn client_pid() -> Result<Option<u32>, String> {
        locate_client(|| {
            let session = process_session(std::process::id())
                .map_err(|code| client_error("ProcessIdToSessionId", code))?;
            // SAFETY: 仅枚举进程；不打开、启动或修改 WeLink 进程。
            let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            if snapshot == INVALID_HANDLE_VALUE {
                // SAFETY: 读取紧接失败的 Win32 调用的线程错误码。
                return Err(client_error("CreateToolhelp32Snapshot", unsafe {
                    GetLastError()
                }));
            }
            // SAFETY: 成功返回实际拥有的快照句柄，交给 OwnedHandle 关闭。
            let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
            let mut first = true;
            find_client_pid(
                session,
                |entry| {
                    let next = if std::mem::take(&mut first) {
                        Process32FirstW
                    } else {
                        Process32NextW
                    };
                    // SAFETY: 快照有效，entry 是正确初始化大小的可写结构。
                    let found = unsafe { next(snapshot.as_raw_handle(), entry) };
                    if found != 0 {
                        Ok(true)
                    } else {
                        // SAFETY: 紧接终止枚举的 Win32 调用读取线程错误码。
                        let code = unsafe { GetLastError() };
                        if code == ERROR_NO_MORE_FILES {
                            Ok(false)
                        } else {
                            Err(code)
                        }
                    }
                },
                process_session,
            )
        })
    }

    fn locate_client(
        find: impl FnOnce() -> Result<Option<u32>, String>,
    ) -> Result<Option<u32>, String> {
        interaction("locate_client", || {
            let pid = find()?;
            if let Some(pid) = pid {
                tracing::info!(peer_pid = pid, "welink_client_found");
            } else {
                tracing::info!("welink_client_not_found");
            }
            Ok(pid)
        })
    }

    fn process_session(pid: u32) -> Result<u32, u32> {
        let mut session = 0;
        // SAFETY: 会话 ID 输出槽有效；仅查询当前进程或快照中返回的进程。
        if unsafe { ProcessIdToSessionId(pid, &raw mut session) } == 0 {
            // SAFETY: 读取紧接失败的 Win32 调用的线程错误码。
            return Err(unsafe { GetLastError() });
        }
        Ok(session)
    }

    fn find_client_pid(
        session: u32,
        mut step: impl FnMut(&mut PROCESSENTRY32W) -> Result<bool, u32>,
        mut session_for: impl FnMut(u32) -> Result<u32, u32>,
    ) -> Result<Option<u32>, String> {
        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(std::mem::size_of::<PROCESSENTRY32W>())
                .map_err(|_| CLIENT_QUERY_FAILED)?,
            ..PROCESSENTRY32W::default()
        };
        let mut unknown_session = None;
        while step(&mut entry)
            .map_err(|code| client_error("Process32FirstW/Process32NextW", code))?
        {
            let end = entry
                .szExeFile
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = &entry.szExeFile[..end];
            const EXE: &[u8] = b"welinkpc.exe";
            if name.len() == EXE.len()
                && name.iter().zip(EXE).all(|(&c, &ascii)| {
                    c == u16::from(ascii) || c == u16::from(ascii.to_ascii_uppercase())
                })
            {
                match session_for(entry.th32ProcessID) {
                    Ok(candidate) if candidate == session => return Ok(Some(entry.th32ProcessID)),
                    Err(code) if code != ERROR_INVALID_PARAMETER => unknown_session = Some(code),
                    _ => {}
                }
            }
        }
        if let Some(code) = unknown_session {
            return Err(client_error("ProcessIdToSessionId", code));
        }
        Ok(None)
    }

    fn client_error(api: &str, code: u32) -> String {
        native_failure(api, code);
        CLIENT_QUERY_FAILED.into()
    }

    fn interaction<T>(
        operation: &str,
        call: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let request_id = HISTORY_REQUEST.fetch_add(1, Ordering::Relaxed);
        let span = tracing::info_span!("welink_history_call", request_id, operation);
        let _entered = span.enter();
        let start = Instant::now();
        tracing::info!(
            request_id,
            operation,
            attempt = 1,
            peer = "WeLink",
            "welink_history_requested"
        );
        let result = call();
        let elapsed_ms = elapsed_ms(start);
        match &result {
            Ok(_) => tracing::info!(request_id, operation, elapsed_ms, "welink_history_returned"),
            Err(error) => tracing::warn!(
                request_id,
                operation,
                elapsed_ms,
                reason = error.as_str(),
                "welink_history_failed"
            ),
        }
        result
    }

    fn native_failure(api: &str, code: impl std::fmt::Display) {
        tracing::warn!(api, code = %code, "welink_native_call_failed");
    }

    #[cfg(test)]
    mod tests;
}

#[cfg(test)]
mod tests;
