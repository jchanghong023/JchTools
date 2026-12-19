#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use std::cell::Cell;

fn counter_value(status: u32, number: f64) -> PDH_FMT_COUNTERVALUE {
    let mut value = PDH_FMT_COUNTERVALUE::default();
    value.CStatus = status;
    value.Anonymous.doubleValue = number;
    value
}

#[test]
fn numeric_accepts_only_valid_finite_non_negative_doubles() {
    assert_eq!(
        numeric(counter_value(PDH_CSTATUS_VALID_DATA, 0.0)),
        Some(0.0)
    );
    assert_eq!(
        numeric(counter_value(PDH_CSTATUS_NEW_DATA, 12.5)),
        Some(12.5)
    );
    assert_eq!(
        numeric(counter_value(u32::MAX, 12.5)),
        None,
        "无效状态无输出"
    );
    assert_eq!(numeric(counter_value(PDH_CSTATUS_VALID_DATA, -1.0)), None);
    assert_eq!(
        numeric(counter_value(PDH_CSTATUS_VALID_DATA, f64::NAN)),
        None
    );
    assert_eq!(
        numeric(counter_value(PDH_CSTATUS_VALID_DATA, f64::INFINITY)),
        None
    );
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

#[test]
fn disk_number_parses_digit_prefix_before_space_or_nul() {
    assert_eq!(disk_number(wide("0").as_ptr()), Some(0));
    assert_eq!(disk_number(wide("12 C:").as_ptr()), Some(12));
    assert_eq!(disk_number(wide("7").as_ptr()), Some(7));
    assert_eq!(disk_number(wide("").as_ptr()), None);
    assert_eq!(disk_number(wide(" 1").as_ptr()), None);
    assert_eq!(
        disk_number(wide("1a").as_ptr()),
        None,
        "数字后非空格/终止符"
    );
    assert_eq!(
        disk_number(wide("4294967296").as_ptr()),
        None,
        "溢出 u32 的盘号拒绝"
    );
    assert_eq!(disk_number(std::ptr::null()), None);
}

thread_local! {
    static COLLECTION: Cell<u32> = const { Cell::new(0) };
}

unsafe extern "system" fn open(_: *const u16, _: usize, query: *mut PDH_HQUERY) -> u32 {
    // SAFETY: Collector 提供可写的句柄输出；测试使用不解引用的句柄令牌。
    unsafe { query.write(ptr::without_provenance_mut(1)) };
    0
}

unsafe extern "system" fn fail_open(_: *const u16, _: usize, _: *mut PDH_HQUERY) -> u32 {
    1
}

unsafe extern "system" fn close(_: PDH_HQUERY) -> u32 {
    0
}

unsafe extern "system" fn add(
    _: PDH_HQUERY,
    path: *const u16,
    _: usize,
    counter: *mut PDH_HCOUNTER,
) -> u32 {
    let path: Vec<_> = (0..)
        .map(|offset| {
            // SAFETY: Collector 提供以 NUL 结尾的静态路径，读到 NUL 即停止。
            unsafe { *path.add(offset) }
        })
        .take_while(|&ch| ch != 0)
        .collect();
    let Some(index) = [
        r"\Processor Information(_Total)\% Processor Time",
        r"\PhysicalDisk(*)\% Idle Time",
        r"\PhysicalDisk(*)\Disk Read Bytes/sec",
        r"\PhysicalDisk(*)\Disk Write Bytes/sec",
    ]
    .iter()
    .position(|expected| path.iter().copied().eq(expected.encode_utf16()))
    else {
        return 1;
    };
    // SAFETY: Collector 提供可写的计数器句柄输出；令牌不会被解引用。
    unsafe { counter.write(ptr::without_provenance_mut(index + 1)) };
    0
}

unsafe extern "system" fn fail_add(
    _: PDH_HQUERY,
    _: *const u16,
    _: usize,
    _: *mut PDH_HCOUNTER,
) -> u32 {
    1
}

unsafe extern "system" fn collect(_: PDH_HQUERY) -> u32 {
    COLLECTION.with(|count| {
        let tick = count.get() + 1;
        count.set(tick);
        u32::from(tick == 3)
    })
}

unsafe extern "system" fn cpu(
    _: PDH_HCOUNTER,
    _: u32,
    _: *mut u32,
    value: *mut PDH_FMT_COUNTERVALUE,
) -> u32 {
    if COLLECTION.with(Cell::get) == 5 {
        return 1;
    }
    // SAFETY: Collector 提供对齐、可写的格式化计数器输出。
    unsafe { value.write(counter_value(PDH_CSTATUS_NEW_DATA, 106.0)) };
    0
}

// 模拟 PDH 两阶段读取，名称由静态 UTF-16 表提供，跨整个采样期间有效。
fn array<T: Copy>(bytes: *mut u32, count: *mut u32, buffer: *mut T, items: &[T]) -> u32 {
    let (Ok(size), Ok(len)) = (u32::try_from(std::mem::size_of_val(items)), u32::try_from(items.len())) else {
        return 1;
    };
    if buffer.is_null() {
        // SAFETY: Collector 提供有效的大小输出。
        unsafe { bytes.write(size) };
        return PDH_MORE_DATA;
    }
    // SAFETY: bytes 已由 Collector 初始化，存放实际可写入的字节容量。
    if unsafe { bytes.read() } < size {
        return PDH_MORE_DATA;
    }
    // SAFETY: Collector 提供按 T 对齐、容量足够且不与静态输入相交的缓冲区。
    unsafe { ptr::copy_nonoverlapping(items.as_ptr(), buffer, items.len()) };
    // SAFETY: Collector 提供有效的计数输出。
    unsafe { count.write(len) };
    0
}

unsafe extern "system" fn raw(
    counter: PDH_HCOUNTER,
    bytes: *mut u32,
    count: *mut u32,
    buffer: *mut PDH_RAW_COUNTER_ITEM_W,
) -> u32 {
    if counter.addr() == 2 {
        // SAFETY: Collector 提供有效的大小输出；模拟空的空闲计数器实例列表。
        unsafe { bytes.write(0) };
        return PDH_MORE_DATA;
    }
    let items = [
        windows_sys::w!("10 E:"),
        windows_sys::w!("_Total"),
        windows_sys::w!("2 C:"),
    ]
    .map(|name| PDH_RAW_COUNTER_ITEM_W {
        szName: name.cast_mut(),
        ..PDH_RAW_COUNTER_ITEM_W::default()
    });
    array(bytes, count, buffer, &items)
}

unsafe extern "system" fn formatted(
    counter: PDH_HCOUNTER,
    _: u32,
    bytes: *mut u32,
    count: *mut u32,
    buffer: *mut PDH_FMT_COUNTERVALUE_ITEM_W,
) -> u32 {
    if COLLECTION.with(Cell::get) == 5 {
        if buffer.is_null() {
            // SAFETY: Collector 提供有效的大小输出。
            unsafe { bytes.write(u32::try_from(std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>()).unwrap_or(0)) };
            return PDH_MORE_DATA;
        }
        // 模拟两次调用之间实例变化，读取阶段没有可用数据。
        return PDH_MORE_DATA;
    }
    let (first, second) = match counter.addr() {
        2 => (20.0, 109.5),
        3 => (2_621_440.0, f64::NAN),
        _ => (4_194_304.0, 0.0),
    };
    let items = [
        (windows_sys::w!("7 G:"), first),
        (windows_sys::w!("_Total"), 100.0),
        (windows_sys::w!("2 C:"), second),
    ]
    .map(|(name, value)| PDH_FMT_COUNTERVALUE_ITEM_W {
        szName: name.cast_mut(),
        FmtValue: counter_value(PDH_CSTATUS_VALID_DATA, value),
    });
    array(bytes, count, buffer, &items)
}

unsafe extern "system" fn memory(state: *mut MEMORYSTATUSEX) -> windows_sys::core::BOOL {
    // SAFETY: Collector 提供初始化完毕、可写的内存状态结构。
    let state = unsafe { &mut *state };
    state.dwMemoryLoad = 48;
    state.ullTotalPhys = 8 * 1024 * 1024 * 1024;
    1
}

unsafe extern "system" fn no_physical_memory(_: *mut MEMORYSTATUSEX) -> windows_sys::core::BOOL {
    1
}

unsafe extern "system" fn fail_memory(_: *mut MEMORYSTATUSEX) -> windows_sys::core::BOOL {
    0
}

const FIXTURE: SamplingApi = SamplingApi {
    open,
    close,
    add,
    collect,
    value: cpu,
    raw,
    formatted,
    memory,
    now: || DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
};

fn disk_values(sample: &Sample) -> Vec<(u32, Option<f64>, Option<f64>, Option<f64>)> {
    sample.disks.iter().map(|disk| (disk.number, disk.busy, disk.read, disk.write)).collect()
}

#[test]
fn consecutive_samples_merge_disk_metrics_and_recover_after_collection_gap() {
    COLLECTION.with(|count| count.set(0));
    let mut collector = Collector::new(&FIXTURE);
    let first = collector.sample();
    assert_eq!(first.cpu, None);
    assert_eq!(first.memory, Some(48.0));
    assert_eq!(first.at.timestamp(), 1_800_000_000);
    assert_eq!(disk_values(&first), [(2, None, None, None), (10, None, None, None)]);

    let measured = collector.sample();
    assert_eq!(measured.cpu, Some(100.0));
    assert_eq!(
        disk_values(&measured),
        [(2, Some(0.0), None, Some(0.0)), (7, Some(80.0), Some(2.5), Some(4.0))]
    );

    let gap = collector.sample();
    assert_eq!(gap.cpu, None);
    assert_eq!(gap.memory, Some(48.0));
    assert_eq!(disk_values(&gap), [(2, None, None, None), (7, None, None, None)]);
    let reprime = collector.sample();
    assert_eq!(reprime.cpu, None);
    assert_eq!(disk_values(&reprime), disk_values(&first));
    let interrupted = collector.sample();
    assert_eq!(interrupted.cpu, None);
    assert_eq!(disk_values(&interrupted), disk_values(&first));
}

#[test]
fn query_and_counter_failures_do_not_discard_available_physical_memory() {
    let mut no_query = Collector::new(&SamplingApi { open: fail_open, ..FIXTURE });
    let sample = no_query.sample();
    assert!(sample.cpu.is_none() && sample.disks.is_empty());
    assert_eq!(sample.memory, Some(48.0));

    COLLECTION.with(|count| count.set(0));
    let mut no_counters = Collector::new(&SamplingApi {
        add: fail_add,
        memory: fail_memory,
        ..FIXTURE
    });
    assert!(no_counters.sample().disks.is_empty());
    let sample = no_counters.sample();
    assert!(sample.cpu.is_none() && sample.memory.is_none() && sample.disks.is_empty());

    let mut no_memory = Collector::new(&SamplingApi {
        open: fail_open,
        memory: no_physical_memory,
        ..FIXTURE
    });
    assert_eq!(no_memory.sample().memory, None);
}
