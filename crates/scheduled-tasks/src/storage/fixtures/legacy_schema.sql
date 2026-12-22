-- 退役 CodeAgent 预置任务之前的定时任务数据库格式。
PRAGMA foreign_keys=ON;
PRAGMA journal_mode=WAL;

CREATE TABLE tasks(
    id INTEGER PRIMARY KEY,
    config TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    next_run INTEGER,
    running_run INTEGER,
    manual INTEGER NOT NULL DEFAULT 0,
    stop INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE runs(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    started INTEGER NOT NULL,
    ended INTEGER,
    duration INTEGER,
    trigger TEXT NOT NULL,
    status TEXT NOT NULL,
    exit_code INTEGER,
    command TEXT NOT NULL,
    directory TEXT NOT NULL,
    config TEXT NOT NULL,
    truncated INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX scheduled_runs_task ON runs(task_id, id DESC);
CREATE TABLE codeagent_refresh(
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    task_id INTEGER REFERENCES tasks(id) ON DELETE SET NULL,
    directory TEXT
);
CREATE TABLE exceed_trial(id INTEGER PRIMARY KEY AUTOINCREMENT, target TEXT NOT NULL);
CREATE TABLE exceed_events(id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, result TEXT NOT NULL);
