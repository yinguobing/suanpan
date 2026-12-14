//! 账户余额：期初 + 流入 − 流出。
//!
//! 算盘是流水模型，余额不是存下来的，而是「期初余额 + 全部流水」算出来的。
//! 这里只做纯计算，不碰数据库，方便单测。

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use crate::models::{Account, TxType};

/// 一条参与余额计算的流水（只取需要的字段）
#[derive(Debug, Clone)]
pub struct LedgerRow {
    pub tx_type: TxType,
    pub amount: Decimal,
    pub account_from: String,
    pub account_to: Option<String>,
    /// 交易日；用于判断是否落在账户的期初日期之后
    pub at: DateTime<Utc>,
}

/// 单个账户的余额明细
#[derive(Debug, Clone)]
pub struct AccountBalance {
    pub id: String,
    pub name: String,
    pub account_type: crate::models::AccountType,
    pub opening: Decimal,
    /// 期初日期：设了它，只累计这之后的流水（适合「以今天余额为起点」）
    pub opening_at: Option<DateTime<Utc>>,
    pub inflow: Decimal,
    pub outflow: Decimal,
    pub balance: Decimal,
}

impl AccountBalance {
    pub fn new(account: &Account) -> Self {
        Self {
            id: account.id.clone(),
            name: account.name.clone(),
            account_type: account.account_type,
            opening: account.opening_balance,
            opening_at: account
                .opening_date
                .as_ref()
                .map(|d| *d.to_owned().into_inner()),
            inflow: Decimal::ZERO,
            outflow: Decimal::ZERO,
            balance: account.opening_balance,
        }
    }
}

/// 计算所有账户的余额。
///
/// 规则：
/// - 支出：来源账户 −金额
/// - 收入：来源账户 +金额（库里就是记在 from 上）
/// - 转账 / 债务变动 / 债权变动：来源 −金额、去向 +金额
///
/// 于是「人」账户的余额天然带有方向：正数是别人欠你的（应收），负数是你欠别人的（应付）。
pub fn compute(accounts: &[Account], rows: &[LedgerRow]) -> Vec<AccountBalance> {
    let mut balances: Vec<AccountBalance> = accounts.iter().map(AccountBalance::new).collect();
    let index: std::collections::HashMap<String, usize> = balances
        .iter()
        .enumerate()
        .map(|(i, b)| (b.id.clone(), i))
        .collect();

    let apply = |id: &str,
                     delta: Decimal,
                     inflow: bool,
                     at: DateTime<Utc>,
                     balances: &mut Vec<AccountBalance>| {
        if let Some(&i) = index.get(id) {
            let b = &mut balances[i];
            // 设了期初日期，就只算它之后的流水
            if let Some(cut) = b.opening_at {
                if at <= cut {
                    return;
                }
            }
            if inflow {
                b.inflow += delta;
            } else {
                b.outflow += delta;
            }
            b.balance += if inflow { delta } else { -delta };
        }
    };

    for row in rows {
        match row.tx_type {
            TxType::Expense => apply(&row.account_from, row.amount, false, row.at, &mut balances),
            TxType::Income => apply(&row.account_from, row.amount, true, row.at, &mut balances),
            TxType::Transfer | TxType::DebtChange | TxType::CreditChange => {
                apply(&row.account_from, row.amount, false, row.at, &mut balances);
                if let Some(to) = row.account_to.as_ref() {
                    apply(to, row.amount, true, row.at, &mut balances);
                }
            }
        }
    }

    balances
}

