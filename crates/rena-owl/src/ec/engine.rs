//! Event Calculus 区间物化引擎（批 BS，ADR-BS1~BS5；P2 路线图 #14 Event 面核心）。
//!
//! ## 形态裁决（ADR-BS1：Rust 原生区间物化，不以 SRL 规则库表达 EC 公理）
//!
//! 区间配对（排序 → 起始/终止点配对 → 合并）是过程式算法；经典 EC 公理
//! （initiates 开区间 / terminates 关区间 / initially 从 T0 开 / 惯性保持）被
//! 区间配对算法**完整覆盖**——区间物化即 EC 公理的算法化编译，语义等价而
//! 实现形态不同。用户领域级 EC 扩展规则仍可用 SRL 引擎表达（分层 NOT 在册）。
//!
//! ## 语义要点（spec §2.2 / 语义红线）
//!
//! - 区间半开 `[start, end)`；同刻 init+term 同 fluent → **terminates 优先**
//!   （该瞬时不成立——init 位被 term 位淹没，与事件字典序无关的确定结果）；
//!   active 重复 initiates / inactive terminates = no-op；
//! - initially = `TIME_MIN`（i128::MIN）虚拟事件（ADR-BS5，RTEC psf.prolog:43 先例）；
//! - 事件按 `(TimeKey, event 字典序)` 排序——本实现按 `(TimeKey, fluent 索引)`
//!   聚合遍历：不同 fluent 的动作互不影响，结果与事件顺序无关（强于字典序
//!   排序的确定性保证）；
//! - 时间支持 `xsd:dateTime`（归一 epoch micros，无时区 = UTC，批 Q2 口径）与
//!   数值（integer → i128 原值；decimal → f64 全序位编码）两类（ADR-BS2）；
//!   其他 datatype → 构建 Err 指认（诚实边界：自定义叙事时间用数值轴承载）；
//! - 事件缺 happensAt / 被引用 fluent 缺三谓语完整声明 → 构建 Err（fail-closed
//!   不静默）；fluent 节点无任何 initiates/terminates/initially 引用则无需声明；
//! - fluent 两形态归一：fluent 节点（IRI/bnode）引用 + 内联 bnode 快照——统一
//!   归一为 `(fluentOf, prop, value)` 命题键（同一 bnode 共享 = 同一 fluent）；
//! - `to_quads`：fresh bnode（确定性命名 `_:eciv{n}`，按 fluent 索引 × 区间序）
//!   五谓语；开区间省 `ec:holdsTo`，initially 起点（TIME_MIN）省 `ec:holdsFrom`
//!   （-∞ 与 +∞ 对称省略——roundtrip 通道再构建以缺省端还原）。
//!
//! ## 双输入形态（roundtrip 通道）
//!
//! `from_quads` 接受两种**互斥**形态（混合 → Err fail-closed）：
//! 1. 事件声明形态（输入含 happensAt/initiates/terminates/initially 任一谓语）
//!    → 配对算法物化；无引用的三谓语声明静默（不激活）；
//! 2. 区间实体形态（输入无任何事件声明谓语且存在 fluent 声明——即 `to_quads`
//!    输出的可重入通道，OWL-101 roundtrip 锁）→ 所有三谓语齐全的声明节点 =
//!    区间实体（缺 holdsFrom = -∞、缺 holdsTo = +∞）。
//!
//! 已知边界（如实标注）：区间排序键跨 datatype 族（dateTime vs 数值）无语义
//! 可比性——同 fluent 混族构建期拒绝；跨 fluent 混族仅保证全局遍历确定性
//! （区间按 fluent 独立配对，互不影响）。decimal 排序键 = f64 位编码（f64
//! 精度域，spec ADR-BS2 裁决）。

use crate::error::ReasonerError;
use rena_rdf::datetime::DateTime;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::{BTreeMap, HashMap};

use super::vocab::{
    EC_FLUENT_OF, EC_HAPPENS_AT, EC_HOLDS_FROM, EC_HOLDS_TO, EC_INITIALLY, EC_INITIATES, EC_PROP,
    EC_TERMINATES, EC_VALUE, XSD_DATETIME, XSD_DECIMAL, XSD_INTEGER,
};

/// 时间排序键（ADR-BS2）：dateTime → epoch micros（i64 域入 i128）；
/// integer → i128 原值；decimal → f64 全序位编码
pub type TimeKey = i128;

