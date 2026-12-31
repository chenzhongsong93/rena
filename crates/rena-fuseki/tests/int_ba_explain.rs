//! 批 BA（ADR-BA3）：fuseki `?explain=true` 计划导出端到端锁。INT-185。
//!
//! GET /dataset/{ds}/query?query=...&explain=true → application/json 计划树
//! （optimize → plan → rewrite 双 pass 后形态，不执行）；无参数 = 现状逐字
//! 不变；坏查询 400。POST form 路径同参数面（explain=true 表单字段）。

use rena_fuseki::build_router;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::HashMap;

/// NO_PROXY 进程内置一次（http.rs 同例——Windows 系统代理劫持 127.0.0.1 防护）
fn ensure_no_proxy() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

async fn spawn() -> String {
    ensure_no_proxy();
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for i in 1..=3 {
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("https://ex.dev/n{i}"))),
            NamedNode::new("https://ex.dev/kind".to_string()),
            Term::NamedNode(NamedNode::new("https://ex.dev/k".to_string())),
        ))
        .unwrap();
    }
    tx.commit().unwrap();
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), ds);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, build_router(datasets)).await.unwrap() });
    format!("http://{addr}")
}

// 覆盖:测试设计批 BA 段 INT-185（?explain=true 计划 JSON + 无参数零行为 +
// 坏查询 400 + POST form 参数面）
#[tokio::test]
async fn int185_explain_plan_json() {
    let base = spawn().await;
    let client = reqwest::Client::new();

    // explain=true：ScorePipe 计划树（批 AZ 改写后形态——join 形态 score
    // 查询含 ScorePipe 节点 + 模型标识；无注入 registry 不影响 plan——执行期才解析）
    let q = "PREFIX rena: <https://rena.dev/fn#> PREFIX ex: <https://ex.dev/> \
             SELECT ?node ?rena_score WHERE { ?node ex:kind ex:k . ?node rena:score \"m@1\" }";
    let url = format!(
        "{base}/dataset/default/query?explain=true&query={}",
        urlencode(q)
    );
    let res = client.get(&url).send().await.expect("resp");
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let json = res.text().await.expect("body");
    assert!(
        json.contains("\"op\":\"ScorePipe\""),
        "计划含 ScorePipe：{json}"
    );
    assert!(json.contains("\"model\":\"m@1\""), "计划含模型标识：{json}");

    // POST form 参数面：explain=true 表单字段
    let res_form = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("explain=true&query={}", urlencode(q)))
        .send()
        .await
        .expect("resp form");
    assert_eq!(res_form.status(), 200);
    let json_form = res_form.text().await.expect("body");
    assert!(
        json_form.contains("\"op\":\"ScorePipe\""),
        "form 路径同参数面"
    );

    // 无参数：正常执行（本查询无 score_registry 注入 → ScorerNotFound 400——
    // explain 分支不触发执行错误 = 零行为对照）
    let res2 = client
        .get(format!(
            "{base}/dataset/default/query?query={}",
            urlencode(q)
        ))
        .send()
        .await
        .expect("resp");
    assert_eq!(res2.status(), 400, "无参数走执行路径（scorer 未注入报错）");

    // 普通查询无参数：正常 200 结果（零行为变化）
    let plain = "SELECT ?s WHERE { ?s <https://ex.dev/kind> <https://ex.dev/k> }";
    let res3 = client
        .get(format!(
            "{base}/dataset/default/query?query={}",
            urlencode(plain)
        ))
        .send()
        .await
        .expect("resp");
    assert_eq!(res3.status(), 200, "普通查询零行为变化");

    // 坏查询 + explain → 400（parse 错误透传）
    let res4 = client
        .get(format!(
            "{base}/dataset/default/query?explain=true&query=SELECTZZZ"
        ))
        .send()
        .await
        .expect("resp");
    assert_eq!(res4.status(), 400, "坏查询 400");
}

