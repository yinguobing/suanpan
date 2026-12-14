# Changelog

所有重要变更都将记录在此文件中。

格式基于 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.0.0/)，
并且本项目遵循 [Semantic Versioning](https://semver.org/lang/zh-CN/)。

## [Unreleased]

## [0.4.0] - 2026-12-14

### Added
- **账户期初余额 + `suanpan balance`**：账户多了 `opening_balance` / `opening_date` 两个字段，
  余额 = 期初 + 流入 − 流出（设了期初日期就只累计之后的流水）。`suanpan balance` 列出每个账户的
  期初/流入/流出/余额，并给出正余额、负余额、净资产合计；`suanpan account opening <账户> <金额> --date <日期>`
  用来设期初，`account add --opening-balance` 建账户时直接带。
  人账户（借出/借入对象）的余额天然带方向：正数是别人欠你的，负数是你欠别人的。
  MCP 同步新增 `suanpan_balances`（第 12 个工具）。
- `suanpan add --date`（MCP 工具新增可选 `date` 参数）：补记历史交易时可以直接指定时间，
  支持 `2026-01-23` 或 `"2026-01-23 11:02:49"`，按本地时区解释。此前补历史只能走 `import`。

### Fixed
- **`list` 截断无提示**：结果被 `--limit` 截断时输出 `SHOWING:显示数:总数`（人类格式给一句提示），
  并支持 `--limit 0` 表示不限条数；导出到文件时 `EXPORTED:条数/总数:路径` 同步带上总数；
  MCP 的 `suanpan_list_transactions` 增加 `total` 与 `truncated` 两个字段，调用方能判断要不要继续翻页。
- **`stats --by-category` 不出收入分类**：分类统计原先只汇总支出。现在支出、收入各一张表，
  收入侧单列「收入分类」，占比的分母是收入合计，与支出互不影响；MCP 同步新增 `by_category_income`。
- **导入去重会误杀同秒重复**：去重键原先按「库里有没有」判断，同一秒的两笔真实消费会被跳过，
  且账户名与账户 ID 混用导致键根本对不上。现在按出现次数抵扣（库里 N 条、文件 M 条就导入 M-N 条），
  两侧账户统一成名称比较。
- **导入失败会留半截**：现在导入前自动备份 `backups/data.db.<时间戳>`；导入中途出错会删除
  本次已写入的记录并报 `ROLLBACK:n`。
- **`update -c/-f/-o` 不再静默拼前缀**：以前传给分类传路径、给账户传名字，会被无条件加上
  `cat_` / `acc_` 前缀写进库里，生成一个不存在的分类/账户，统计里直接隐身且不报错。
  现在依次尝试 ID、完整路径（如「医疗健康/治疗费」）、名称，解析不到就报错退出；
  标签同样改为按名称查找或创建。
- **`list -s` 搜索只搜最近 N 条**：搜索原先在 SQL `LIMIT` 之后的内存里做，`-l 5` 时只会在
  最新 5 条里找。现在带搜索时先取全量再过滤，最后才截断。
- **`list -t` 类型筛选查不到数据**：筛选值直接拿去比对，而库里存的是 serde 的 snake_case
  （`expense`/`credit_change`），现在统一经 `TxType` 解析，`-t 支出`、`-t expense`、
  `-t 借出`、`-t c` 都能用。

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