/// 区间下界哨兵：initially 虚拟事件时刻 = -∞（to_quads 省略 holdsFrom）
pub const TIME_MIN: TimeKey = i128::MIN;

/// 命题键：`(fluentOf 主体, prop, value)` 三 Term（spec §2.2 FluentKey）
pub type FluentKey = (Term, Term, Term);

/// 时间值族（ADR-BS2 三支持面；序列化/roundtrip 通道携带）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeKind {
    DateTime,
    Integer,
    Decimal,
}

/// 动作位标志：INIT = 开区间意图（initially/initiates）；TERM = 关区间意图
const ACT_INIT: u8 = 0b01;
const ACT_TERM: u8 = 0b10;

/// Event Calculus 区间物化索引（spec §2.2 核心结构）
#[derive(Debug, Clone, Default)]
pub struct EventCalculus {
    /// 命题键（首见序；to_quads 的 `_:eciv{n}` 命名基准）
    fluents: Vec<FluentKey>,
    index: HashMap<FluentKey, usize>,
    /// 每 fluent 的 maximal intervals：`[start, end)`，start 升序不重叠；
    /// end = None 开区间（+∞）
    intervals: Vec<Vec<(TimeKey, Option<TimeKey>)>>,
    /// 事件时间表（happenedBefore 用）：事件 term → 时刻
    event_times: HashMap<Term, TimeKey>,
    /// 每 fluent 的时间族（to_quads/JSON 序列化通道；initially-only 缺省 DateTime）
    kinds: Vec<TimeKind>,
    /// 时间族显式确认位（intern 缺省 DateTime 可被首个显式事件族覆盖）
    kind_confirmed: Vec<bool>,
}

/// fluent 声明聚合（扫描中间态）：节点 → 三谓语 + 区间端点（区间实体形态）
#[derive(Debug, Default, Clone)]
struct FluentDecl {
    s: Option<Term>,
    p: Option<Term>,
    v: Option<Term>,
    holds_from: Option<(TimeKey, TimeKind)>,
    holds_to: Option<(TimeKey, TimeKind)>,
}

/// 时间字面量解析（ADR-BS2 单源：引擎构建 / fuseki 函数参数共用）。
/// dateTime（无时区 = UTC）→ epoch micros；integer → i128；decimal → f64
/// 位编码。其他 datatype / 非字面量 → Err 指认（fail-closed）。
pub fn parse_time_literal(t: &Term) -> Result<(TimeKey, TimeKind), ReasonerError> {
    let Term::Literal(l) = t else {
        return Err(ReasonerError::EcBuild(format!(
            "时间值须为字面量（dateTime/integer/decimal），得 {t:?}"
        )));
    };
    if l.lang.is_some() || l.dir.is_some() {
        return Err(ReasonerError::EcBuild(
            "时间字面量不容许语言标签/base direction".to_string(),
        ));
    }
    let dt = l
        .datatype
        .as_ref()
        .map(|d| d.0.as_str())
        .unwrap_or_default();
    match dt {
        XSD_DATETIME => match DateTime::parse(&l.lexical) {
            Some(d) => Ok((d.to_epoch_micros() as TimeKey, TimeKind::DateTime)),
            None => Err(ReasonerError::EcBuild(format!(
                "xsd:dateTime 词法非法：{:?}",
                l.lexical
            ))),
        },
        XSD_INTEGER => l
            .lexical
            .parse::<i128>()
            .map(|v| (v, TimeKind::Integer))
            .map_err(|_| ReasonerError::EcBuild(format!("xsd:integer 词法非法：{:?}", l.lexical))),
        XSD_DECIMAL => l
            .lexical
            .parse::<f64>()
            .map(|f| (f64_key(f), TimeKind::Decimal))
            .map_err(|_| ReasonerError::EcBuild(format!("xsd:decimal 词法非法：{:?}", l.lexical))),
        other => Err(ReasonerError::EcBuild(format!(
            "不支持的时间 datatype（ADR-BS2 仅 dateTime/integer/decimal）：{other}"
        ))),
    }
}

/// f64 → i128 全序位编码（decimal 排序键；双射可逆——`key_to_f64`）
pub fn f64_key(x: f64) -> TimeKey {
    let b = x.to_bits();
    // 负数（符号位 1）按位取反得递增序；非负置最高位保持递增且整体在正数之后
    let k = if b >> 63 == 1 { !b } else { b ^ (1u64 << 63) };
    k as TimeKey
}

