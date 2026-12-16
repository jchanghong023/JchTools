-- 旧版只保留了两维汇总，不逆推出逐次归属。
INSERT INTO historical_employee_day (day, employee, input, output, total)
SELECT day, migrated_employees.employee, SUM(input), SUM(output), SUM(total)
FROM employee_day JOIN migrated_employees ON employee_day.employee = migrated_employees.id
GROUP BY day, migrated_employees.employee;

-- 已结算的尝试保留 output 用于去重，total 留空，避免再次汇总旧用量或速度。
-- 待补报的尝试保留原归属和耗时，以便补结算时计入有效的生成速度样本。
INSERT INTO attempts (id, node, employee, day, completed, output, speed_ms)
SELECT legacy_attempts.id, node, migrated_employees.employee, day, completed, output,
       CASE WHEN output IS NULL THEN speed_ms END
FROM legacy_attempts JOIN migrated_employees ON legacy_attempts.employee = migrated_employees.id;

DROP TABLE legacy_attempts;
DROP TABLE employee_day;
DROP TABLE employees;
DROP TABLE migrated_employees;
