#![allow(clippy::unwrap_used)] // 隔离夹具出错即应失败。
use super::*;
use crate::{refresh::Refresh, IntervalUnit, Task};
use std::os::windows::io::AsRawHandle;
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::WaitForSingleObject,
};

const CHILD: &str = "JCHTOOLS_TEST_SCHEDULED_EXIT_CHILD";

struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn until<T>(description: &str, mut read: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(value) = read() {
            return value;
        }
        assert!(Instant::now() < deadline, "等待超时：{description}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn task(root: &Path, name: &str, command: &str) -> Task {
    Task {
        id: 0,
        name: name.into(),
        command: command.into(),
        working_directory: root.to_string_lossy().into_owned(),
        interval: 1,
        unit: IntervalUnit::Hours,
        enabled: false,
        shell: "powershell.exe".into(),
        environment: std::collections::BTreeMap::new(),
        timeout_seconds: None,
    }
}

// P-18 / ST-01：界面和统一后台冷启动时共用一个数据库，暂时占锁不能使首次保存失败。
#[test]
fn first_save_survives_concurrent_database_initialization() {
    const PROBE: &str = "JCHTOOLS_TEST_SCHEDULED_DATABASE_CHILD";
    if std::env::var_os(PROBE).is_none() {
        let directory = TempRoot(std::env::temp_dir().join(format!(
            "jchtools-scheduled-init-{}",
            jchtools_foundation::logging::new_operation_id()
        )));
        std::fs::create_dir(&directory.0).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "service::tests::first_save_survives_concurrent_database_initialization",
            ])
            .env(PROBE, "1")
            .env("JCHTOOLS_TEST_STATE_DIR", &directory.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    let root = storage::isolated_root().unwrap();
    let holder = rusqlite::Connection::open(root.join("scheduled-tasks.sqlite3")).unwrap();
    holder
        .execute_batch("CREATE TABLE startup_probe(id INTEGER); BEGIN IMMEDIATE;")
        .unwrap();
    let unlock = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        holder.execute_batch("COMMIT;").unwrap();
    });
    let saved = crate::save(&task(&root, "冷启动任务", "Write-Output 'ok'"));
    unlock.join().unwrap();
    assert!(saved.is_ok(), "短时初始化争用不应使保存失败：{saved:?}");
}

#[test]
fn exit_pauses_and_reaps_process_tree() {
    if std::env::var_os(CHILD).is_none() {
        let directory = TempRoot(std::env::temp_dir().join(format!(
            "jchtools-scheduled-exit-{}",
            jchtools_foundation::logging::new_operation_id()
        )));
        std::fs::create_dir(&directory.0).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "service::tests::exit_pauses_and_reaps_process_tree",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("JCHTOOLS_TEST_STATE_DIR", &directory.0)
            .env_remove("JCHTOOLS_TEST_SCHEDULED_REFRESH_FIXTURE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let root = storage::isolated_root().unwrap();
    let paused = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let (prepare, handle) = exit_listener(&shutdown);
    let service = thread::spawn({
        let paused = Arc::clone(&paused);
        let root = root.clone();
        move || {
            run(
                &root,
                &update_request(&root, std::process::id()),
                &shutdown,
                Refresh::new(&root),
                prepare,
                || paused.load(Ordering::Acquire),
            );
        }
    });
    let phase = |phase| {
        match phase {
            Phase::Prepare => paused.store(true, Ordering::Release),
            Phase::Cancel => paused.store(false, Ordering::Release),
            Phase::Stop => {}
        }
        handle(phase).unwrap()
    };
    assert!(phase(Phase::Prepare).is_empty());
    phase(Phase::Cancel);

    let pid_file = root.join("descendant-pid");
    let mut tree = task(
        &root,
        "进程树任务",
        "$child = Start-Process powershell.exe -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 30' -WindowStyle Hidden -PassThru; \
         [Console]::Out.WriteLine('tree started'); \
         [IO.File]::WriteAllText($env:SCHEDULED_EXIT_PID, $child.Id.ToString())",
    );
    tree.environment.insert(
        "SCHEDULED_EXIT_PID".into(),
        pid_file.to_string_lossy().into_owned(),
    );
    let tree = crate::save(&tree).unwrap();
    crate::run_now(tree).unwrap();
    let pid = until("子进程 PID", || {
        std::fs::read_to_string(&pid_file).ok()?.parse().ok()
    });
    let descendant = process_handle(pid).unwrap();
    assert_eq!(phase(Phase::Prepare), ["定时任务：进程树任务"]);

    let queued = crate::save(&task(&root, "等待调度", "Write-Output 'resumed'")).unwrap();
    crate::run_now(queued).unwrap();
    // Two snapshots cross a full scheduler iteration with the new request pending.
    phase(Phase::Prepare);
    assert_eq!(phase(Phase::Prepare), ["定时任务：进程树任务"]);
    assert!(crate::history(queued).unwrap().is_empty());
    // SAFETY: the descendant handle remains owned, and a zero timeout only samples its state.
    assert_eq!(
        unsafe { WaitForSingleObject(descendant.as_raw_handle().cast(), 0) },
        WAIT_TIMEOUT
    );

    phase(Phase::Cancel);
    until("取消退出后恢复调度", || {
        crate::history(queued)
            .unwrap()
            .into_iter()
            .find(|record| record.status == "成功")
    });
    assert_eq!(phase(Phase::Prepare), ["定时任务：进程树任务"]);
    crate::run_now(queued).unwrap();
    phase(Phase::Stop);
    phase(Phase::Stop);
    service.join().unwrap();

    // SAFETY: the handle still refers to the original descendant even if its PID is reused.
    assert_eq!(
        unsafe { WaitForSingleObject(descendant.as_raw_handle().cast(), 0) },
        WAIT_OBJECT_0
    );
    let records = crate::history(tree).unwrap();
    assert_eq!(records[0].status, "已停止");
    assert!(crate::read_log(records[0].id)
        .unwrap()
        .stdout
        .contains("tree started"));
    assert_eq!(
        crate::history(queued).unwrap().len(),
        1,
        "退出不得认领等待中的任务"
    );
    let snapshot = crate::list().unwrap();
    let task = snapshot
        .tasks
        .iter()
        .find(|entry| entry.task.id == tree)
        .unwrap();
    assert_eq!(task.task.name, "进程树任务");
}
