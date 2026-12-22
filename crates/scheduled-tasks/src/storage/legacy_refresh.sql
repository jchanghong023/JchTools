CREATE TABLE codeagent_refresh(
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    task_id INTEGER REFERENCES tasks(id) ON DELETE SET NULL,
    directory TEXT
);