/// `f64_key` 之逆（to_quads decimal 端点词化）
pub fn key_to_f64(k: TimeKey) -> f64 {
    let b = k as u64;
    let bits = if b >> 63 == 1 { b ^ (1u64 << 63) } else { !b };
    f64::from_bits(bits)
}

/// 时间键 → 词法（to_quads / JSON 端点单源；各族往返闭环由 from_quads 保）
pub fn time_lexical(kind: TimeKind, key: TimeKey) -> String {
    match kind {
        TimeKind::DateTime => datetime_lexical(key),
        TimeKind::Integer => key.to_string(),
        // Rust f64 Display 不用科学计数法（完整十进制）——parse::<f64> 闭环
        TimeKind::Decimal => format!("{}", key_to_f64(key)),
    }
}

/// epoch micros → xsd:dateTime 词法（UTC Z 形态；微秒整零省小数段）。
/// dateTime 族 key 恒源自 `to_epoch_micros`（i64 域）；防御性钳制不 panic。
fn datetime_lexical(key: TimeKey) -> String {
    let m = key.clamp(i64::MIN as TimeKey, i64::MAX as TimeKey) as i64;
    let days = m.div_euclid(86_400_000_000);
    let rem = m.rem_euclid(86_400_000_000);
    let (y, mo, d) = civil_from_days(days);
    let h = rem / 3_600_000_000;
    let mi = (rem % 3_600_000_000) / 60_000_000;
    let sec_us = rem % 60_000_000;
    let sec = sec_us / 1_000_000;
    let us = sec_us % 1_000_000;
    // 年份词法：负年（公元前）符号 + ≥4 位数字（rena-rdf parse 口径）
    let year = if y < 0 {
        format!("-{:05}", -(y as i64))
    } else {
        format!("{y:04}")
    };
    if us == 0 {
        format!("{year}-{mo:02}-{d:02}T{h:02}:{mi:02}:{sec:02}Z")
    } else {
        format!("{year}-{mo:02}-{d:02}T{h:02}:{mi:02}:{sec:02}.{us:06}Z")
    }
}

/// 儒略日 → 公历（Howard Hinnant civil_from_days；rena-rdf datetime.rs 同源算法）
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y } as i32, m, d)
}

impl EventCalculus {
    /// 从事件声明（或区间实体）quads 构建（双形态互斥，见模块注释）。
    /// quads 的图位（g）忽略——EC 数据面由调用方圈定（fuseki 默认图或指定图）。
    pub fn from_quads(quads: &[Quad]) -> Result<Self, ReasonerError> {
        Self::from_quads_checked(quads, &mut || Ok(()))
    }

