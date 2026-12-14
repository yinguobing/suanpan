//! 内置 MCP server（stdio）
//!
//! `suanpan mcp` 把账务能力以 MCP 工具的形式暴露给智能体。设计原则和 CLI 一致：
//! **精确计算留在 Rust 里**，工具只做三件事——校验参数、取锁、把结果原样交出去。
//!
//! 每个工具都复用 `commands::*` 里的取数/落库函数（2026-12-06 起这些函数都拆成了
//! 「算」与「印」两半），所以 MCP 和 CLI 的口径天然一致，不存在两边各写一套逻辑。
//!
//! 为什么每次调用都重新打开数据库：
//! 1. 嵌入式 SurrealKV 没有跨进程写保护，多进程同时写会踩坏数据（见 `src/lock.rs`）；
//! 2. 常驻连接会让别的进程写入后这里读到旧数据；
//! 3. 打开一次约 0.9s，对工具调用来说可以接受。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::schemars::{self, JsonSchema};
use rmcp::transport::stdio;
use rmcp::{tool, tool_handler, tool_router, Json, ServerHandler, ServiceExt};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, Serializer};
use surrealdb::Datetime;

use crate::commands::{
    add as add_cmd, compare as compare_cmd, list as list_cmd, stats as stats_cmd,
    trend as trend_cmd,
};
use crate::db::surreal::Database;
use crate::error::FinanceError;
use crate::lock::{LedgerLock, LockMode};
use crate::models::{Account, AccountType, CategoryRecord, TxType};

/// 取锁最长等待：工具调用就在等这个，不能太长
const LOCK_WAIT: Duration = Duration::from_secs(3);

// ============================================================ 基础类型

/// 金额：内部 Decimal，序列化成 JSON 数字（保留十进制精度，不经过 f64）
#[derive(Clone, Debug, PartialEq)]
pub struct Money(pub Decimal);

impl Serialize for Money {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match serde_json::Number::from_str(&self.0.to_string()) {
            Ok(n) => n.serialize(serializer),
            Err(_) => serializer.serialize_str(&self.0.to_string()),
        }
    }
}

impl JsonSchema for Money {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Money".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "number",
            "description": "十进制精确金额（内部 Decimal，不经过浮点）"
        })
    }
}

/// 计数/层级的 schema：整数但不带 format（有的客户端不认识 "uint"）
fn unsigned_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "integer", "minimum": 0 })
}

/// f64（JSON 数字）→ Decimal，按字面值转换避免二进制误差
fn money_from_f64(value: f64) -> Result<Decimal, String> {
    Decimal::from_str(&format!("{value}")).map_err(|e| format!("金额格式错误：{value}（{e}）"))
}

/// SurrealDB 会给含特殊字符的 ID 加反引号（如 cat_Zy-s9Dl2），统一剥掉
fn clean_id(raw: &str) -> String {
    raw.trim().trim_matches('`').to_string()
}

fn short_id(id: &Option<surrealdb::RecordId>) -> String {
    id.as_ref()
        .and_then(|rid| rid.to_string().split(':').nth(1).map(str::to_string))
        .map(|s| clean_id(&s.chars().take(12).collect::<String>()))
        .unwrap_or_else(|| "unknown".to_string())
}

fn local_rfc3339(dt: &Datetime) -> String {
    let sql_dt: surrealdb::sql::Datetime = dt.to_owned().into_inner();
    let utc: DateTime<Utc> = sql_dt.into();
    utc.with_timezone(&Local).to_rfc3339()
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn parse_tx_type(value: Option<&str>) -> Result<TxType, String> {
    match value {
        None => Ok(TxType::Expense),
        Some(s) => TxType::from_str(s).map_err(err),
    }
}

fn parse_account_type(value: Option<&str>) -> Result<AccountType, String> {
    match value.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("e-wallet") | Some("ewallet") | Some("电子钱包") => {
            Ok(AccountType::EWallet)
        }
        Some("bank-card") | Some("bankcard") | Some("银行卡") => Ok(AccountType::BankCard),
        Some("cash") | Some("现金") => Ok(AccountType::Cash),
        Some("investment") | Some("投资") | Some("投资理财") => Ok(AccountType::Investment),
        Some("credit") | Some("信用卡") => Ok(AccountType::Credit),
        Some("other") | Some("其他") => Ok(AccountType::Other),
        Some(other) => Err(format!(
            "未知的账户类型：{other}（可选 bank-card / e-wallet / cash / investment / credit / other）"
        )),
    }
}

// ============================================================ 输出结构

