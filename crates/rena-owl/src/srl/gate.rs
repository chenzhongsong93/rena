//! srt:（W3C SHACL 1.2 Rules 套件）停线门禁判定单源（批 S2 T8，ADR-S2-7；
//! rena-sparql compute_gate_12 / rena-shacl compute_gate 先例同构——判定抽纯
//! 函数放 src 内，runner 测试二进制外可及）。

/// 门禁判定三态（变异锁 conf_srl12_010 钉边界）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Pass,
    FailRaw,
    OverExempt,
}

impl Gate {
    pub fn is_pass(self) -> bool {
        self == Gate::Pass
    }
}

/// srt: 门禁计算纯函数（批 S2 T8 / ADR-S2-7：披露制收官转停线）——
/// raw ≥ 95.0 + 豁免 == 0（零豁免硬线对齐 RDF 1.2/双 1.2 先例；套件实测
/// 205/205 raw 100%/豁免 0，95% 留 10 条回归余量防套件升级扰动——复钉版
/// 须走豁免治理流程先例）。conf_srl12_009（CI `--ignored` 硬门禁）与变异锁
/// conf_srl12_010 共用同一判定源（深审 I-1 防「门禁删除/阈值放宽」变异先例）。
pub fn compute_gate_srl12(raw_pct: f64, exempted: usize) -> Gate {
    if exempted > 0 {
        return Gate::OverExempt;
    }
    if raw_pct < 95.0 {
        return Gate::FailRaw;
    }
    Gate::Pass
}