    /// 构建同一EC语义，并允许调用方在真实扫描、配对及排序阶段取消。
    /// 不依赖运行时或HTTP错误；原入口委托无错回调，保持既有调用语义。
    pub fn from_quads_checked(
        quads: &[Quad],
        checkpoint: &mut impl FnMut() -> Result<(), ReasonerError>,
    ) -> Result<Self, ReasonerError> {
        checkpoint()?;
        let mut event_times: HashMap<Term, TimeKey> = HashMap::new();
        let mut event_kinds: HashMap<Term, TimeKind> = HashMap::new();
        let mut initiations: Vec<(Term, Term)> = Vec::new();
        let mut terminations: Vec<(Term, Term)> = Vec::new();
        let mut initiallys: Vec<Term> = Vec::new();
        let mut decls: HashMap<Term, FluentDecl> = HashMap::new();
        let mut has_event_decls = false;

        for q in quads {
            checkpoint()?;
            match q.p.0.as_str() {
                EC_HAPPENS_AT => {
                    has_event_decls = true;
                    let (t, k) = parse_time_literal(&q.o)?;
                    match event_times.insert(q.s.clone(), t) {
                        Some(prev) if prev != t => {
                            return Err(ReasonerError::EcBuild(format!(
                                "事件 {:?} 有多个不同 ec:happensAt 时间（歧义 fail-closed）",
                                q.s
                            )));
                        }
                        _ => {
                            event_kinds.insert(q.s.clone(), k);
                        }
                    }
                }
                EC_INITIATES => {
                    has_event_decls = true;
                    initiations.push((q.s.clone(), q.o.clone()));
                }
                EC_TERMINATES => {
                    has_event_decls = true;
                    terminations.push((q.s.clone(), q.o.clone()));
                }
                EC_INITIALLY => {
                    has_event_decls = true;
                    initiallys.push(q.s.clone());
                }
                EC_FLUENT_OF => {
                    let d = decls.entry(q.s.clone()).or_default();
                    set_unique(&mut d.s, q.o.clone(), &q.s, "ec:fluentOf")?;
                }
                EC_PROP => {
                    if !matches!(q.o, Term::NamedNode(_)) {
                        return Err(ReasonerError::EcBuild(format!(
                            "ec:prop 宾语须为 IRI（fluent {:?}），得 {:?}",
                            q.s, q.o
                        )));
                    }
                    let d = decls.entry(q.s.clone()).or_default();
                    set_unique(&mut d.p, q.o.clone(), &q.s, "ec:prop")?;
                }
                EC_VALUE => {
                    let d = decls.entry(q.s.clone()).or_default();
                    set_unique(&mut d.v, q.o.clone(), &q.s, "ec:value")?;
                }
                EC_HOLDS_FROM => {
                    let (t, k) = parse_time_literal(&q.o)?;
                    let d = decls.entry(q.s.clone()).or_default();
                    set_unique_opt(&mut d.holds_from, (t, k), &q.s, "ec:holdsFrom")?;
                }
                EC_HOLDS_TO => {
                    let (t, k) = parse_time_literal(&q.o)?;
                    let d = decls.entry(q.s.clone()).or_default();
                    set_unique_opt(&mut d.holds_to, (t, k), &q.s, "ec:holdsTo")?;
                }
                _ => {}
            }
        }

        // 形态判定：事件声明与区间实体（holdsFrom/holdsTo 出现）混合 → Err
        let mut has_interval_entities = false;
        for declaration in decls.values() {
            checkpoint()?;
            if declaration.holds_from.is_some() || declaration.holds_to.is_some() {
                has_interval_entities = true;
                break;
            }
        }
        if has_event_decls && has_interval_entities {
            return Err(ReasonerError::EcBuild(
                "事件声明与区间实体混合输入不支持（fail-closed——两种形态互斥）".to_string(),
            ));
        }

        if has_interval_entities || (!has_event_decls && !decls.is_empty()) {
            // 区间实体模式：所有三谓语齐全声明节点 = 区间实体
            return Self::from_interval_entities(decls, checkpoint);
        }
        if !has_event_decls {
            // 无 EC 数据：空索引（无 EC 数据 → 空 fluent 集，OWL-104）
            checkpoint()?;
            return Ok(Self::default());
        }

        // —— 事件声明模式：归一 + 校验 + 配对 ——
        let mut ec = Self {
            fluents: Vec::new(),
            index: HashMap::new(),
            intervals: Vec::new(),
            event_times,
            kinds: Vec::new(),
            kind_confirmed: Vec::new(),
        };
        // (TimeKey, fluent 索引) → 动作位聚合（同刻同 fluent 合并——term 淹没 init）
        let mut actions: BTreeMap<(TimeKey, usize), u8> = BTreeMap::new();

        for node in &initiallys {
            checkpoint()?;
            let key = resolve_fluent(&decls, node)?;
            let i = ec.intern(key);
            *actions.entry((TIME_MIN, i)).or_insert(0) |= ACT_INIT;
        }
        for (ev, node) in &initiations {
            checkpoint()?;
            let t = ec.require_event_time(ev)?;
            let key = resolve_fluent(&decls, node)?;
            let i = ec.intern(key);
            ec.note_kind(i, event_kinds[ev], node)?;
            *actions.entry((t, i)).or_insert(0) |= ACT_INIT;
        }
        for (ev, node) in &terminations {
            checkpoint()?;
            let t = ec.require_event_time(ev)?;
            let key = resolve_fluent(&decls, node)?;
            let i = ec.intern(key);
            ec.note_kind(i, event_kinds[ev], node)?;
            *actions.entry((t, i)).or_insert(0) |= ACT_TERM;
        }

        // 配对遍历（RTEC psf.prolog:154-159 直译）：per fluent open 状态机
        let mut active: Vec<bool> = vec![false; ec.fluents.len()];
        let mut open_start: Vec<TimeKey> = vec![TIME_MIN; ec.fluents.len()];
        for ((t, f), flags) in actions {
            checkpoint()?;
            if flags & ACT_TERM != 0 {
                if active[f] {
                    // 同刻 init 位被 term 位淹没（terminates 优先 = 该瞬时不成立）
                    if open_start[f] < t {
                        ec.intervals[f].push((open_start[f], Some(t)));
                    }
                    active[f] = false;
                }
            } else if flags & ACT_INIT != 0 && !active[f] {
                open_start[f] = t;
                active[f] = true;
            }
        }
        // 收尾：仍 open → 开区间（+∞）
        for f in 0..ec.fluents.len() {
            checkpoint()?;
            if active[f] {
                ec.intervals[f].push((open_start[f], None));
            }
        }
        checkpoint()?;
        Ok(ec)
    }

