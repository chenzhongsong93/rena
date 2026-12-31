//! per-dataset ACL 规则表（批 AI ADR-AI2，rena-server 第二个真实模块）：
//! 实现 rena_fuseki::auth::AclPolicy——tenant × user × dataset × op 授权。
//!
//! **fail-closed 铁律**：未匹配任何规则 = 拒（含租户/用户名未知、dataset
//! 不在允许集、操作超权限档）。规则语义 = 并集授权（任一命中规则 granting
//! 即放行）；`*` 通配（用户侧 = 任意已认证用户，dataset 侧 = 全部数据集，
//! 租户侧 = 任意租户——批 AL 整段同语义）。非数据集面（/$/server、
//! /$/metrics、/ui）以 dataset 键 "*" 走 Admin 档（rena-fuseki auth.rs
//! classify 口径）。
//!
//! 文件语法（`--acl-file`，CLI 读盘后交本模块 parse——库不触盘，与 SRL
//! imports resolver 沙箱同口径）：
//! ```text
//! # 注释行（# 开头）与空行跳过
//! [tenant:]user=datasets,perms
//! ```
//! - `tenant`（批 AL ADR-AL2 可选前缀段）：精确租户名（白名单
//!   [A-Za-z0-9_-]）或 `*`（任意租户）；**缺省段 = `default` 租户**——
//!   批 AI 无租户段规则在 default 租户下行为逐字不变（零退化硬前提）
//! - `user`：精确用户名或 `*`（任意已认证用户；禁含 `=`/`,`/`:`/空白
//!   ——批 AL 起 `:` 划归租户段分隔符）
//! - `datasets`：逗号分隔 dataset 名（白名单字符集 [A-Za-z0-9_-]，与
//!   rena-fuseki dbName 白名单一致）或 `*`（全部）；**批 CE（P3 #11
//!   回拉② Action 级 ACL）**：条目可带 `@ActionLocal` 后缀
//!   （`demo@UpdateChapterWordCount` / `demo@*` 任意 action）——
//!   action 限定条目**只**参与 action 级判定（`authorize_action`），
//!   不授予 dataset 级 op 权限（scoped 语义——fail-closed 不意外放权）
//! - `perms`：`r`（只读）| `rw`（读+写）| `rwa`（读+写+管理）——末段
//!   精确匹配三值之一，其余 fail-fast；**批 CE**：`w` 为 `rw` 的别名
//!   （action 级规则惯用形态 `user=ds@Action,w`——写档单字简写）
//!
//! 例：`alice=demo,rw`（default 租户）/ `bob=*,r` / `*=public,r`
//! （前缀通配不支持——`*` 仅整段通配）/ 批 AL：`t1:alice=demo,rw`（t1
//! 租户）/ `*:alice=demo,r`（任意租户的 alice）/ `t1:*=demo,rw`（t1
//! 租户任意用户）。两段/三段行可混装（default 租户行与显式租户行共存）。
//! 批 CE：`alice=demo@Update,rw`（alice 在 demo 库仅可提交 Update 这一
//! action——见 `authorize_action` 裁决语义）。

use rena_fuseki::auth::{AclPolicy, Op, DEFAULT_TENANT};
use std::collections::HashSet;

/// dataset 名白名单（与 rena-fuseki routes.rs dbName 白名单一致——ACL 面
/// 不放宽也不收紧，双面对齐防规则名歧义）；租户名同字符集（ADR-AL2）
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// from_rules 编程构造面元组形态（clippy type_complexity 收口——四元组
/// (tenant, user, datasets, perm)，None = `*` 通配，批 AL ADR-AL2）
pub type AclRuleTuple = (Option<String>, Option<String>, Option<HashSet<String>>, Op);

/// 批 CE（P3 #11 回拉②）：dataset 条目——可携带 action 限定（`ds@ActionLocal`）。
/// `action = Some(local)` 的条目**只**参与 action 级判定（`authorize_action`），
/// 不授予 dataset 级 op 权限（scoped 语义——fail-closed 不意外放权）；
/// `action = Some("*")` = 该库任意 action
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DsEntry {
    name: String,
    /// None = dataset 级条目；Some(local)/Some("*") = action 级条目
    action: Option<String>,
}

/// 单条授权规则（tenant/user/dataset 侧 Option<None> = `*` 通配）
#[derive(Debug, Clone)]
struct Rule {
    /// None = `*`（任意租户，批 AL ADR-AL2）
    tenant: Option<String>,
    /// None = `*`（任意已认证用户）
    user: Option<String>,
    /// None = `*`（全部 dataset）；数据集条目集（空集不可能——parse 拒空）；
    /// 批 CE：条目可带 action 限定（`ds@ActionLocal`）
    datasets: Option<HashSet<DsEntry>>,
    /// 授权上限档（偏序 Read < Write < Admin）
    perm: Op,
}

