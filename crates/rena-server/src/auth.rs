//! Basic 认证用户集（批 AB ADR-AB2，rena-server 首个真实模块）：
//! 实现 rena_fuseki::auth::AuthPolicy——RFC 7617 Basic 凭证校验。
//!
//! 安全面：base64 手写解码（零新依赖红线）；**常量时间比较**（xor 累积——
//! 防时序侧信道逐字节短路泄漏）；用户不存在与密码错误同响应（防用户枚举）。
//!
//! 批 AI（ADR-AI1）：argon2id 哈希凭证面（生产态）——`from_hashed_pairs`/
//! `with_hashed_pairs` 收 PHC 串（`$argon2id$v=19$m=...,t=...,p=...$盐$摘`），
//! 校验走 argon2 crate（RustCrypto 纯 Rust，default-features=false 只留
//! alloc+password-hash）。哈希参数 = argon2id 缺省 m=19456 KiB/t=2/p=1（PHC
//! 串自带参数即校验参数；装载期上限 m≤131072/t≤8/p≤4 防 DoS）；未知用户
//! 走**等时哨兵**（以首条哈希参数对固定口令做一次真实 argon2 运算——响应
//! 耗时形态与错密码一致，防枚举）。明文 from_pairs 保留（开发态，生产建议
//! --auth-file 哈希面——文档注记）。混合装载（--auth + --auth-file）支持：
//! 哈希优先于明文查表后各归各路径，哨兵仅哈希面成立（ADR-AI1 注记）。
//!
//! 批 AL（ADR-AL2）：租户维度——内部表键升 `(tenant, user)`。哈希对装载
//! 收三段 `(tenant, user, PHC)`（CLI `--auth-file` 行 `tenant:user:hash`，
//! 二段 `user:hash` 由 CLI 落 default 租户）；明文 `--auth` 形态**租户恒
//! default**（钉版：明文为开发态面，不扩三段语法）。Basic 头无租户字段 →
//! 同名多租户候选按**租户字典序**依次验密（确定性钉版；同名同密码时最小
//! 租户胜出）；`authenticate` 返回 `VerifiedUser {tenant, user}`。

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use rena_fuseki::auth::{
    AuthMcpProfile, AuthPolicy, AuthPrincipalKind, VerifiedUser, DEFAULT_TENANT,
};
use std::collections::{BTreeSet, HashMap};

/// Basic 认证用户集（批 AL：内部表 (tenant, user) → 凭证 双键）
#[derive(Debug, Clone, Default)]
pub struct BasicAuthUsers {
    /// 明文对（开发态，批 AB 既有；键 = (tenant, user)——from_pairs 恒 default）
    users: HashMap<(String, String), String>,
    /// argon2id PHC 串（生产态，批 AI ADR-AI1 + 批 AL 三段租户键）
    hashed: HashMap<(String, String), String>,
    /// 未知用户等时哨兵 PHC（首条哈希参数 + 固定盐/口令；None = 无哈希面）
    sentinel: Option<String>,
    /// 主体分类与 `/mcp` 上限档案表（键 = `(tenant, user)`；未配置 fail-closed `(AutonomousAgent, Agent)`）
    profiles: HashMap<(String, String), (AuthPrincipalKind, AuthMcpProfile)>,
    /// 主体 Mandatory RLS `(allow_markings, deny_markings)` 表（未配置皆空 Fail-Closed）
    markings: HashMap<(String, String), (BTreeSet<String>, BTreeSet<String>)>,
}

/// 装载期 PHC 参数上限（ADR-AI1：auth-file 属信任边界，但仍设上限防
/// 误配/毒文件的单请求巨参 DoS——超限 fail-fast 拒装载）
const PARAMS_LIMIT: (u32, u32, u32) = (131_072, 8, 4);