#[derive(Serialize, JsonSchema)]
pub struct TxOut {
    pub id: String,
    pub time: String,
    #[serde(rename = "type")]
    pub tx_type: String,
    pub amount: Money,
    pub currency: String,
    pub account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct AccountOut {
    pub id: String,
    pub name: String,
    pub account_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct CategoryOut {
    pub id: String,
    #[schemars(schema_with = "unsigned_schema")]
    pub level: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub path: String,
}

#[derive(Serialize, JsonSchema)]
pub struct StatsOut {
    pub ok: bool,
    pub action: String,
    pub period: String,
    pub income: Money,
    pub expense: Money,
    pub net: Money,
    #[schemars(schema_with = "unsigned_schema")]
    pub count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub by_category: Vec<CategoryStatOut>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub by_category_income: Vec<CategoryStatOut>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub by_account: Vec<AccountStatOut>,
}

#[derive(Serialize, JsonSchema)]
pub struct BalanceOut {
    pub account: String,
    pub opening: Money,
    pub inflow: Money,
    pub outflow: Money,
    pub balance: Money,
}

#[derive(Serialize, JsonSchema)]
pub struct BalancesOut {
    pub ok: bool,
    pub action: String,
    pub count: usize,
    pub balances: Vec<BalanceOut>,
    pub positive: Money,
    pub negative: Money,
    pub net: Money,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BalancesArgs {
    /// 只看某个账户（名称或 ID）
    #[serde(default)]
    pub account: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct CategoryStatOut {
    pub id: String,
    pub path: String,
    #[schemars(schema_with = "unsigned_schema")]
    pub level: u32,
    pub direct: Money,
    pub total: Money,
    pub percentage: Money,
}

#[derive(Serialize, JsonSchema)]
pub struct AccountStatOut {
    pub id: String,
    pub name: String,
    pub income: Money,
    pub expense: Money,
    pub net: Money,
    #[schemars(schema_with = "unsigned_schema")]
    pub count: usize,
}

#[derive(Serialize, JsonSchema)]
pub struct BucketOut {
    pub bucket: String,
    pub income: Money,
    pub expense: Money,
    pub net: Money,
    #[schemars(schema_with = "unsigned_schema")]
    pub count: usize,
}

#[derive(Serialize, JsonSchema)]
pub struct TrendOut {
    pub ok: bool,
    pub action: String,
    pub period: String,
    pub from: String,
    pub to: String,
    pub buckets: Vec<BucketOut>,
    pub total: BucketOut,
}

#[derive(Serialize, JsonSchema)]
pub struct CompareRow {
    pub item: String,
    pub current: Money,
    pub previous: Money,
    pub delta: Money,
    pub rate: String,
}

#[derive(Serialize, JsonSchema)]
pub struct CompareOut {
    pub ok: bool,
    pub action: String,
    pub month: String,
    pub mom: Vec<CompareRow>,
    pub yoy: Vec<CompareRow>,
}

#[derive(Serialize, JsonSchema)]
pub struct ListOut {
    pub ok: bool,
    pub action: String,
    #[schemars(schema_with = "unsigned_schema")]
    pub count: usize,
    /// 满足条件的总条数；大于 count 说明被 limit 截断
    #[schemars(schema_with = "unsigned_schema")]
    pub total: usize,
    /// 是否被截断（为 true 时应该继续翻页或用更窄的筛选）
    pub truncated: bool,
    pub transactions: Vec<TxOut>,
}

#[derive(Serialize, JsonSchema)]
pub struct AccountsOut {
    pub ok: bool,
    pub action: String,
    #[schemars(schema_with = "unsigned_schema")]
    pub count: usize,
    pub accounts: Vec<AccountOut>,
}

#[derive(Serialize, JsonSchema)]
pub struct CategoriesOut {
    pub ok: bool,
    pub action: String,
    #[schemars(schema_with = "unsigned_schema")]
    pub count: usize,
    pub categories: Vec<CategoryOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct CreatedTransactionOut {
    pub ok: bool,
    pub action: String,
    pub id: String,
    pub time: String,
    #[serde(rename = "type")]
    pub tx_type: String,
    pub amount: Money,
    pub account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub category: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct AccountCreatedOut {
    pub ok: bool,
    pub action: String,
    pub id: String,
    pub name: String,
    pub account_type: String,
}

#[derive(Serialize, JsonSchema)]
pub struct CategoryCreatedOut {
    pub ok: bool,
    pub action: String,
    pub id: String,
    pub path: String,
    #[schemars(schema_with = "unsigned_schema")]
    pub level: u32,
}

#[derive(Serialize, JsonSchema)]
pub struct UpdateOut {
    pub ok: bool,
    pub action: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction: Option<TxOut>,
}

#[derive(Serialize, JsonSchema)]
pub struct RemovedItem {
    pub id: String,
    pub removed: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct RemoveOut {
    pub ok: bool,
    pub action: String,
    pub removed: Vec<RemovedItem>,
}

// ============================================================ 入参结构

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddTransactionArgs {
    /// 金额，如 35 或 35.5（支出/收入传正数，退款可传负数）
    pub amount: f64,
    /// 来源账户名称或 ID
    pub from: String,
    /// 去向账户，仅 transfer 必填
    #[serde(default)]
    pub to: Option<String>,
    /// 交易类型：expense / income / transfer / debtchange / creditchange
    #[serde(default)]
    pub tx_type: Option<String>,
    /// 分类路径「一级/二级」，缺省「其他」
    #[serde(default)]
    pub category: Option<String>,
    /// 备注
    #[serde(default)]
    pub description: Option<String>,
    /// 货币，缺省 CNY
    #[serde(default)]
    pub currency: Option<String>,
    /// 标签，可多个（不存在会自动创建）
    #[serde(default)]
    pub tags: Vec<String>,
    /// 交易时间，用于补记历史，如 "2026-01-23" 或 "2026-01-23 11:02:49"（本地时区）
    #[serde(default)]
    pub date: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ListTransactionsArgs {
    /// 显示条数，默认 20，上限 2000
    #[serde(default)]
    #[schemars(schema_with = "unsigned_schema")]
    pub limit: Option<u32>,
    /// 起始日期 YYYY-MM-DD
    #[serde(default)]
    pub from: Option<String>,
    /// 结束日期 YYYY-MM-DD（含当天）
    #[serde(default)]
    pub to: Option<String>,
    /// 账户名或 ID
    #[serde(default)]
    pub account: Option<String>,
    /// 分类路径或名称
    #[serde(default)]
    pub category: Option<String>,
    /// 交易类型
    #[serde(default)]
    pub tx_type: Option<String>,
    /// 在备注里模糊搜索
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub min_amount: Option<f64>,
    #[serde(default)]
    pub max_amount: Option<f64>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct StatsArgs {
    /// 月份 YYYY-MM
    #[serde(default)]
    pub month: Option<String>,
    /// 起始日期 YYYY-MM-DD
    #[serde(default)]
    pub from: Option<String>,
    /// 结束日期 YYYY-MM-DD（含当天）
    #[serde(default)]
    pub to: Option<String>,
    /// 追加分类明细
    #[serde(default)]
    pub by_category: bool,
    /// 追加账户明细
    #[serde(default)]
    pub by_account: bool,
    /// 只看某个账户
    #[serde(default)]
    pub account: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TrendArgs {
    /// day / week / month / quarter / year，默认 month
    #[serde(default)]
    pub period: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CompareArgs {
    /// 月份 YYYY-MM
    pub month: String,
    /// mom / yoy / both，默认 both
    #[serde(default)]
    pub compare_type: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddAccountArgs {
    pub name: String,
    /// bank-card / e-wallet / cash / investment / credit / other，默认 e-wallet
    #[serde(default)]
    pub account_type: Option<String>,
    /// 父账户 ID
    #[serde(default)]
    pub parent: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct CategoriesArgs {
    /// tree 看层级，list 看完整路径
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddCategoryArgs {
    /// 分类路径，如「餐饮/夜宵」
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateTransactionArgs {
    /// 短 ID（12 位）
    pub id: String,
    #[serde(default)]
    pub amount: Option<f64>,
    #[serde(default)]
    pub tx_type: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RemoveTransactionsArgs {
    /// 短 ID 列表
    pub ids: Vec<String>,
}

// ============================================================ 服务

#[derive(Clone)]
pub struct SuanpanServer {
    tool_router: ToolRouter<Self>,
    data_dir: PathBuf,
}

/// 账户 ID → 名称、分类 ID → 完整路径
struct Names {
    accounts: HashMap<String, String>,
    categories: HashMap<String, String>,
}

impl Names {
    async fn load(db: &Database) -> Result<Self, String> {
        let accounts = db
            .list_accounts()
            .await
            .map_err(err)?
            .into_iter()
            .map(|a| (a.id, a.name))
            .collect();
        let categories = db
            .list_categories()
            .await
            .map_err(err)?
            .into_iter()
            .map(|c| (c.id, c.full_path))
            .collect();
        Ok(Self {
            accounts,
            categories,
        })
    }

    fn account(&self, id: &str) -> String {
        self.accounts
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.to_string())
    }

    fn category(&self, id: &str) -> Option<String> {
        self.categories.get(id).cloned()
    }
}

fn account_out(account: &Account) -> AccountOut {
    AccountOut {
        id: clean_id(&account.id),
        name: account.name.clone(),
        account_type: account.account_type.to_string(),
        parent: account.parent_id.clone(),
    }
}

fn category_out(category: &CategoryRecord) -> CategoryOut {
    CategoryOut {
        id: clean_id(&category.id),
        level: category.level,
        parent: category.parent_id.clone(),
        path: category.full_path.clone(),
    }
}

/// 把扁平分类列表渲染成缩进树
fn render_tree(categories: &[CategoryRecord]) -> String {
    categories
        .iter()
        .map(|category| {
            let indent = "  ".repeat(category.level.saturating_sub(1) as usize);
            format!("{indent}{}", category.name)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn stats_out(
    period: String,
    income: Decimal,
    expense: Decimal,
    net: Decimal,
    count: usize,
) -> StatsOut {
    StatsOut {
        ok: true,
        action: "stats".into(),
        period,
        income: Money(income),
        expense: Money(expense),
        net: Money(net),
        count,
        by_category: Vec::new(),
        by_category_income: Vec::new(),
        by_account: Vec::new(),
    }
}

fn bucket_out(label: String, income: Decimal, expense: Decimal, count: usize) -> BucketOut {
    BucketOut {
        bucket: label,
        income: Money(income),
        expense: Money(expense),
        net: Money(income - expense),
        count,
    }
}

fn flatten_category_stats(
    rows: &[crate::db::surreal::HierarchicalCategoryStats],
) -> Vec<CategoryStatOut> {
    let mut out = Vec::new();
    fn walk(row: &crate::db::surreal::HierarchicalCategoryStats, out: &mut Vec<CategoryStatOut>) {
        out.push(CategoryStatOut {
            id: clean_id(&row.category_id),
            path: row.full_path.clone(),
            level: row.level,
            direct: Money(row.direct_amount),
            total: Money(row.total_amount),
            percentage: Money(row.percentage),
        });
        for child in &row.children {
            walk(child, out);
        }
    }
    for row in rows {
        walk(row, &mut out);
    }
    out
}

impl SuanpanServer {
    /// 在 CLI 里创建（`suanpan mcp`），需要数据目录
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            tool_router: Self::tool_router(),
            data_dir: data_dir.into(),
        }
    }

    fn db_path(&self) -> PathBuf {
        self.data_dir.join("data.db")
    }

    /// 取锁 + 打开数据库；返回的锁在出错/结束后自动释放
    async fn open(&self, mode: LockMode, owner: &str) -> Result<(Database, LedgerLock), String> {
        let lock = LedgerLock::acquire(&self.data_dir, mode, owner, LOCK_WAIT).map_err(err)?;
        let db = Database::new(self.db_path()).await.map_err(err)?;
        Ok((db, lock))
    }
}

#[tool_router(router = tool_router)]
impl SuanpanServer {
    #[tool(
        name = "suanpan_add_transaction",
        description = "记一笔。支出/收入金额传正数（CLI 负责方向），退款可传负数。transfer 必须同时给 from 和 to。分类用「一级/二级」，缺省「其他」。账户/分类/标签不存在时会自动创建。"
    )]
    async fn add_transaction(
        &self,
        Parameters(args): Parameters<AddTransactionArgs>,
    ) -> Result<Json<CreatedTransactionOut>, String> {
        let amount = money_from_f64(args.amount)?;
        let tx_type = parse_tx_type(args.tx_type.as_deref())?;

        if tx_type == TxType::Transfer && args.to.is_none() {
            return Err("转账必须同时给 from 和 to".to_string());
        }

        // 与 CLI 共用落库逻辑（账户/分类/标签自动建）
        let add_args = add_cmd::AddArgs {
            amount,
            tx_type: tx_type.into(),
            from: args.from.clone(),
            to: args.to.clone(),
            category: args
                .category
                .clone()
                .filter(|c| !c.trim().is_empty())
                .unwrap_or_else(|| "其他".to_string()),
            description: args.description.clone(),
            currency: args.currency.clone().unwrap_or_else(|| "CNY".to_string()),
            tag: args.tags.clone(),
            date: args.date.clone(),
        };

        let (db, _lock) = self.open(LockMode::Write, "mcp:add_transaction").await?;
        let created = add_cmd::create(&db, &add_args).await.map_err(err)?;
        let names = Names::load(&db).await?;

        Ok(Json(CreatedTransactionOut {
            ok: true,
            action: "add_transaction".into(),
            id: short_id(&created.id),
            time: local_rfc3339(&created.timestamp),
            tx_type: created.tx_type.to_string(),
            amount: Money(created.amount),
            account: names.account(&created.account_from_id),
            to: created.account_to_id.as_deref().map(|id| names.account(id)),
            category: names
                .category(&created.category_id)
                .unwrap_or_else(|| add_args.category.clone()),
            note: created.description.clone(),
        }))
    }

    #[tool(
        name = "suanpan_list_transactions",
        description = "按日期/账户/分类/金额/关键词筛选交易，默认最近 20 条。返回结构化数组（金额是十进制精确值），筛选口径与 CLI 一致。"
    )]
    async fn list_transactions(
        &self,
        Parameters(args): Parameters<ListTransactionsArgs>,
    ) -> Result<Json<ListOut>, String> {
        let list_args = list_cmd::ListArgs {
            limit: args.limit.unwrap_or(20).clamp(1, 2000) as usize,
            from: args.from.clone(),
            to: args.to.clone(),
            category: args.category.clone(),
            tx_type: args.tx_type.clone(),
            account: args.account.clone(),
            search: args.search.clone(),
            min_amount: match args.min_amount {
                Some(v) => Some(money_from_f64(v)?),
                None => None,
            },
            max_amount: match args.max_amount {
                Some(v) => Some(money_from_f64(v)?),
                None => None,
            },
            show_ids: false,
            format: list_cmd::OutputFormatArg::Table,
            output: None,
        };

        let (db, _lock) = self.open(LockMode::Read, "mcp:list_transactions").await?;
        let view = list_cmd::compute(&db, &list_args).await.map_err(err)?;
        // CLI 的 list 打印分类叶子名，MCP 统一给完整路径，和 add/update 的输出对齐
        let category_paths: HashMap<String, String> = db
            .list_categories()
            .await
            .map_err(err)?
            .into_iter()
            .map(|c| (c.id, c.full_path))
            .collect();

        let transactions: Vec<TxOut> = view
            .transactions
            .iter()
            .map(|tx| TxOut {
                id: short_id(&tx.id),
                time: local_rfc3339(&tx.timestamp),
                tx_type: tx.tx_type.to_string(),
                amount: Money(tx.amount),
                currency: tx.currency.clone(),
                account: view
                    .account_names
                    .get(&tx.account_from_id)
                    .cloned()
                    .unwrap_or_else(|| tx.account_from_id.clone()),
                to: tx.account_to_id.as_deref().map(|id| {
                    view.account_names
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| id.to_string())
                }),
                category: category_paths.get(&tx.category_id).cloned(),
                note: tx.description.clone(),
            })
            .collect();

        let total = view.total;
        Ok(Json(ListOut {
            ok: true,
            action: "list_transactions".into(),
            count: transactions.len(),
            total,
            truncated: total > transactions.len(),
            transactions,
        }))
    }

    #[tool(
        name = "suanpan_stats",
        description = "区间收支合计。可用 month（YYYY-MM）或 from+to（同时给，含结束当天）；by_category / by_account 追加明细。区间口径与 CLI 一致。"
    )]
    async fn stats(
        &self,
        Parameters(args): Parameters<StatsArgs>,
    ) -> Result<Json<StatsOut>, String> {
        let base = stats_cmd::StatsArgs {
            month: args.month.clone(),
            from: args.from.clone(),
            to: args.to.clone(),
            by_category: false,
            by_account: false,
            account: None,
            show_ids: false,
        };

        let (db, _lock) = self.open(LockMode::Read, "mcp:stats").await?;

        // 汇总（与 CLI 同一套区间口径）
        let mut out = match stats_cmd::compute(&db, &base).await.map_err(err)? {
            stats_cmd::StatsView::Monthly(stats) => stats_out(
                format!("{}-{:02}", stats.year, stats.month),
                stats.total_income,
                stats.total_expense,
                stats.net,
                stats.transaction_count,
            ),
            stats_cmd::StatsView::Period(stats) => stats_out(
                format!(
                    "{}-{}",
                    stats.from.format("%Y-%m-%d"),
                    stats.to.format("%Y-%m-%d")
                ),
                stats.total_income,
                stats.total_expense,
                stats.net,
                stats.transaction_count,
            ),
            _ => return Err("统计参数组合异常".to_string()),
        };

        if args.by_category {
            let cat_args = stats_cmd::StatsArgs {
                by_category: true,
                ..base.clone()
            };
            if let stats_cmd::StatsView::Hierarchical {
                rows,
                income_rows,
                ..
            } = stats_cmd::compute(&db, &cat_args).await.map_err(err)?
            {
                out.by_category = flatten_category_stats(&rows);
                out.by_category_income = flatten_category_stats(&income_rows);
            }
        }

        if args.by_account || args.account.is_some() {
            let acc_args = stats_cmd::StatsArgs {
                by_account: true,
                account: args.account.clone(),
                ..base.clone()
            };
            if let stats_cmd::StatsView::ByAccount { rows, .. } =
                stats_cmd::compute(&db, &acc_args).await.map_err(err)?
            {
                out.by_account = rows
                    .into_iter()
                    .map(|row| AccountStatOut {
                        id: clean_id(&row.account_id),
                        name: row.account_name,
                        income: Money(row.total_income),
                        expense: Money(row.total_expense),
                        net: Money(row.net_flow),
                        count: row.transaction_count,
                    })
                    .collect();
            }
        }

        Ok(Json(out))
    }

    #[tool(
        name = "suanpan_trend",
        description = "按 day/week/month/quarter/year 聚合收支趋势，返回分桶数组和总计。不传区间时与 CLI 一致，默认最近 6 个月。"
    )]
    async fn trend(
        &self,
        Parameters(args): Parameters<TrendArgs>,
    ) -> Result<Json<TrendOut>, String> {
        let trend_args = trend_cmd::TrendArgs {
            period: args.period.clone().unwrap_or_else(|| "month".to_string()),
            from: args.from.clone(),
            to: args.to.clone(),
            by_category: false,
            show_ids: false,
        };

        let (db, _lock) = self.open(LockMode::Read, "mcp:trend").await?;
        let view = trend_cmd::compute(&db, &trend_args).await.map_err(err)?;

        let mut income = Decimal::ZERO;
        let mut expense = Decimal::ZERO;
        let mut count = 0usize;
        let mut buckets = Vec::with_capacity(view.stats.len());
        for row in &view.stats {
            income += row.income;
            expense += row.expense;
            count += row.transaction_count;
            buckets.push(bucket_out(
                row.period_label.clone(),
                row.income,
                row.expense,
                row.transaction_count,
            ));
        }

        Ok(Json(TrendOut {
            ok: true,
            action: "trend".into(),
            period: view.period.label().to_string(),
            from: view.from_date.to_string(),
            to: view.to_date.to_string(),
            buckets,
            total: bucket_out("总计".into(), income, expense, count),
        }))
    }

    #[tool(
        name = "suanpan_compare",
        description = "某月的环比（与上月）/ 同比（与去年同月）对比。compare_type 可选 mom / yoy / both，数值口径与 CLI 一致。"
    )]
    async fn compare(
        &self,
        Parameters(args): Parameters<CompareArgs>,
    ) -> Result<Json<CompareOut>, String> {
        let compare_args = compare_cmd::CompareArgs {
            month: args.month.clone(),
            compare_type: args
                .compare_type
                .clone()
                .unwrap_or_else(|| "both".to_string()),
        };

        let (db, _lock) = self.open(LockMode::Read, "mcp:compare").await?;
        let view = compare_cmd::compute(&db, &compare_args)
            .await
            .map_err(err)?;

        let to_rows = |pair: &Option<((i32, u32), crate::db::surreal::PeriodStats)>| {
            pair.as_ref()
                .map(|(_, base)| {
                    compare_cmd::comparison_values(&view.target, base)
                        .into_iter()
                        .map(|(item, current, previous, delta, pct)| CompareRow {
                            item: item.to_string(),
                            current: Money(current),
                            previous: Money(previous),
                            delta: Money(delta),
                            rate: format!("{pct}%"),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };

        Ok(Json(CompareOut {
            ok: true,
            action: "compare".into(),
            month: format!("{}-{:02}", view.year, view.month),
            mom: to_rows(&view.mom),
            yoy: to_rows(&view.yoy),
        }))
    }

    #[tool(
        name = "suanpan_accounts",
        description = "列出所有账户（id、类型、父账户、名称）。记账前用它确认真实账户名。"
    )]
    async fn accounts(&self) -> Result<Json<AccountsOut>, String> {
        let (db, _lock) = self.open(LockMode::Read, "mcp:accounts").await?;
        let accounts: Vec<AccountOut> = db
            .list_accounts()
            .await
            .map_err(err)?
            .iter()
            .map(account_out)
            .collect();
        Ok(Json(AccountsOut {
            ok: true,
            action: "accounts".into(),
            count: accounts.len(),
            accounts,
        }))
    }

    #[tool(
        name = "suanpan_balances",
        description = "账户余额（期初 + 流水）。正余额是资产，负余额是欠款；人账户的余额正数是别人欠你、负数是你欠别人。"
    )]
    async fn balances(
        &self,
        Parameters(args): Parameters<BalancesArgs>,
    ) -> Result<Json<BalancesOut>, String> {
        let (db, _lock) = self.open(LockMode::Read, "mcp:balances").await?;
        let accounts = db.list_accounts().await.map_err(err)?;
        let rows = db.all_ledger_rows().await.map_err(err)?;
        let mut balances = crate::balance::compute(&accounts, &rows);
        if let Some(filter) = args.account.as_deref() {
            let filter = filter.trim();
            balances.retain(|b| b.id == filter || b.name == filter);
            if balances.is_empty() {
                return Err(format!("未找到账户: {}", filter));
            }
        } else {
            balances.retain(|b| b.balance != rust_decimal::Decimal::ZERO);
        }
        balances.sort_by(|a, b| b.balance.cmp(&a.balance));
        let (positive, negative, net) = crate::balance::summarize(&balances);
        Ok(Json(BalancesOut {
            ok: true,
            action: "balances".into(),
            count: balances.len(),
            balances: balances
                .iter()
                .map(|b| BalanceOut {
                    account: b.name.clone(),
                    opening: Money(b.opening),
                    inflow: Money(b.inflow),
                    outflow: Money(b.outflow),
                    balance: Money(b.balance),
                })
                .collect(),
            positive: Money(positive),
            negative: Money(negative),
            net: Money(net),
        }))
    }

    #[tool(
        name = "suanpan_add_account",
        description = "新建账户。account_type 可选 bank-card / e-wallet / cash / investment / credit / other。同名账户已存在时直接返回它。"
    )]
    async fn add_account(
        &self,
        Parameters(args): Parameters<AddAccountArgs>,
    ) -> Result<Json<AccountCreatedOut>, String> {
        let account_type = parse_account_type(args.account_type.as_deref())?;
        let (db, _lock) = self.open(LockMode::Write, "mcp:add_account").await?;

        if let Some(existing) = db.find_account_by_name(&args.name).await.map_err(err)? {
            return Ok(Json(AccountCreatedOut {
                ok: true,
                action: "add_account".into(),
                id: clean_id(&existing.id),
                name: existing.name,
                account_type: existing.account_type.to_string(),
            }));
        }

        let id = format!("acc_{}", nanoid::nanoid!(8));
        let mut account = Account::new(id, &args.name, account_type);
        if let Some(parent) = args.parent {
            account = account.with_parent(parent);
        }
        let created = db.create_account(account).await.map_err(err)?;
        Ok(Json(AccountCreatedOut {
            ok: true,
            action: "add_account".into(),
            id: clean_id(&created.id),
            name: created.name,
            account_type: created.account_type.to_string(),
        }))
    }

    #[tool(
        name = "suanpan_categories",
        description = "查看分类：mode=tree 看层级，mode=list 看完整路径与 ID。记账用的分类路径必须是这里已存在的（或会被自动创建）。"
    )]
    async fn categories(
        &self,
        Parameters(args): Parameters<CategoriesArgs>,
    ) -> Result<Json<CategoriesOut>, String> {
        let mode = args.mode.unwrap_or_else(|| "tree".to_string());
        let (db, _lock) = self.open(LockMode::Read, "mcp:categories").await?;
        let all = db.list_categories().await.map_err(err)?;
        let categories: Vec<CategoryOut> = all.iter().map(category_out).collect();
        let tree = if mode == "tree" {
            Some(render_tree(&all))
        } else {
            None
        };
        Ok(Json(CategoriesOut {
            ok: true,
            action: "categories".into(),
            count: categories.len(),
            categories,
            tree,
        }))
    }

    #[tool(
        name = "suanpan_add_category",
        description = "新建分类，路径形如「餐饮/夜宵」；父级不存在会一起创建。已存在则直接返回。"
    )]
    async fn add_category(
        &self,
        Parameters(args): Parameters<AddCategoryArgs>,
    ) -> Result<Json<CategoryCreatedOut>, String> {
        let path = args.path.trim();
        if path.is_empty() {
            return Err("分类路径不能为空".to_string());
        }
        let (db, _lock) = self.open(LockMode::Write, "mcp:add_category").await?;
        let category = db
            .find_or_create_category_by_path(path)
            .await
            .map_err(err)?;
        Ok(Json(CategoryCreatedOut {
            ok: true,
            action: "add_category".into(),
            id: clean_id(&category.id),
            path: category.full_path,
            level: category.level,
        }))
    }

    #[tool(
        name = "suanpan_update_transaction",
        description = "按短 ID（12 位）更新交易；只传要改的字段。tags 会覆盖原标签（不存在会自动创建）。"
    )]
    async fn update_transaction(
        &self,
        Parameters(args): Parameters<UpdateTransactionArgs>,
    ) -> Result<Json<UpdateOut>, String> {
        let (db, _lock) = self.open(LockMode::Write, "mcp:update_transaction").await?;

        let mut update = crate::db::surreal::TransactionUpdate::default();
        if let Some(amount) = args.amount {
            update.amount = Some(money_from_f64(amount)?);
        }
        if let Some(value) = args.tx_type.as_deref() {
            update.tx_type = Some(TxType::from_str(value).map_err(err)?);
        }
        if let Some(name) = args.from.as_deref() {
            let account = db.find_or_create_account_by_name(name).await.map_err(err)?;
            update.account_from_id = Some(account.id);
        }
        if let Some(name) = args.to.as_deref() {
            let account = db.find_or_create_account_by_name(name).await.map_err(err)?;
            update.account_to_id = Some(Some(account.id));
        }
        if let Some(path) = args.category.as_deref() {
            let category = db
                .find_or_create_category_by_path(path)
                .await
                .map_err(err)?;
            update.category_id = Some(category.id);
        }
        if let Some(note) = args.description.clone() {
            update.description = Some(Some(note));
        }
        if let Some(currency) = args.currency.clone() {
            update.currency = Some(currency);
        }
        if let Some(tags) = args.tags.clone() {
            let mut ids = Vec::with_capacity(tags.len());
            for name in &tags {
                ids.push(db.find_or_create_tag_by_name(name).await.map_err(err)?.id);
            }
            update.tag_ids = Some(ids);
        }

        let updated = db.update_by_short_id(&args.id, update).await.map_err(err)?;
        let names = Names::load(&db).await?;

        Ok(Json(UpdateOut {
            ok: true,
            action: "update_transaction".into(),
            id: args.id,
            transaction: updated.as_ref().map(|tx| TxOut {
                id: short_id(&tx.id),
                time: local_rfc3339(&tx.timestamp),
                tx_type: tx.tx_type.to_string(),
                amount: Money(tx.amount),
                currency: tx.currency.clone(),
                account: names.account(&tx.account_from_id),
                to: tx.account_to_id.as_deref().map(|id| names.account(id)),
                category: names.category(&tx.category_id),
                note: tx.description.clone(),
            }),
        }))
    }

    #[tool(
        name = "suanpan_remove_transactions",
        description = "按短 ID 批量删除交易，不可撤销。调用前先用 suanpan_list_transactions 确认 ID 与内容。"
    )]
    async fn remove_transactions(
        &self,
        Parameters(args): Parameters<RemoveTransactionsArgs>,
    ) -> Result<Json<RemoveOut>, String> {
        if args.ids.is_empty() {
            return Err("ids 不能为空".to_string());
        }
        let (db, _lock) = self
            .open(LockMode::Write, "mcp:remove_transactions")
            .await?;
        let results = db.delete_by_short_ids(&args.ids).await.map_err(err)?;
        Ok(Json(RemoveOut {
            ok: true,
            action: "remove_transactions".into(),
            removed: results
                .into_iter()
                .map(|(id, removed)| RemovedItem { id, removed })
                .collect(),
        }))
    }
}

#[tool_handler(
    router = self.tool_router,
    name = "suanpan",
    version = "0.3.0",
    instructions = "算盘（suanpan）个人账本的记账/查询入口。金额一律传数字，不要自己算加减——统计请调 suanpan_stats / suanpan_trend / suanpan_compare，让程序用 Decimal 精确计算。记账前若不确定账户名，先调 suanpan_accounts；分类路径用「一级/二级」。"
)]
impl ServerHandler for SuanpanServer {}

impl SuanpanServer {
    /// 在 stdio 上跑 server，直到客户端断开
    pub async fn serve_stdio(self) -> Result<(), Box<dyn std::error::Error>> {
        let service = self.serve(stdio()).await?;
        service.waiting().await?;
        Ok(())
    }
}

/// 供 CLI 调用：`suanpan mcp`
pub async fn run(data_dir: &Path) -> FinanceErrorResult<()> {
    let server = SuanpanServer::new(data_dir);
    server
        .serve_stdio()
        .await
        .map_err(|e| FinanceError::Unknown(format!("MCP server 异常退出：{e}")))
}

type FinanceErrorResult<T> = std::result::Result<T, FinanceError>;