/// dataset 级 ACL 规则表（编程构造 = from_rules；文件装配 = parse）
#[derive(Debug, Clone, Default)]
pub struct DatasetAcl {
    rules: Vec<Rule>,
}

impl DatasetAcl {
    /// 编程构造（规则表顺序无语义——并集授权）。批 AL（ADR-AL2）：四元组
    /// (tenant, user, datasets, perm)——None = `*` 通配。批 CE：编程面条目
    /// 恒 dataset 级（action 限定条目经文件语法 `ds@Action` 声明——编程面
    /// 需要时用 parse 单行构造）
    pub fn from_rules(rules: Vec<AclRuleTuple>) -> Self {
        Self {
            rules: rules
                .into_iter()
                .map(|(tenant, user, datasets, perm)| Rule {
                    tenant,
                    user,
                    datasets: datasets.map(|set| {
                        set.into_iter()
                            .map(|name| DsEntry { name, action: None })
                            .collect()
                    }),
                    perm,
                })
                .collect(),
        }
    }

    /// 文本规则表解析（`--acl-file` 内容；任一行非法 → Err 整体拒装载
    /// ——fail-fast，不静默跳行）
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut rules = Vec::new();
        for (i, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            rules.push(parse_rule(line).map_err(|e| format!("第 {} 行：{}", i + 1, e))?);
        }
        Ok(Self { rules })
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }
}

/// 单行解析：`[tenant:]user=datasets,perms`（perms = 末段精确匹配）。
/// 批 AL（ADR-AL2）：左侧含 `:` = 三段（租户:用户），否则 = 两段
/// （default 租户）——用户名禁 `:`（划归租户分隔符，歧义收口）
fn parse_rule(line: &str) -> Result<Rule, String> {
    let Some((user_part, rest)) = line.split_once('=') else {
        return Err(format!("缺 '=' 分隔（收到 {line:?}）"));
    };
    let user_part = user_part.trim();
    // 批 AL（ADR-AL2）：可选租户前缀段——缺省 default、`*` 通配任意租户
    let (tenant_part, user_name) = match user_part.split_once(':') {
        Some((t, u)) => (t.trim(), u.trim()),
        None => (DEFAULT_TENANT, user_part),
    };
    let tenant = if tenant_part == "*" {
        None
    } else {
        if !valid_name(tenant_part) {
            return Err(format!(
                "租户名非法（白名单 [A-Za-z0-9_-] 非空）：{tenant_part:?}"
            ));
        }
        Some(tenant_part.to_string())
    };
    let user = if user_name == "*" {
        None
    } else {
        if user_name.is_empty()
            || user_name.contains(',')
            || user_name.contains(':')
            || user_name.chars().any(char::is_whitespace)
        {
            return Err(format!("用户名非法（空/含 ',' ':' 或空白）：{user_name:?}"));
        }
        Some(user_name.to_string())
    };
    // perms = 末段（dataset 集可含逗号）；右侧至少两段
    let Some((ds_part, perm_part)) = rest.rsplit_once(',') else {
        return Err(format!(
            "缺 perms 段（形态 [tenant:]user=<datasets>,<r|rw|rwa>，收到 {line:?}）"
        ));
    };
    let perm = match perm_part.trim() {
        "r" => Op::Read,
        "rw" => Op::Write,
        "rwa" => Op::Admin,
        // 批 CE（P3 #11 回拉②）：`w` = `rw` 别名（action 级规则惯用形态
        // `user=ds@Action,w` 的单字简写）
        "w" => Op::Write,
        other => {
            return Err(format!("perms 非法（{other:?}；合法 r|rw|rwa|w）"));
        }
    };
    let ds_part = ds_part.trim();
    let datasets = if ds_part == "*" {
        None
    } else {
        let mut set: HashSet<DsEntry> = HashSet::new();
        for entry in ds_part.split(',').map(str::trim) {
            // 批 CE：`ds@ActionLocal` action 限定条目（`@*` = 任意 action）
            let (name, action) = match entry.split_once('@') {
                Some((d, a)) => {
                    let a = a.trim();
                    if a.is_empty() {
                        return Err(format!(
                            "action 限定段为空（形态 ds@ActionLocal，收到 {entry:?}）"
                        ));
                    }
                    if a != "*" && !valid_name(a) {
                        return Err(format!(
                            "action 本地名非法（白名单 [A-Za-z0-9_-] 或 *）：{a:?}"
                        ));
                    }
                    (d.trim(), Some(a.to_string()))
                }
                None => (entry, None),
            };
            if !valid_name(name) {
                return Err(format!(
                    "dataset 集非法（空/含白名单外字符 [A-Za-z0-9_-] 外形态）：{ds_part:?}"
                ));
            }
            set.insert(DsEntry {
                name: name.to_string(),
                action,
            });
        }
        if set.is_empty() {
            return Err(format!("dataset 集非法（空集）：{ds_part:?}"));
        }
        Some(set)
    };
    Ok(Rule {
        tenant,
        user,
        datasets,
        perm,
    })
}