/// 租户名白名单（批 AL ADR-AL2：与 dataset 名白名单同源 [A-Za-z0-9_-]——
/// ACL 规则段语法共用同字符集，双面同口径防规则名歧义）
fn valid_tenant_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl BasicAuthUsers {
    /// 从 `user:pass` 形态列表构建（CLI `--auth` 装配面；开发态明文——
    /// 生产态建议 `--auth-file` 哈希面，ADR-AI1 注记）。
    /// 批 AL（ADR-AL2）：明文形态租户恒 default（钉版——不扩三段语法）
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        Self {
            users: pairs
                .iter()
                .map(|(u, p)| ((DEFAULT_TENANT.to_string(), u.clone()), p.clone()))
                .collect(),
            ..Default::default()
        }
    }

    /// 从 `(tenant, user, PHC)` 三段列表构建（CLI `--auth-file` 装配面，
    /// 批 AI ADR-AI1 + 批 AL ADR-AL2 租户键）。逐条校验：租户名白名单 +
    /// `$argon2id$` 前缀 + PHC 可解析 + 参数在上限内（fail-fast：任一条
    /// 非法即 Err，不静默跳过）
    pub fn from_hashed_triples(triples: &[(String, String, String)]) -> Result<Self, String> {
        let mut this = Self::default();
        this = this.with_hashed_triples(triples)?;
        Ok(this)
    }

    /// builder：追加哈希三段（与 from_pairs 明文面组合装配——CLI `--auth` +
    /// `--auth-file` 同时给出时）；同 (tenant, user) 键重复以末条为准（与
    /// 明文 map 同口径）
    pub fn with_hashed_triples(
        mut self,
        triples: &[(String, String, String)],
    ) -> Result<Self, String> {
        for (i, (tenant, user, phc)) in triples.iter().enumerate() {
            if user.is_empty() {
                return Err(format!("哈希对 #{i} 用户名不可空"));
            }
            if !valid_tenant_name(tenant) {
                return Err(format!(
                    "哈希对 #{i}（{tenant}:{user}）租户名非法（白名单 [A-Za-z0-9_-] 非空）：{tenant:?}"
                ));
            }
            let parsed = validate_phc(phc)
                .map_err(|e| format!("哈希对 #{i}（{tenant}:{user}）非法：{e}"))?;
            if self.sentinel.is_none() {
                // 哨兵锚定首条参数（装载期一次真实哈希 ~几十 ms；auth-file
                // 参数统一时等时性最佳——ops 注记）
                self.sentinel = Some(build_sentinel(&parsed)?);
            }
            self.hashed
                .insert((tenant.clone(), user.clone()), phc.clone());
        }
        Ok(self)
    }

    /// builder：注册或覆盖 `(tenant, user)` 对应的 `(AuthPrincipalKind, AuthMcpProfile)`。
    pub fn with_principal_profiles(
        mut self,
        entries: &[(String, String, AuthPrincipalKind, AuthMcpProfile)],
    ) -> Result<Self, String> {
        for (i, (tenant, user, kind, max_profile)) in entries.iter().enumerate() {
            if user.is_empty() {
                return Err(format!("主体档案 #{i} 用户名不可空"));
            }
            if !valid_tenant_name(tenant) {
                return Err(format!(
                    "主体档案 #{i}（{tenant}:{user}）租户名非法（白名单 [A-Za-z0-9_-] 非空）：{tenant:?}"
                ));
            }
            self.profiles
                .insert((tenant.clone(), user.clone()), (*kind, *max_profile));
        }
        Ok(self)
    }

    /// builder：注册或覆盖 `(tenant, user)` 的 Mandatory RLS `(allow_markings, deny_markings)`。
    pub fn with_principal_markings(
        mut self,
        entries: &[(String, String, BTreeSet<String>, BTreeSet<String>)],
    ) -> Result<Self, String> {
        for (i, (tenant, user, allow, deny)) in entries.iter().enumerate() {
            if user.is_empty() {
                return Err(format!("主体 Marking #{i} 用户名不可空"));
            }
            if !valid_tenant_name(tenant) {
                return Err(format!(
                    "主体 Marking #{i}（{tenant}:{user}）租户名非法（白名单 [A-Za-z0-9_-] 非空）：{tenant:?}"
                ));
            }
            self.markings.insert(
                (tenant.clone(), user.clone()),
                (allow.clone(), deny.clone()),
            );
        }
        Ok(self)
    }

    pub fn len(&self) -> usize {
        self.users.len() + self.hashed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.users.is_empty() && self.hashed.is_empty()
    }

    /// 用户名的全部候选（tenant 键 + 凭证引用），租户字典序（确定性钉版
    /// ——同名多租户依次验密的顺序稳定，ADR-AL2）
    fn candidates<'a, V>(
        map: &'a HashMap<(String, String), V>,
        user: &str,
    ) -> Vec<(&'a str, &'a V)> {
        let mut c: Vec<(&str, &V)> = map
            .iter()
            .filter(|((_, u), _)| u == user)
            .map(|((t, _), v)| (t.as_str(), v))
            .collect();
        c.sort_by_key(|(t, _)| *t);
        c
    }
}

