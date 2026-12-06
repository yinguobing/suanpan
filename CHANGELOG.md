# Changelog

所有重要变更都将记录在此文件中。

格式基于 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.0.0/)，
并且本项目遵循 [Semantic Versioning](https://semver.org/lang/zh-CN/)。

## [Unreleased]

## [0.3.0] - 2026-12-06

### Added
- **命令层拆成「算」与「印」两半**：`commands::stats::compute` / `trend::compute` /
  `compare::compute` / `list::compute` / `add::create` 只负责取数与落库、不打印，
  `execute` 只负责打印。MCP 工具直接复用这些函数，MCP 与 CLI 的口径不会再各写一套。
  CLI 输出逐字节未变（24 组命令 + 人类可读格式对比过）。
- **内置 MCP server**：`suanpan mcp` 在 stdio 上提供 11 个工具（记账/查流水/统计/趋势/环比同比/
  账户/分类/改删），智能体可直接以工具调用记账，不用拼命令行。用 `rmcp` 官方 Rust SDK 实现，
  可用 `--no-default-features` 编出不含 MCP 的精简版。
- **账本锁**（`src/lock.rs`）：读操作共享锁、写操作排他锁。嵌入式 SurrealKV 没有跨进程写保护，
  多进程并发写会互相踩坏数据；加锁后写操作串行化，被占用时给出明确的占用者提示。
- **共用日期工具**（`src/time.rs`）：`parse_month` / `parse_date` / 区间换算，原先在
  stats/compare/trend/report 里各抄了一份，现在收口，并为 MCP 与 CLI 提供同一套区间口径。
- `examples/hold_lock.rs`：手动验证锁行为的调试小工具。

### Fixed
- **重复分类会永久毒掉分类路径**：`find_or_create` 在并发或历史脏数据下可能造出同名分类，
  之后按该路径记账一直报 `Tried to take only a single result from a query that contains multiple`。
  现在按名称/路径查询分类、账户、标签都带 `ORDER BY created_at ASC LIMIT 1`，取最早一条。
- 分类/账户 ID 在某些情况下带反引号（`cat_Zy-s9Dl2`），MCP 输出统一剥掉。

### Changed
- MSRV 1.82 → 1.89（`rmcp` 3 要 1.88，账本锁用的 `File::try_lock` 要 1.89）。


### Changed
- 移除 `plotters` 依赖，简化报表功能
- `report` 命令不再生成图表（饼图、折线图、柱状图），改为生成纯 HTML 数据报表
- 移除 `--charts-only`、`--width`、`--height` 参数

### Added
- 初始版本开发中

## [0.1.0] - 2026-04-12

### Added
- 核心记账功能：支出、收入、转账、债务、债权交易类型
- 账户管理：添加、列出、重命名、移除账户
- 分类管理：多级分类体系，支持层级汇总
- 标签管理：为交易添加标签
- 交易查询：模糊搜索、日期范围筛选、导出 CSV
- 统计分析：月度统计、分类统计、账户统计
- 趋势分析：按日/周/月/季度/年查看趋势
- 对比分析：环比/同比分析
- 可视化报表：生成 HTML 报表（饼图、折线图、柱状图）
- 数据导入：支持随手记 XLS/XLSX/CSV 导入，自动去重
- 嵌入式数据库：使用 SurrealKV 存储，单文件便于备份