impl AclPolicy for DatasetAcl {
    /// 并集授权 + fail-closed：任一 (tenant 匹配 ∧ user 匹配 ∧ dataset
    /// 匹配 ∧ perm ≥ op) 规则命中即 true；无命中 = false。
    /// 批 AL（ADR-AL2）：tenant 进匹配键——无租户段规则只落 default 租户。
    /// 批 CE（P3 #11 回拉②）：action 限定条目（`ds@Action`）**不**参与
    /// dataset 级 op 判定（scoped 语义——action 权限不升格为库级写权限）
    fn authorize(&self, tenant: &str, user: &str, dataset: &str, op: Op) -> bool {
        self.rules.iter().any(|r| {
            let t_hit = r.tenant.as_deref().is_none_or(|t| t == tenant);
            let u_hit = r.user.as_deref().is_none_or(|u| u == user);
            let ds_hit = r
                .datasets
                .as_ref()
                .is_none_or(|set| set.iter().any(|e| e.action.is_none() && e.name == dataset));
            t_hit && u_hit && ds_hit && r.perm >= op
        })
    }

    /// 批 CE（P3 #11 回拉②）：action 级授权判定——
    /// **该 (tenant, user, ds) 下存在任何 action 级规则**（`ds@Action` 条目）
    /// → 必须命中一条覆盖该 action 且 perm ≥ op 的规则，否则拒（fail-closed）；
    /// **无 action 级规则** → 放行到 op 档判定（`authorize` 原语义——零退化
    /// 硬前提：既有部署无 `@` 条目时行为逐字不变）。
    /// `ds@*` 通配条目覆盖任意 action 本地名。
    fn authorize_action(
        &self,
        tenant: &str,
        user: &str,
        dataset: &str,
        action_local: &str,
        op: Op,
    ) -> bool {
        let scoped: Vec<&Rule> =
            self.rules
                .iter()
                .filter(|r| {
                    let t_hit = r.tenant.as_deref().is_none_or(|t| t == tenant);
                    let u_hit = r.user.as_deref().is_none_or(|u| u == user);
                    let has_scoped_entry = r.datasets.as_ref().is_some_and(|set| {
                        set.iter().any(|e| e.action.is_some() && e.name == dataset)
                    });
                    t_hit && u_hit && has_scoped_entry
                })
                .collect();
        if scoped.is_empty() {
            return self.authorize(tenant, user, dataset, op);
        }
        scoped.iter().any(|r| {
            r.datasets.as_ref().is_some_and(|set| {
                set.iter().any(|e| {
                    e.name == dataset
                        && e.action
                            .as_deref()
                            .is_some_and(|a| a == "*" || a == action_local)
                })
            }) && r.perm >= op
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MAI3：行语法全形态（注释/空行/通配两侧/多 dataset/三档 perms——
    /// 批 AL：default 租户语义零退化）+ 批 AL 租户段全形态
    #[test]
    fn parse_cases() {
        let acl = DatasetAcl::parse(
            "# 注释\n\
             \n\
             alice=demo,rw\n\
             bob=*,r\n\
             *=public,r\n\
             carol=ds1,ds2,rwa\n",
        )
        .expect("合法规则表");
        assert_eq!(acl.len(), 4);
        // alice（default 租户）：demo 读写、他库拒
        assert!(acl.authorize("default", "alice", "demo", Op::Read));
        assert!(acl.authorize("default", "alice", "demo", Op::Write));
        assert!(!acl.authorize("default", "alice", "demo", Op::Admin));
        assert!(
            !acl.authorize("default", "alice", "other", Op::Read),
            "fail-closed"
        );
        // bob：全部只读
        assert!(acl.authorize("default", "bob", "any-ds", Op::Read));
        assert!(!acl.authorize("default", "bob", "any-ds", Op::Write));
        // 通配用户：public 读
        assert!(acl.authorize("default", "whoever", "public", Op::Read));
        assert!(!acl.authorize("default", "whoever", "public", Op::Write));
        // carol：ds1/ds2 全三档
        assert!(acl.authorize("default", "carol", "ds1", Op::Admin));
        assert!(acl.authorize("default", "carol", "ds2", Op::Write));
        assert!(
            !acl.authorize("default", "carol", "ds3", Op::Read),
            "fail-closed"
        );
        // 未匹配用户（无 * 规则命中）
        assert!(
            !acl.authorize("default", "eve", "demo", Op::Read),
            "fail-closed"
        );
        // 批 AL：无租户段规则只在 default 租户命中——他租户同名用户拒
        assert!(
            !acl.authorize("t1", "alice", "demo", Op::Read),
            "跨租户隔离"
        );
        // 空表 = 全拒（fail-closed 铁律）
        let empty = DatasetAcl::parse("# 只有注释\n").unwrap();
        assert!(!empty.authorize("default", "a", "b", Op::Read));
    }

    /// 批 AL（ADR-AL2）单元：租户段全形态——精确租户 / `*` 通配租户 /
    /// 租户段任意用户 / 混装两段三段行
    #[test]
    fn parse_tenant_forms() {
        let acl = DatasetAcl::parse(
            "# 混装两段/三段\n\
             t1:alice=demo,rw\n\
             *:bob=demo,r\n\
             t2:*=demo,rw\n\
             alice=other,r\n",
        )
        .expect("合法规则表");
        assert_eq!(acl.len(), 4);
        // t1:alice——仅 t1 租户命中（t2:* 是任意**用户**通配，租户段不跨）
        assert!(acl.authorize("t1", "alice", "demo", Op::Write));
        assert!(
            !acl.authorize("t3", "alice", "demo", Op::Write),
            "租户不匹配（t3 无任何规则）"
        );
        // t2:* 覆盖 t2 租户任意用户——含同名 alice（租户内用户通配语义）
        assert!(acl.authorize("t2", "alice", "demo", Op::Write));
        // *:bob——任意租户的 bob
        assert!(acl.authorize("t9", "bob", "demo", Op::Read));
        assert!(!acl.authorize("t9", "bob", "demo", Op::Write));
        // t2:*——t2 租户任意用户
        assert!(acl.authorize("t2", "whoever", "demo", Op::Write));
        assert!(!acl.authorize("t1", "whoever", "demo", Op::Write));
        // 两段行 alice=other——default 租户 alice 只在 other 库读
        assert!(acl.authorize("default", "alice", "other", Op::Read));
        assert!(
            !acl.authorize("default", "alice", "demo", Op::Read),
            "两段行不越租户/库"
        );
        // fail-closed：t1 租户 alice 在 other 库无规则
        assert!(!acl.authorize("t1", "alice", "other", Op::Read));
    }

    /// MAI4：非法行 fail-fast（缺段/未知 perms/非法 dataset 名/非法用户名/
    /// 批 AL：非法租户名/用户名含冒号）
    #[test]
    fn parse_rejects() {
        for bad in [
            "alice",            // 缺 =
            "alice=demo",       // 缺 perms
            "alice=demo,rx",    // 未知 perms
            "alice=de mo,r",    // dataset 含空格
            "ali,ce=demo,r",    // 用户名含逗号
            "alice=demo/a,r",   // dataset 白名单外字符
            "alice=,r",         // 空 dataset 段
            "=demo,r",          // 空用户名
            "t 1:alice=demo,r", // 批 AL：租户名含空格
            "t/1:alice=demo,r", // 批 AL：租户名白名单外字符
            ":alice=demo,r",    // 批 AL：空租户段
            "a:b:c=demo,r",     // 批 AL：用户名含 ':'（租户:用户:冒号段拒）
        ] {
            assert!(DatasetAcl::parse(bad).is_err(), "须拒：{bad:?}");
        }
    }

    /// MAI5：编程构造面（from_rules）与 parse 同口径（批 AL：四元组）
    #[test]
    fn from_rules_authorize() {
        let acl = DatasetAcl::from_rules(vec![
            (None, None, None, Op::Admin), // *:* =*,rwa
        ]);
        assert!(acl.authorize("any-tenant", "anyone", "anyds", Op::Admin));
        let acl = DatasetAcl::from_rules(vec![(
            Some("default".into()),
            Some("u".into()),
            None,
            Op::Read,
        )]);
        assert!(acl.authorize("default", "u", "x", Op::Read));
        assert!(!acl.authorize("default", "u", "x", Op::Write));
        assert!(!acl.authorize("t1", "u", "x", Op::Read), "租户不匹配");
    }
}