/// PHC 串装载校验（ADR-AI1）：argon2id 前缀 + 可解析 + 参数上限；
/// 返回解析件供哨兵复用
fn validate_phc(phc: &str) -> Result<PasswordHash<'_>, String> {
    if !phc.starts_with("$argon2id$") {
        return Err(format!("须为 argon2id PHC 串（$argon2id$v=...）：{phc:?}"));
    }
    let parsed = PasswordHash::new(phc).map_err(|e| format!("PHC 解析失败：{e}"))?;
    let params = Params::try_from(&parsed).map_err(|e| format!("参数段非法：{e}"))?;
    let (m, t) = (params.m_cost(), params.t_cost());
    let p = params.p_cost();
    if m > PARAMS_LIMIT.0 || t > PARAMS_LIMIT.1 || p > PARAMS_LIMIT.2 {
        return Err(format!(
            "参数超装载上限（m={m}, t={t}, p={p}；上限 m≤{}, t≤{}, p≤{}）",
            PARAMS_LIMIT.0, PARAMS_LIMIT.1, PARAMS_LIMIT.2
        ));
    }
    Ok(parsed)
}

/// 构建未知用户等时哨兵：与真实哈希同算法/参数（锚定装载首条），固定盐 +
/// 固定口令——校验恒败但耗时形态一致（防用户枚举，ADR-AI1）
fn build_sentinel(sample: &PasswordHash<'_>) -> Result<String, String> {
    let params = Params::try_from(sample).map_err(|e| format!("参数段非法：{e}"))?;
    // 算法/版本回转（装载校验已钉 argon2id 前缀，此处解析失败 = 内部一致性错）
    let algorithm =
        Algorithm::try_from(sample.algorithm).map_err(|e| format!("算法段非法：{e}"))?;
    let version = sample
        .version
        .ok_or_else(|| "PHC 缺版本段".to_string())
        .and_then(|v| Version::try_from(v).map_err(|e| format!("版本段非法：{e}")))?;
    let salt = SaltString::encode_b64(b"rena-anti-enum-sentinel").map_err(|e| e.to_string())?;
    let hash = Argon2::new(algorithm, version, params)
        .hash_password(b"rena-anti-enum-sentinel", &salt)
        .map_err(|e| format!("哨兵哈希构造失败：{e}"))?;
    Ok(hash.to_string())
}

