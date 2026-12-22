CREATE TABLE IF NOT EXISTS metadata (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1), since TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS nodes (
    id BLOB PRIMARY KEY, ip TEXT NOT NULL
) STRICT;
-- 保持旧版 nodes 的列布局，既有数据库无需改表或重写历史用量。
CREATE TABLE IF NOT EXISTS node_logins (
    node BLOB PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE, login TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS attempts (
    id BLOB PRIMARY KEY, node BLOB NOT NULL REFERENCES nodes(id),
    employee TEXT NOT NULL, day INTEGER NOT NULL,
    completed INTEGER NOT NULL DEFAULT 0, input INTEGER, output INTEGER, total INTEGER,
    succeeded INTEGER, first_ms INTEGER, speed_ms INTEGER
) STRICT;
CREATE INDEX IF NOT EXISTS attempts_by_day ON attempts(day);
CREATE INDEX IF NOT EXISTS missing_by_day ON attempts(day)
    WHERE completed = 1 AND output IS NULL;
CREATE INDEX IF NOT EXISTS open_attempts ON attempts(id) WHERE completed = 0;

-- 两张历史表只保留迁移前无法还原成逐次记录的分维度汇总。
CREATE TABLE IF NOT EXISTS historical_employee_day (
    day INTEGER NOT NULL, employee TEXT NOT NULL,
    input INTEGER NOT NULL, output INTEGER NOT NULL, total INTEGER NOT NULL,
    PRIMARY KEY(day, employee)
) STRICT, WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS historical_node_day (
    day INTEGER NOT NULL, node BLOB NOT NULL REFERENCES nodes(id),
    input INTEGER NOT NULL DEFAULT 0, output INTEGER NOT NULL DEFAULT 0,
    total INTEGER NOT NULL DEFAULT 0, ended INTEGER NOT NULL DEFAULT 0,
    succeeded INTEGER NOT NULL DEFAULT 0, first_count INTEGER NOT NULL DEFAULT 0,
    first_ms INTEGER NOT NULL DEFAULT 0, speed_tokens INTEGER NOT NULL DEFAULT 0,
    speed_ms INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(day, node)
) STRICT, WITHOUT ROWID;

CREATE VIEW IF NOT EXISTS employee_usage (day, employee, input, output, total) AS
    SELECT day, employee, input, output, total FROM attempts WHERE total IS NOT NULL
    UNION ALL
    SELECT day, employee, input, output, total FROM historical_employee_day;
CREATE VIEW IF NOT EXISTS node_stats
    (day, node, input, output, total, ended, succeeded, first_count, first_ms, speed_tokens, speed_ms) AS
    SELECT day, node, input, CASE WHEN total IS NOT NULL THEN output END, total,
           succeeded IS NOT NULL, succeeded, first_ms IS NOT NULL, first_ms,
           CASE WHEN total IS NOT NULL AND speed_ms IS NOT NULL THEN output END,
           CASE WHEN total IS NOT NULL THEN speed_ms END
    FROM attempts
    UNION ALL
    SELECT day, node, input, output, total, ended, succeeded, first_count, first_ms, speed_tokens, speed_ms
    FROM historical_node_day;

-- 中心恢复探测只计节点实际用量，不归属工号，也不产生成功率和缺失统计。
CREATE TABLE IF NOT EXISTS probe_usage (
    id BLOB PRIMARY KEY, node BLOB NOT NULL REFERENCES nodes(id),
    day INTEGER NOT NULL, input INTEGER, output INTEGER, total INTEGER
) STRICT;
CREATE INDEX IF NOT EXISTS probe_usage_by_day ON probe_usage(day);

CREATE TABLE IF NOT EXISTS local_attempts (
    id BLOB PRIMARY KEY, day INTEGER NOT NULL, total INTEGER
) STRICT;
CREATE TABLE IF NOT EXISTS local_day (
    day INTEGER PRIMARY KEY, total INTEGER NOT NULL, missing INTEGER NOT NULL
) STRICT;