    /// 区间实体模式构建（to_quads 输出的重入通道；OWL-101 roundtrip）。
    /// 实体按节点字典序遍历（HashMap 无序 → 排序后首见序确定，
    /// `_:eciv{n}` 命名确定性保持）
    fn from_interval_entities(
        decls: HashMap<Term, FluentDecl>,
        checkpoint: &mut impl FnMut() -> Result<(), ReasonerError>,
    ) -> Result<Self, ReasonerError> {
        let mut ec = Self::default();
        // Incremental ordered insertion avoids an uninterruptible full sort.
        let mut entries: BTreeMap<&Term, &FluentDecl> = BTreeMap::new();
        for (node, declaration) in &decls {
            checkpoint()?;
            entries.insert(node, declaration);
        }
        for (node, d) in entries {
            checkpoint()?;
            let (Some(s), Some(p), Some(v)) = (&d.s, &d.p, &d.v) else {
                return Err(ReasonerError::EcBuild(format!(
                    "区间实体 {node:?} 声明不完整（fluentOf/prop/value 须齐全）"
                )));
            };
            let key = (s.clone(), p.clone(), v.clone());
            let i = ec.intern(key);
            let start = d.holds_from.map(|(t, _)| t).unwrap_or(TIME_MIN);
            let end = d.holds_to.map(|(t, _)| t);
            if let Some(e) = end {
                if e <= start {
                    return Err(ReasonerError::EcBuild(format!(
                        "区间实体 {node:?} 空区间或负区间：[{start}, {e})"
                    )));
                }
            }
            // 时间族：有词法端点取其族（混族拒绝）；全无限保留缺省 DateTime
            match (d.holds_from.map(|(_, k)| k), d.holds_to.map(|(_, k)| k)) {
                (Some(a), Some(b)) if a != b => {
                    return Err(ReasonerError::EcBuild(format!(
                        "区间实体 {node:?} 端点时间 datatype 混族：{a:?} vs {b:?}"
                    )));
                }
                (Some(k), _) | (_, Some(k)) => ec.note_kind(i, k, node)?,
                (None, None) => {}
            }
            ec.intervals[i].push((start, end));
        }
        // 合并排序 + 重叠校验（重叠破坏 holds_at 二分正确性——fail-closed）
        for ivs in &mut ec.intervals {
            checkpoint()?;
            let mut ordered = BTreeMap::new();
            for (index, interval) in ivs.iter().copied().enumerate() {
                checkpoint()?;
                ordered.insert((interval.0, index), interval);
            }
            for (slot, (_, interval)) in ivs.iter_mut().zip(ordered) {
                checkpoint()?;
                *slot = interval;
            }
            for w in ivs.windows(2) {
                checkpoint()?;
                let overlap = match w[0].1 {
                    None => true,
                    Some(e) => e > w[1].0,
                };
                if overlap {
                    return Err(ReasonerError::EcBuild(
                        "区间实体重叠（maximal intervals 不容许重叠——fail-closed）".to_string(),
                    ));
                }
            }
        }
        checkpoint()?;
        Ok(ec)
    }

    /// 命题键入表（首见序；重复键归一）
    fn intern(&mut self, key: FluentKey) -> usize {
        if let Some(&i) = self.index.get(&key) {
            return i;
        }
        let i = self.fluents.len();
        self.fluents.push(key.clone());
        self.index.insert(key, i);
        self.intervals.push(Vec::new());
        self.kinds.push(TimeKind::DateTime); // 缺省（initially-only / 全无限）
        self.kind_confirmed.push(false);
        i
    }

    /// 事件缺 happensAt → Err 指认（fail-closed）
    fn require_event_time(&self, ev: &Term) -> Result<TimeKey, ReasonerError> {
        self.event_times
            .get(ev)
            .copied()
            .ok_or_else(|| ReasonerError::EcBuild(format!("事件 {ev:?} 缺 ec:happensAt 声明")))
    }