/// 单次 argon2 校验（PHC 串自带参数）
fn check_hashed(phc: &str, pass: &str) -> bool {
    match PasswordHash::new(phc) {
        Ok(parsed) => Argon2::default()
            .verify_password(pass.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

impl AuthPolicy for BasicAuthUsers {
    /// 批 AI（ADR-AI2）：authenticate 返回身份（ACL/限流消费面）；verify =
    /// authenticate 投影（批 AB 行为不变）。批 AL（ADR-AL2）：返回
    /// `VerifiedUser {tenant, user}`——租户随命中的凭证条目
    fn verify(&self, headers: &axum::http::HeaderMap) -> Result<(), String> {
        self.authenticate(headers).map(|_| ())
    }

    fn authenticate(&self, headers: &axum::http::HeaderMap) -> Result<VerifiedUser, String> {
        let Some(value) = headers.get(axum::http::header::AUTHORIZATION) else {
            return Err("missing Authorization header".into());
        };
        let Ok(s) = value.to_str() else {
            return Err("Authorization header 非 ASCII".into());
        };
        let Some(b64) = s.strip_prefix("Basic ") else {
            return Err("非 Basic 方案".into());
        };
        let decoded = base64_decode(b64.trim()).ok_or("base64 解码失败")?;
        let Ok(creds) = String::from_utf8(decoded) else {
            return Err("凭证非 UTF-8".into());
        };
        // RFC 7617：user-id 与 password 以单个冒号分隔（user-id 不允许冒号，
        // split_once 取首个冒号，余下全为密码）
        let Some((user, pass)) = creds.split_once(':') else {
            return Err("凭证缺分隔符".into());
        };
        // 哈希面（批 AI）：哈希 map 先查——同 (tenant, user) 键时
        // `--auth-file` 后配生效（与 CLI 装配序一致：from_pairs 底座 +
        // with_hashed_triples 追加）。批 AL（ADR-AL2）：同名多租户候选按
        // 租户字典序依次验密（Basic 头无租户字段；确定性钉版）
        let hashed_cands = Self::candidates(&self.hashed, user);
        if !hashed_cands.is_empty() {
            for (t, phc) in hashed_cands {
                if check_hashed(phc, pass) {
                    return Ok(VerifiedUser {
                        tenant: t.to_string(),
                        user: user.to_string(),
                    });
                }
            }
            return Err("凭证不匹配".into());
        }
        // 明文面（批 AB）：不存在与密码错同响应（统一走常量时间比较——
        // 不存在时与哨兵空串比较，耗时形态一致）；批 AL：租户候选同上字典序
        for (t, expected) in Self::candidates(&self.users, user) {
            if !expected.is_empty() && ct_eq(expected.as_bytes(), pass.as_bytes()) {
                return Ok(VerifiedUser {
                    tenant: t.to_string(),
                    user: user.to_string(),
                });
            }
        }
        // 未知用户（且哈希面在场）：哨兵等时后统一拒——与「已知用户错密码」
        // 耗时形态一致（防枚举，ADR-AI1/INT-134）
        if let Some(s) = &self.sentinel {
            let _ = check_hashed(s, pass);
        }
        Err("凭证不匹配".into())
    }

    fn caller_profile(&self, tenant: &str, user: &str) -> (AuthPrincipalKind, AuthMcpProfile) {
        self.profiles
            .get(&(tenant.to_string(), user.to_string()))
            .copied()
            .unwrap_or((AuthPrincipalKind::AutonomousAgent, AuthMcpProfile::Agent))
    }

    fn caller_markings(&self, tenant: &str, user: &str) -> (BTreeSet<String>, BTreeSet<String>) {
        self.markings
            .get(&(tenant.to_string(), user.to_string()))
            .cloned()
            .unwrap_or_default()
    }
}

/// 常量时间字节比较（等长快速路径 + 不等长归一耗时形态：xor 累积不短路）
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u8;
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    diff == 0
}

/// 标准 base64 解码（RFC 4648，含 padding；非法字符/长度 → None）——
/// 手写实现：零新依赖（认证路径拒绝明文凭证明文走第三方解码面）
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().collect();
    let unpadded: Vec<u8> = bytes.iter().copied().take_while(|&c| c != b'=').collect();
    if bytes.len() - unpadded.len() > 2
        || (bytes.len() - unpadded.len() == 1 && unpadded.len() % 4 != 3)
    {
        return None; // padding 形态非法
    }
    match unpadded.len() % 4 {
        1 => return None, // 6bit 余 1 不可达（1 base64 字符 = 6bit < 8bit）
        0 | 2 | 3 => {}
        _ => unreachable!(),
    }
    let mut out = Vec::with_capacity(unpadded.len() * 3 / 4 + 3);
    for chunk in unpadded.chunks(4) {
        let mut acc: u32 = 0;
        for &c in chunk {
            acc = (acc << 6) | u32::from(val(c)?);
        }
        match chunk.len() {
            4 => out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]),
            3 => {
                acc <<= 6;
                out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8]);
            }
            2 => {
                acc <<= 12;
                out.push((acc >> 16) as u8);
            }
            _ => unreachable!(),
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with(cred: &str) -> axum::http::HeaderMap {
        use axum::http::header::{HeaderMap, HeaderValue, AUTHORIZATION};
        let mut h = HeaderMap::new();
        // 测试用编码：凭证均短，手工查表可行——用实现自身往返验证（红绿见下）
        let b64 = base64_encode_for_test(cred);
        h.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Basic {b64}")).unwrap(),
        );
        h
    }

    /// 测试专用编码器（与解码器互为镜像——往返性质单测钉死）
    fn base64_encode_for_test(s: &str) -> String {
        const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = s.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            out.push(TBL[(n >> 18) as usize & 63] as char);
            out.push(TBL[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 {
                TBL[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TBL[n as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }

    /// MAB2：解码器向量（RFC 4648 测试向量）
    #[test]
    fn base64_vectors() {
        assert_eq!(base64_decode("QQ==").unwrap(), b"A");
        assert_eq!(base64_decode("QUI=").unwrap(), b"AB");
        assert_eq!(base64_decode("QUJD").unwrap(), b"ABC");
        assert_eq!(base64_decode("QUJDRA==").unwrap(), b"ABCD");
        assert_eq!(base64_decode("").unwrap(), b"");
        assert_eq!(
            base64_decode("YWRtaW46YWRtaW4xMjM=").unwrap(),
            b"admin:admin123"
        );
        assert!(base64_decode("A").is_none(), "6bit 余 1 非法");
        assert!(base64_decode("!!!").is_none(), "非法字符");
    }

    /// MAB2：常量时间比较判等/判不等
    #[test]
    fn ct_eq_cases() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
        assert!(!ct_eq(b"", b"x"));
        assert!(ct_eq(b"", b""));
    }

    /// MAB1/MAB2：verify 全形态（对/错/无头/非 Basic/坏 base64/缺冒号/未知用户）
    #[test]
    fn verify_cases() {
        let users = BasicAuthUsers::from_pairs(&[
            ("admin".into(), "admin123".into()),
            ("reader".into(), "r1".into()),
        ]);
        assert!(users.verify(&headers_with("admin:admin123")).is_ok());
        assert!(users.verify(&headers_with("reader:r1")).is_ok());
        assert!(users.verify(&headers_with("admin:wrong")).is_err());
        assert!(
            users.verify(&headers_with("ghost:admin123")).is_err(),
            "未知用户"
        );
        assert!(users.verify(&axum::http::HeaderMap::new()).is_err(), "无头");
        // 非.Basic / 坏 base64 / 缺冒号
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer xyz"),
        );
        assert!(users.verify(&h).is_err(), "非 Basic");
        let mut h2 = axum::http::HeaderMap::new();
        h2.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Basic @@@@"),
        );
        assert!(users.verify(&h2).is_err(), "坏 base64");
        let mut h3 = axum::http::HeaderMap::new();
        h3.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Basic bm9jb2xvbg=="),
        );
        assert!(users.verify(&h3).is_err(), "缺冒号（ncolon）");
    }

    // —— 批 AI（ADR-AI1）哈希面单元 ——

    /// 测试夹具：弱参数（m=64 KiB/t=1/p=1，远低于生产缺省——校验 ~几十 µs，
    /// 测试面加速；参数藏在 PHC 串内即校验参数，公开构造器无需注入）生成
    /// 指定口令的 argon2id PHC 串（固定盐 = 确定性夹具）
    fn weak_phc(password: &str, salt: &[u8]) -> String {
        let params = Params::new(64, 1, 1, None).expect("弱参数合法（m≥8*p）");
        let salt = SaltString::encode_b64(salt).expect("盐编码");
        Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
            .hash_password(password.as_bytes(), &salt)
            .expect("测试哈希")
            .to_string()
    }

    /// MAI1：哈希面对/错密码 + 未知用户拒 + authenticate 返回身份
    #[test]
    fn hashed_verify_cases() {
        let triples = vec![
            (
                "default".to_string(),
                "admin".to_string(),
                weak_phc("s3cret", b"admin-salt-16byt"),
            ),
            (
                "default".to_string(),
                "reader".to_string(),
                weak_phc("r1", b"reader-salt-16by"),
            ),
        ];
        let users = BasicAuthUsers::from_hashed_triples(&triples).expect("装载");
        assert!(users.verify(&headers_with("admin:s3cret")).is_ok());
        assert!(users.verify(&headers_with("reader:r1")).is_ok());
        assert!(
            users.verify(&headers_with("admin:wrong")).is_err(),
            "错密码"
        );
        assert!(users.verify(&headers_with("ghost:x")).is_err(), "未知用户");
        // 批 AL（ADR-AL2）：authenticate 返回 {tenant, user}（ACL/限流消费面）
        let vu = users.authenticate(&headers_with("admin:s3cret")).unwrap();
        assert_eq!(vu.tenant, "default");
        assert_eq!(vu.user, "admin");
        // 混合装载：明文 + 哈希并存，哈希后配生效（同键）
        let mixed = BasicAuthUsers::from_pairs(&[("plain".to_string(), "pw".to_string())])
            .with_hashed_triples(&triples)
            .expect("混合装载");
        assert!(mixed.verify(&headers_with("plain:pw")).is_ok());
        assert!(mixed.verify(&headers_with("admin:s3cret")).is_ok());
    }

    /// MAI2：装载校验 fail-fast（非 argon2id 前缀 / 坏 PHC / 参数超上限）
    #[test]
    fn hashed_load_validation() {
        let triple = |phc: &str| vec![("default".to_string(), "u".to_string(), phc.to_string())];
        // 非 argon2id（bcrypt 形态）
        let err = BasicAuthUsers::from_hashed_triples(&triple("$bcrypt$xyz")).unwrap_err();
        assert!(err.contains("argon2id"), "{err}");
        // 坏 PHC（截断）
        let err = BasicAuthUsers::from_hashed_triples(&triple("$argon2id$v=19$m=")).unwrap_err();
        assert!(err.contains("解析") || err.contains("参数"), "{err}");
        // 参数超装载上限（m 超 131072）
        let huge = {
            let params = Params::new(131_073, 2, 1, None).unwrap();
            let salt = SaltString::encode_b64(b"oversized-salt!!").unwrap();
            Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
                .hash_password(b"x", &salt)
                .unwrap()
                .to_string()
        };
        let err = BasicAuthUsers::from_hashed_triples(&triple(&huge)).unwrap_err();
        assert!(err.contains("上限"), "{err}");
        // 空用户名拒
        assert!(BasicAuthUsers::from_hashed_triples(&[(
            "default".into(),
            "".into(),
            weak_phc("x", b"salt-16-bytes-x")
        )])
        .is_err());
        // 批 AL（ADR-AL2）：租户名白名单（空/非法字符拒装载）
        for bad_tenant in ["", "t 1", "t/x", "t:1"] {
            assert!(
                BasicAuthUsers::from_hashed_triples(&[(
                    bad_tenant.to_string(),
                    "u".to_string(),
                    weak_phc("x", b"salt-16-bytes-x")
                )])
                .is_err(),
                "租户名须拒：{bad_tenant:?}"
            );
        }
    }

    /// 批 AL（ADR-AL2）单元：同名用户跨租户——不同密码各归各租户；同名同
    /// 密码字典序最小租户胜出（确定性钉版）
    #[test]
    fn tenant_same_name_distinct_passwords() {
        let triples = vec![
            (
                "t1".to_string(),
                "u".to_string(),
                weak_phc("pw-t1", b"t1-salt-16bytes"),
            ),
            (
                "t2".to_string(),
                "u".to_string(),
                weak_phc("pw-t2", b"t2-salt-16bytes"),
            ),
        ];
        let users = BasicAuthUsers::from_hashed_triples(&triples).expect("装载");
        let vu = users.authenticate(&headers_with("u:pw-t2")).unwrap();
        assert_eq!(
            (vu.tenant.as_str(), vu.user.as_str()),
            ("t2", "u"),
            "t2 密码落 t2"
        );
        let vu = users.authenticate(&headers_with("u:pw-t1")).unwrap();
        assert_eq!(
            (vu.tenant.as_str(), vu.user.as_str()),
            ("t1", "u"),
            "t1 密码落 t1"
        );
        // 同名同密码（两租户同 PHC）：字典序最小租户胜出
        let same = vec![
            (
                "t2".to_string(),
                "u".to_string(),
                weak_phc("pw", b"same-salt-16by"),
            ),
            (
                "t1".to_string(),
                "u".to_string(),
                weak_phc("pw", b"same-salt-16by"),
            ),
        ];
        let users = BasicAuthUsers::from_hashed_triples(&same).expect("装载");
        let vu = users.authenticate(&headers_with("u:pw")).unwrap();
        assert_eq!(vu.tenant, "t1", "同名同密码 = 字典序最小租户（t1 < t2）");
        // 错密码（两租户都不匹配）拒
        assert!(users.authenticate(&headers_with("u:wrong")).is_err());
    }

    /// 覆盖：测试设计批 AI 段 INT-134（哈希面未知用户等时防枚举）：
    /// 未知用户走哨兵（与真实哈希同参数的 argon2 运算）——与「已知用户
    /// 错密码」耗时同量级。中等参数 m=8192/t=1（~几 ms，高于噪声底），
    /// 双侧中位数（各 7 次）比值界 [1/8, 8]（宽松界——计时验证属对抗测试
    /// 面，结构性论证见 build_sentinel，批 AB MAB2 先例同口径注记）
    #[test]
    fn int134_hashed_unknown_user_timing_parity() {
        let phc = {
            let params = Params::new(8192, 1, 1, None).unwrap();
            let salt = SaltString::encode_b64(b"timing-salt-16bx").unwrap();
            Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
                .hash_password(b"s3cret", &salt)
                .unwrap()
                .to_string()
        };
        let users = BasicAuthUsers::from_hashed_triples(&[(
            "default".to_string(),
            "admin".to_string(),
            phc,
        )])
        .expect("装载");
        let wrong = headers_with("admin:wrong-password");
        let unknown = headers_with("ghost:wrong-password");
        let median = |h: &axum::http::HeaderMap| {
            let mut samples: Vec<u128> = Vec::new();
            for _ in 0..7 {
                let t = std::time::Instant::now();
                let _ = users.authenticate(h);
                samples.push(t.elapsed().as_micros());
            }
            samples.sort();
            samples[3]
        };
        let t_wrong = median(&wrong);
        let t_unknown = median(&unknown);
        // 双侧须确有哈希工作（≥ 300µs——空转形态 ~µs 级可分辨）
        assert!(t_wrong >= 300, "已知用户错密码须走真实哈希（{t_wrong}µs）");
        assert!(t_unknown >= 300, "未知用户须走哨兵哈希（{t_unknown}µs）");
        let ratio = t_unknown as f64 / t_wrong as f64;
        assert!(
            (1.0 / 8.0..=8.0).contains(&ratio),
            "耗时比值越界：unknown={t_unknown}µs wrong={t_wrong}µs ratio={ratio:.2}"
        );
    }

    #[test]
    fn principal_profiles_default_fail_closed_and_explicit_override() {
        let users = BasicAuthUsers::from_pairs(&[
            ("agent_default".into(), "p1:colon".into()),
            ("author_alice".into(), "p2".into()),
            ("proxy_gw".into(), "p3".into()),
        ])
        .with_principal_profiles(&[
            (
                "default".into(),
                "author_alice".into(),
                AuthPrincipalKind::HumanAuthor,
                AuthMcpProfile::Author,
            ),
            (
                "acme".into(),
                "proxy_gw".into(),
                AuthPrincipalKind::TrustedPlatformProxy,
                AuthMcpProfile::Author,
            ),
            (
                "default".into(),
                "admin_root".into(),
                AuthPrincipalKind::SystemAdmin,
                AuthMcpProfile::Admin,
            ),
        ])
        .expect("profiles");

        assert_eq!(
            users.caller_profile("default", "agent_default"),
            (AuthPrincipalKind::AutonomousAgent, AuthMcpProfile::Agent)
        );
        assert_eq!(
            users.caller_profile("default", "author_alice"),
            (AuthPrincipalKind::HumanAuthor, AuthMcpProfile::Author)
        );
        assert_eq!(
            users.caller_profile("acme", "proxy_gw"),
            (
                AuthPrincipalKind::TrustedPlatformProxy,
                AuthMcpProfile::Author
            )
        );
        assert_eq!(
            users.caller_profile("default", "admin_root"),
            (AuthPrincipalKind::SystemAdmin, AuthMcpProfile::Admin)
        );
        assert_eq!(
            users.caller_profile("other", "unknown"),
            (AuthPrincipalKind::AutonomousAgent, AuthMcpProfile::Agent)
        );
    }
}
