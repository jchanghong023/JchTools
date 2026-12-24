#![allow(clippy::expect_used)]

use super::{Access, Attributes, FileSystem, availability, open, open_with, validate_path, windows};
use std::{
    cell::Cell,
    fs::{self, OpenOptions},
    io::{self, Read},
    os::windows::fs::OpenOptionsExt,
};
use windows_sys::Win32::{
    Foundation::ERROR_SHARING_VIOLATION,
    Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE},
};

#[test]
fn validates_windows_paths_without_resolving_them() {
    for path in [r"C:\数据\相片 1.jpg", r"d:/projects/version.txt", r"\\?\F:\data\lpt10.txt"] {
        assert!(validate_path(path).is_ok(), "{path}");
    }
    for path in [
        "", "x", "é:\\a", "C:a", r"C:\", r"C:\a\", r"C:\a\\b", r"C:\a\..\b",
        r"C:\a\.\b", r"C:\a\.. \b", r"C:\a\file.", r"C:\a\file ", r"C:\a\File.txt:stream",
        r"C:\NUL.txt", r"C:\CoM¹.txt", r"C:\LPT9\a.txt", r"C:\conout$", r"C:\AUX .txt",
        r"C:\file|name", "C:\\file\0name", r"\\server\share\report", r"\\.\C:\file",
        r"\\?\UNC\server\share\report", r"\\?\GLOBALROOT\Device\HarddiskVolume1\file",
        r"\\?\Volume{10eaec6a-9e05-4ffa-b0a6-68337c80ee48}\file",
    ] {
        assert!(validate_path(path).is_err(), "{path}");
        assert_eq!(open(path, false).expect_err(path).kind(), io::ErrorKind::InvalidInput, "{path}");
    }
}

#[test]
fn never_accepts_redirectors_or_dos_aliases_as_root_devices() {
    for name in [r"\Device\HarddiskVolume15", r"\Device\Floppy0", r"\Device\CdRom3"] {
        assert!(windows::is_local_volume(&name.encode_utf16().collect::<Vec<_>>()), "{name}");
    }
    for name in [
        r"\Device\Mup\server\share", r"\Device\LanmanRedirector\;Z:\server\share",
        r"\Device\WebDavRedirector\server\share", r"\??\C:\other-dir", r"\Device\HarddiskVolume",
        r"\Device\HarddiskVolume15\redirect", r"\Device\NamedPipe", r"\Device\HarddiskVolumeShadowCopy3",
        r"\Device\Null",
    ] {
        assert!(!windows::is_local_volume(&name.encode_utf16().collect::<Vec<_>>()), "{name}");
    }
}

#[test]
fn missing_files_and_parents_can_appear_disappear_and_recover_without_source_edits() {
    let dir = tempfile::tempdir().expect("创建隔离文件夹");
    let folder = dir.path().join("输入");
    let file = folder.join("报告 1.txt");
    let path = file.to_str().expect("UTF-8 路径");
    assert_eq!(availability(path), Ok(false));
    fs::create_dir(&folder).expect("创建父目录");
    assert_eq!(availability(path), Ok(false));
    assert!(availability(folder.to_str().expect("UTF-8 路径")).is_err(), "目录不能发布");
    fs::write(&file, b"first").expect("生成文件");
    assert_eq!(availability(path), Ok(true));
    assert_eq!(read_all(path), b"first");
    fs::remove_file(&file).expect("外部删除文件");
    assert_eq!(availability(path), Ok(false));
    assert_eq!(open(path, false).expect_err("文件缺失").kind(), io::ErrorKind::NotFound);
    fs::write(&file, b"second").expect("再次生成文件");
    assert_eq!(read_all(path), b"second");
    assert_eq!(fs::read(&file).expect("核对文件"), b"second");
}

