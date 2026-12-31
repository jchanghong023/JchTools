PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL;
        CREATE TABLE IF NOT EXISTS tasks(id INTEGER PRIMARY KEY, config TEXT NOT NULL, enabled INTEGER NOT NULL, next_run INTEGER, running_run INTEGER, manual INTEGER NOT NULL DEFAULT 0, stop INTEGER NOT NULL DEFAULT 0);
-- 兼容旧表及其外键：删除时保留已用编号上界，包括升级时退役的任务。
CREATE TABLE IF NOT EXISTS deleted_task_id(singleton INTEGER PRIMARY KEY, highest INTEGER NOT NULL);
CREATE TRIGGER IF NOT EXISTS remember_deleted_task AFTER DELETE ON tasks
BEGIN
    INSERT INTO deleted_task_id VALUES(1, OLD.id)
    ON CONFLICT(singleton) DO UPDATE SET highest=max(highest, OLD.id);
END;
        CREATE TABLE IF NOT EXISTS runs(id INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, started INTEGER NOT NULL, ended INTEGER, duration INTEGER, trigger TEXT NOT NULL, status TEXT NOT NULL, exit_code INTEGER, command TEXT NOT NULL, directory TEXT NOT NULL, config TEXT NOT NULL, truncated INTEGER NOT NULL DEFAULT 0);
        CREATE INDEX IF NOT EXISTS scheduled_runs_task ON runs(task_id, id DESC);
-- 独立调度列也可能因 SQLite 动态类型而损坏。停用或恢复会重置这些列，
-- 不能让重置后的任务重新接受执行请求。
CREATE TABLE IF NOT EXISTS damaged_schedules(
    task_id INTEGER PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE
);
CREATE VIEW IF NOT EXISTS checked_tasks AS
SELECT t.*,
       (enabled IN (0,1) AND manual IN (0,1) AND stop IN (0,1)
        AND typeof(next_run) IN ('null','integer')
        AND typeof(running_run) IN ('null','integer')
        AND NOT EXISTS(SELECT 1 FROM damaged_schedules WHERE task_id=t.id)) AS valid_schedule,
       CASE WHEN typeof(running_run)='integer' THEN running_run
            WHEN running_run IS NOT NULL THEN
                (SELECT id FROM runs WHERE task_id=t.id AND ended IS NULL AND status='运行中'
                 ORDER BY id DESC LIMIT 1)
       END AS active_run
FROM tasks t;
CREATE TRIGGER IF NOT EXISTS remember_damaged_schedule BEFORE UPDATE ON tasks
WHEN EXISTS(SELECT 1 FROM checked_tasks WHERE id=OLD.id AND NOT valid_schedule)
BEGIN
    INSERT OR IGNORE INTO damaged_schedules VALUES(OLD.id);
END;
CREATE TABLE IF NOT EXISTS run_launch_failures(
    run_id INTEGER PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE, detail TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS expired_run_logs(
    run_id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS exceed_trial(
    id INTEGER PRIMARY KEY AUTOINCREMENT, target TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS exceed_events(
    id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, result TEXT NOT NULL
);