    /// fluent 时间族记录（混族拒绝——同 fluent 事件/端点时间 datatype 须一致）。
    /// 首个显式族可覆盖 intern 的 DateTime 缺省；此后异族 → Err
    fn note_kind(&mut self, i: usize, k: TimeKind, node: &Term) -> Result<(), ReasonerError> {
        if !self.kind_confirmed[i] {
            self.kind_confirmed[i] = true;
            self.kinds[i] = k;
            return Ok(());
        }
        if self.kinds[i] == k {
            Ok(())
        } else {
            Err(ReasonerError::EcBuild(format!(
                "fluent {node:?} 事件时间 datatype 混族（同 fluent 须单一时间族）"
            )))
        }
    }

    /// `holdsAt(fluent, t)`：区间内二分判定（半开 [start, end)）。
    /// 未声明/无区间 fluent = 恒不成立（false，非错误）
    pub fn holds_at(&self, key: &FluentKey, t: TimeKey) -> bool {
        let Some(&i) = self.index.get(key) else {
            return false;
        };
        let ivs = &self.intervals[i];
        // start 升序：找最后一个 start <= t 的区间，验 t < end
        let pos = ivs.partition_point(|(s, _)| *s <= t);
        if pos == 0 {
            return false;
        }
        match ivs[pos - 1].1 {
            Some(e) => t < e,
            None => true,
        }
    }

    /// fluent 的 maximal intervals（未声明 → 空切片 = 恒不成立）
    pub fn holds_for(&self, key: &FluentKey) -> &[(TimeKey, Option<TimeKey>)] {
        self.index
            .get(key)
            .map(|&i| self.intervals[i].as_slice())
            .unwrap_or(&[])
    }

    /// 事件时刻（happenedBefore 支撑；无 happensAt → None）
    pub fn event_time(&self, ev: &Term) -> Option<TimeKey> {
        self.event_times.get(ev).copied()
    }

    /// fluent 键全集（索引序——to_quads/JSON 端点遍历基准）
    pub fn fluents(&self) -> &[FluentKey] {
        &self.fluents
    }

    /// 按索引取区间（与 `fluents()` 平行；越界 = 空切片）
    pub fn intervals_of(&self, i: usize) -> &[(TimeKey, Option<TimeKey>)] {
        self.intervals.get(i).map(|v| v.as_slice()).unwrap_or(&[])
    }

    /// 按索引取时间族（与 `fluents()` 平行）
    pub fn kind_of(&self, i: usize) -> TimeKind {
        self.kinds[i]
    }

    /// 时间词化单源（JSON 端点消费；to_quads 同源）
    pub fn time_lexical(&self, i: usize, t: TimeKey) -> String {
        time_lexical(self.kind_of(i), t)
    }

    /// 区间实体三元组通道（ADR-BS4）：每区间一实体 `_:eciv{n}`（按 fluent
    /// 索引 × 区间 start 序确定性命名）+ 五谓语；开区间省 `ec:holdsTo`，
    /// initially 起点（TIME_MIN）省 `ec:holdsFrom`（-∞/+∞ 对称省略）。
    /// 输出可经 `from_quads` 区间实体模式重入（roundtrip，OWL-101）
    pub fn to_quads(&self, graph: Option<NamedNode>) -> Vec<Quad> {
        let mut out = Vec::new();
        let mut n = 0usize;
        for (i, (s, p, v)) in self.fluents.iter().enumerate() {
            for (start, end) in &self.intervals[i] {
                let bnode = Term::BlankNode(format!("eciv{n}"));
                n += 1;
                let q = |pred: &str, o: &Term| Quad {
                    g: graph.clone(),
                    s: bnode.clone(),
                    p: NamedNode::new(pred),
                    o: o.clone(),
                };
                out.push(q(EC_FLUENT_OF, s));
                out.push(q(EC_PROP, p));
                out.push(q(EC_VALUE, v));
                if *start != TIME_MIN {
                    out.push(q(
                        EC_HOLDS_FROM,
                        &Term::Literal(Literal {
                            lexical: self.time_lexical(i, *start),
                            datatype: Some(NamedNode::new(self.kind_dt(i))),
                            lang: None,
                            dir: None,
                        }),
                    ));
                }
                if let Some(e) = end {
                    out.push(q(
                        EC_HOLDS_TO,
                        &Term::Literal(Literal {
                            lexical: self.time_lexical(i, *e),
                            datatype: Some(NamedNode::new(self.kind_dt(i))),
                            lang: None,
                            dir: None,
                        }),
                    ));
                }
            }
        }
        out
    }