#[test]
fn download_handle_rejects_writers_but_allows_other_readers_and_path_replacement() {
    let dir = tempfile::tempdir().expect("创建隔离文件夹");
    let file = dir.path().join("publish.txt");
    fs::write(&file, b"old").expect("生成旧文件");
    let path = file.to_str().expect("UTF-8 路径");
    let writer = OpenOptions::new()
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&file)
        .expect("模拟同时写入者");
    assert_eq!(
        open(path, false).expect_err("已有写入时不能稳定读取").raw_os_error(),
        Some(ERROR_SHARING_VIOLATION.cast_signed()),
    );
    let mut metadata = open(path, true).expect("更新时间只打开元数据");
    assert_eq!(metadata.metadata().expect("查询文件属性").len(), 3);
    assert!(metadata.read(&mut [0]).is_err(), "元数据句柄没有正文读取权限");
    drop(metadata);
    drop(writer);

    let mut first = open(path, false).expect("打开原文件");
    assert_eq!(read_all(path), b"old");
    let error = OpenOptions::new().write(true).open(&file).expect_err("拒绝原位并发写入");
    assert_eq!(error.raw_os_error(), Some(ERROR_SHARING_VIOLATION.cast_signed()));
    let retired = dir.path().join("retired.txt");
    fs::rename(&file, &retired).expect("已有读取不阻止旧文件改名");
    fs::write(&file, b"new").expect("同路径发布新版本");
    assert_eq!(read_all(path), b"new");
    let mut body = Vec::new();
    first.read_to_end(&mut body).expect("活动请求读取原句柄");
    assert_eq!(body, b"old");
    assert_eq!(fs::read(retired).expect("旧内容未被修改"), b"old");
    assert_eq!(fs::read(file).expect("新内容未被修改"), b"new");
}

fn read_all(path: &str) -> Vec<u8> {
    let mut body = Vec::new();
    open(path, false).expect("打开普通文件").read_to_end(&mut body).expect("读取文件");
    body
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    Root,
    Original,
    Replacement,
    Published,
    Outside,
}

struct SwappingFs {
    current: Cell<Entry>,
    leaf_opened: Cell<bool>,
    reparse_parent: bool,
    reparse_leaf: bool,
    foreign_volume: bool,
}

impl Default for SwappingFs {
    fn default() -> Self {
        Self {
            current: Cell::new(Entry::Original),
            leaf_opened: Cell::new(false),
            reparse_parent: false,
            reparse_leaf: false,
            foreign_volume: false,
        }
    }
}

impl FileSystem for SwappingFs {
    type Handle = Entry;

    fn root(&self, drive: u8) -> io::Result<Entry> {
        assert_eq!(drive, b'C');
        Ok(Entry::Root)
    }

    fn child(&self, parent: &Entry, name: &str, access: Access) -> io::Result<Entry> {
        if *parent == Entry::Root && name == "folder" {
            assert_eq!(access, Access::Directory);
            return Ok(self.current.get());
        }
        self.leaf_opened.set(true);
        assert_eq!(name, "public.txt");
        assert_eq!(access, Access::Read);
        Ok(if *parent == Entry::Original { Entry::Published } else { Entry::Outside })
    }

    fn attributes(&self, handle: &Entry) -> io::Result<Attributes> {
        let directory = matches!(handle, Entry::Root | Entry::Original | Entry::Replacement);
        if *handle == Entry::Original {
            // 模拟三方将同名路径替换为另一个目录；原句柄仍指向此前打开的对象。
            self.current.set(Entry::Replacement);
        }
        Ok(Attributes {
            volume: if *handle == Entry::Published && self.foreign_volume { 2 } else { 1 },
            directory,
            regular_disk_entry: !(*handle == Entry::Original && self.reparse_parent
                || *handle == Entry::Published && self.reparse_leaf),
        })
    }
}

#[test]
fn changing_a_path_after_directory_verification_cannot_redirect_the_open() {
    let fs = SwappingFs::default();
    assert_eq!(open_with(&fs, r"C:\folder\public.txt", false).expect("沿原目录句柄读取"), Entry::Published);
    assert_eq!(fs.current.get(), Entry::Replacement, "已验证后名称确实指向另一个目录");
}

#[test]
fn reparse_parent_stops_before_descent_and_reparse_or_foreign_leaf_is_rejected() {
    let reparse_parent = SwappingFs { reparse_parent: true, ..SwappingFs::default() };
    let reparse_leaf = SwappingFs { reparse_leaf: true, ..SwappingFs::default() };
    let foreign_volume = SwappingFs { foreign_volume: true, ..SwappingFs::default() };
    let path = r"C:\folder\public.txt";
    assert_eq!(open_with(&reparse_parent, path, false).expect_err("目录重解析点").kind(), io::ErrorKind::InvalidInput);
    assert!(!reparse_parent.leaf_opened.get(), "不能尝试打开重解析目录内的文件");
    for fs in [reparse_leaf, foreign_volume] {
        assert_eq!(open_with(&fs, path, false).expect_err("最终句柄未通过安全校验").kind(), io::ErrorKind::InvalidInput);
        assert!(fs.leaf_opened.get(), "测试须实际验证最终句柄");
    }
}