/// 汇总：正余额合计、负余额合计、净资产
pub fn summarize(balances: &[AccountBalance]) -> (Decimal, Decimal, Decimal) {
    let mut positive = Decimal::ZERO;
    let mut negative = Decimal::ZERO;
    for b in balances {
        if b.balance > Decimal::ZERO {
            positive += b.balance;
        } else {
            negative += b.balance;
        }
    }
    (positive, negative, positive + negative)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Account, AccountType};
    use rust_decimal_macros::dec;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn account(name: &str, opening: Decimal) -> Account {
        let mut a = Account::new(format!("acc_{}", name), name, AccountType::Other);
        a.opening_balance = opening;
        a
    }

    fn row(
        tx_type: TxType,
        amount: Decimal,
        from: &str,
        to: Option<&str>,
        date: &str,
    ) -> LedgerRow {
        LedgerRow {
            tx_type,
            amount,
            account_from: format!("acc_{}", from),
            account_to: to.map(|t| format!("acc_{}", t)),
            at: at(date),
        }
    }

    #[test]
    fn test_expense_and_income() {
        let accounts = vec![account("现金", dec!(100))];
        let rows = vec![
            row(
                TxType::Expense,
                dec!(30),
                "现金",
                None,
                "2026-01-02T00:00:00Z",
            ),
            row(
                TxType::Income,
                dec!(50),
                "现金",
                None,
                "2026-01-03T00:00:00Z",
            ),
        ];
        let b = compute(&accounts, &rows);
        assert_eq!(b[0].balance, dec!(120)); // 100 - 30 + 50
        assert_eq!(b[0].inflow, dec!(50));
        assert_eq!(b[0].outflow, dec!(30));
    }

    #[test]
    fn test_transfer_keeps_total() {
        let accounts = vec![account("招行", dec!(1000)), account("微信", dec!(0))];
        let rows = vec![row(
            TxType::Transfer,
            dec!(200),
            "招行",
            Some("微信"),
            "2026-01-02T00:00:00Z",
        )];
        let b = compute(&accounts, &rows);
        assert_eq!(b[0].balance, dec!(800));
        assert_eq!(b[1].balance, dec!(200));
        let (pos, neg, net) = summarize(&b);
        assert_eq!(pos, dec!(1000));
        assert_eq!(neg, dec!(0));
        assert_eq!(net, dec!(1000));
    }

    #[test]
    fn test_lend_and_borrow_direction() {
        // 借出 500：现金 -500，朋友 +500（他欠我）
        // 借入 300：债主 -300（我欠他），现金 +300
        let accounts = vec![
            account("现金", dec!(1000)),
            account("朋友", dec!(0)),
            account("债主", dec!(0)),
        ];
        let rows = vec![
            row(
                TxType::CreditChange,
                dec!(500),
                "现金",
                Some("朋友"),
                "2026-01-02T00:00:00Z",
            ),
            row(
                TxType::DebtChange,
                dec!(300),
                "债主",
                Some("现金"),
                "2026-01-03T00:00:00Z",
            ),
        ];
        let b = compute(&accounts, &rows);
        assert_eq!(b[0].balance, dec!(800)); // 1000 - 500 + 300
        assert_eq!(b[1].balance, dec!(500)); // 应收
        assert_eq!(b[2].balance, dec!(-300)); // 应付
        let (pos, neg, net) = summarize(&b);
        assert_eq!(pos, dec!(1300));
        assert_eq!(neg, dec!(-300));
        assert_eq!(net, dec!(1000));
    }

    #[test]
    fn test_opening_date_cuts_off_earlier_flows() {
        // 以「2026-01-01 有 1000」为期初，之前的流水不再累计
        let mut a = account("招行", dec!(1000));
        a.opening_date = Some(surrealdb::Datetime::from(
            DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        ));
        let accounts = vec![a];
        let rows = vec![
            row(
                TxType::Expense,
                dec!(999),
                "招行",
                None,
                "2025-06-01T00:00:00Z",
            ),
            row(
                TxType::Expense,
                dec!(40),
                "招行",
                None,
                "2026-02-01T00:00:00Z",
            ),
        ];
        let b = compute(&accounts, &rows);
        assert_eq!(b[0].balance, dec!(960)); // 1000 - 40，2025 那笔不算
    }

    #[test]
    fn test_named_accounts_without_opening() {
        let accounts = vec![account("现金", dec!(0))];
        let rows = vec![row(
            TxType::Expense,
            dec!(10),
            "现金",
            None,
            "2026-01-02T00:00:00Z",
        )];
        let b = compute(&accounts, &rows);
        assert_eq!(b[0].balance, dec!(-10));
    }
}