    /// 时间族 → datatype IRI（to_quads 字面量组装）
    fn kind_dt(&self, i: usize) -> &'static str {
        match self.kinds[i] {
            TimeKind::DateTime => XSD_DATETIME,
            TimeKind::Integer => XSD_INTEGER,
            TimeKind::Decimal => XSD_DECIMAL,
        }
    }
}

/// 声明唯一值设置：同节点同谓语多值（不同值）→ Err（歧义 fail-closed）；
/// 同值重复幂等
fn set_unique(
    slot: &mut Option<Term>,
    v: Term,
    node: &Term,
    pred: &str,
) -> Result<(), ReasonerError> {
    match slot {
        None => {
            *slot = Some(v);
            Ok(())
        }
        Some(prev) if *prev == v => Ok(()),
        Some(prev) => Err(ReasonerError::EcBuild(format!(
            "fluent 声明 {pred} 多值歧义（节点 {node:?}：{prev:?} vs {v:?}）"
        ))),
    }
}

/// set_unique 的 (TimeKey, TimeKind) 版（区间端点）
fn set_unique_opt(
    slot: &mut Option<(TimeKey, TimeKind)>,
    v: (TimeKey, TimeKind),
    node: &Term,
    pred: &str,
) -> Result<(), ReasonerError> {
    match slot {
        None => {
            *slot = Some(v);
            Ok(())
        }
        Some(prev) if *prev == v => Ok(()),
        Some(prev) => Err(ReasonerError::EcBuild(format!(
            "区间实体 {pred} 多值歧义（节点 {node:?}：{prev:?} vs {v:?}）"
        ))),
    }
}

/// 被引用 fluent 的三谓语声明解析（缺任一 → Err 指认，fail-closed）
fn resolve_fluent(
    decls: &HashMap<Term, FluentDecl>,
    node: &Term,
) -> Result<FluentKey, ReasonerError> {
    let d = decls.get(node).ok_or_else(|| {
        ReasonerError::EcBuild(format!(
            "fluent {node:?} 缺 ec:fluentOf/ec:prop/ec:value 声明（被引用的 fluent 须三谓语齐全）"
        ))
    })?;
    match (&d.s, &d.p, &d.v) {
        (Some(s), Some(p), Some(v)) => Ok((s.clone(), p.clone(), v.clone())),
        _ => Err(ReasonerError::EcBuild(format!(
            "fluent {node:?} 声明不完整（fluentOf/prop/value 须齐全）"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 覆盖:f64 位编码双射与全序（decimal 排序键基数）
    #[test]
    fn f64_key_bijection_and_order() {
        // 双射
        for x in [0.0f64, 1.0, -1.0, 0.5, -0.5, 1e300, -1e300, 42.75] {
            assert_eq!(key_to_f64(f64_key(x)), x, "{x} 位编码往返");
        }
        // 全序
        assert!(f64_key(-2.0) < f64_key(-1.0));
        assert!(f64_key(-1.0) < f64_key(-0.5));
        assert!(f64_key(-0.5) < f64_key(0.0));
        assert!(f64_key(0.0) < f64_key(0.5));
        assert!(f64_key(0.5) < f64_key(1.0));
        assert!(f64_key(1.0) < f64_key(2.0));
    }

    // 覆盖:dateTime 词化往返（含小数微秒 + 负年）
    #[test]
    fn datetime_lexical_roundtrip() {
        for lex in [
            "1970-01-01T00:00:00Z",
            "2026-01-01T12:30:45Z",
            "2026-01-01T12:30:45.500000Z",
            "0001-01-01T00:00:00Z",
        ] {
            let key = DateTime::parse(lex).unwrap().to_epoch_micros() as TimeKey;
            let out = datetime_lexical(key);
            let back = DateTime::parse(&out).unwrap().to_epoch_micros() as TimeKey;
            assert_eq!(key, back, "{lex} -> {out} 往返");
        }
    }

    // 覆盖:time_lexical integer/decimal 通道
    #[test]
    fn time_lexical_numeric() {
        assert_eq!(time_lexical(TimeKind::Integer, -42), "-42");
        let k = f64_key(0.25);
        assert_eq!(time_lexical(TimeKind::Decimal, k), "0.25");
    }
}