/// 最小百分号编码（query 参数内空格/引号/尖括号等——零新依赖）
fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// 覆盖:测试设计批 BB 段 INT-186（?analyze=true 运行时统计端到端 + 统计缓存
// 世代失效行为面——写后查询仍 200〔重建路径不崩〕）
#[tokio::test]
async fn int186_explain_analyze_and_stats_cache() {
    let base = spawn().await;
    let client = reqwest::Client::new();

    let _q = "PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?rena_score WHERE { ?node rena:score \"m@1\" }";
    // analyze=true：执行收集（无 registry 注入 → ScorerNotFound 400——
    // analyze 走执行路径与普通执行同语义；用无 score 查询锁成功面）
    let plain = "SELECT ?s WHERE { ?s <https://ex.dev/kind> <https://ex.dev/k> }";
    let res = client
        .get(format!(
            "{base}/dataset/default/query?explain=true&analyze=true&query={}",
            urlencode(plain)
        ))
        .send()
        .await
        .expect("resp");
    assert_eq!(res.status(), 200);
    let body = res.text().await.expect("body");
    assert!(body.contains("\"plan\":"), "含计划树：{body}");
    assert!(
        body.contains("\"score_calls\":[]"),
        "无 score 空数组：{body}"
    );

    // 统计缓存行为面：同版本两次查询（命中路径）+ 写后第三次查询（版本
    // 失效重建路径）——全部 200 且结果等值
    let run = || async {
        let r = client
            .get(format!(
                "{base}/dataset/default/query?query={}",
                urlencode(plain)
            ))
            .send()
            .await
            .expect("q");
        assert_eq!(r.status(), 200);
        r.text().await.expect("t")
    };
    let t1 = run().await;
    let t2 = run().await;
    assert_eq!(t1, t2, "缓存命中路径结果等值");
    // 写 touch（GSP POST 默认图）→ 版本失效 → 重建路径
    let w = client
        .post(format!("{base}/dataset/default/data?default"))
        .header("Content-Type", "text/turtle")
        .body("<https://ex.dev/nx> <https://ex.dev/kind> <https://ex.dev/k> .")
        .send()
        .await
        .expect("write");
    assert!(w.status().is_success(), "GSP 写成功：{}", w.status());
    let t3 = run().await;
    assert!(
        t3.contains("ex.dev/nx"),
        "写后数据可见（重建后统计同步）：{t3}"
    );
    assert_ne!(t1, t3, "写后结果集变化");

    // `#146`: HTTP ?explain=true&analyze=true 校验节点级代价与实测统计字段 + summary
    let r_ana = client
        .get(format!(
            "{base}/dataset/default/query?explain=true&analyze=true&query={}",
            urlencode(plain)
        ))
        .send()
        .await
        .expect("analyze http");
    assert_eq!(r_ana.status(), 200);
    let body = r_ana.text().await.expect("analyze body");
    let v: serde_json::Value = serde_json::from_str(&body).expect("valid analyze json");
    assert!(
        v["plan"]["est_rows"].is_number(),
        "missing plan.est_rows: {body}"
    );
    assert!(
        v["plan"]["cost"]["total"].is_number(),
        "missing plan.cost.total: {body}"
    );
    assert!(
        v["plan"]["actual_rows"].as_u64() == Some(4),
        "expected 4 actual_rows: {body}"
    );
    assert!(
        v["plan"]["actual_loops"].as_u64() == Some(1),
        "expected 1 actual_loops: {body}"
    );
    assert!(
        v["summary"]["node_count"].as_u64().unwrap_or(0) >= 2,
        "missing summary.node_count: {body}"
    );
    assert!(
        v["summary"]["total_rows_out"].as_u64() == Some(4),
        "missing summary.total_rows_out: {body}"
    );
    assert!(
        v["summary"]["max_est_actual_ratio"].is_number(),
        "missing ratio: {body}"
    );
}
