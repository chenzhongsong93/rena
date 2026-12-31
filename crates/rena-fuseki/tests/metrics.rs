//! 可观测性契约（批 H T6；测试设计§3.2 INT-041~046 子集；接口文档错误码表
//! 「500 | ApiResponse + traceId」；ADR-H6 traceId 自管中间件 / ADR-H7 metrics
//! facade + prometheus exporter；主计划批 H「/$/metrics 可刮」出口）
//!
//! I-6 形态说明（评审钉死）：进程级单例 recorder + 进程级共享 handle
//! （OnceLock<PrometheusHandle>）——本文件 4 个测试同进程各自 spawn Router，
//! 计数器全局共享，全部断言为**基线相对 + 下界断言**（记基线 → ≥+N），
//! 同进程多 Router 计数共享不影响相对断言；并行测试的并发增量只可能使
//! 实测值更大，下界断言天然免疫。
//!
//! int043 注入点说明（计划 R10：禁止为测试制造生产假错误路径）：
//! 诚实注入点 = `/update` 的 LOAD 白名单根内**不存在文件**——协议层白名单
//! 预检对不存在文件按 lexical 前缀放行（update.rs 既有 fail-open 设计：
//! 「不存在的文件 LOAD 不出数据」由库级 read 报错兜底），库级
//! `std::fs::read` 失败 → QueryError::Eval → query_error_response 映射 500。
//! 这是生产真实可达的用户错误路径（LOAD 拼错文件名），非测试专用假分支。

use rena_fuseki::{build_router, build_router_with_config};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::HashMap;

/// 最小 SHACL conforms 夹具（与 tests/shacl.rs 同口径）：ex:x a ex:P + ex:name，
/// shapes 要求 ex:P 实例必有 ex:name（sh:minCount 1）→ conforms → 200
const SHAPES_MINCOUNT: &str = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://ex/> .
ex:S a sh:NodeShape ; sh:targetClass ex:P ;
  sh:property [ sh:path ex:name ; sh:minCount 1 ] .
"#;

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("http://ex/{local}"))
}

/// 播种数据集：一条查询三元组 + SHACL conforms 夹具（ex:x a ex:P, ex:name "n"）
fn seed_dataset() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(nn("s")),
        nn("p"),
        Term::NamedNode(nn("o")),
    ))
    .unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(nn("x")),
        NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        Term::NamedNode(nn("P")),
    ))
    .unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(nn("x")),
        nn("name"),
        Term::Literal(Literal {
            lexical: "n".to_string(),
            datatype: None,
            lang: None,

            dir: None,
        }),
    ))
    .unwrap();
    tx.commit().unwrap();
    ds
}

fn app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), seed_dataset());
    build_router(datasets)
}

/// 起服务样板（与 tests/http.rs 同模式：随机端口 + 后台 serve）
async fn spawn(app: axum::Router) -> String {
    ensure_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// NO_PROXY 进程内置一次（http.rs / disk_http.rs / depth_limit_http.rs 同例）：
/// Windows 系统代理（ProxyEnable=1）下 reqwest 0.12 默认读注册表代理，127.0.0.1
/// 进程内服务请求被劫持返 502（批 S2 T6 零退化轮实测复现）；全部测试经 spawn
/// 收口后建 reqwest Client（env 于 Client 构建期读取）。
fn ensure_no_proxy() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

/// 抓取 /$/metrics exposition 文本（断言 200 + text/plain）
async fn scrape(client: &reqwest::Client, base: &str) -> String {
    let resp = client
        .get(format!("{base}/$/metrics"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "/$/metrics 应可刮");
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(
        ct.contains("text/plain"),
        "/$/metrics Content-Type 应为 text/plain（Prometheus exposition），实得 {ct}"
    );
    resp.text().await.unwrap()
}

/// 从 exposition 文本取指标值：行以 name 开头且含全部 label 片段；
/// 无匹配行（计数器尚未产生）按 0——基线相对断言的「未出现即零」语义
fn metric_value(body: &str, name: &str, label_frags: &[&str]) -> u64 {
    body.lines()
        .filter(|l| !l.starts_with('#'))
        .find(|l| l.starts_with(name) && label_frags.iter().all(|f| l.contains(f)))
        .and_then(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .map(|v| v as u64)
        .unwrap_or(0)
}

// 覆盖:INT-041~046（/$/metrics 可刮 + 计数随请求递增：查询/更新/GSP/SHACL 四端面）
#[tokio::test]
async fn int041_metrics_scrapable_and_counters_increment() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let q = "SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }";

    // ①基线刮取（可刮性由 scrape 内 200 + text/plain 断言锁定；
    //   注意：render 在中间件对本请求的计数之前执行，故首次刮取体可能
    //   尚无 rena_http_requests_total——该断言放到②请求之后，见下）
    let body0 = scrape(&client, &base).await;

    // ②查询计数基线 → POST /query × 2 → ≥+2（基线相对写法，I-6 进程共享形态兼容）
    let q_base = metric_value(
        &body0,
        "rena_query_total",
        &["ds=\"default\"", "form=\"select\""],
    );
    for _ in 0..2 {
        let resp = client
            .post(format!("{base}/dataset/default/query"))
            .header("Content-Type", "application/sparql-query")
            .body(q)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }
    let body1 = scrape(&client, &base).await;
    assert!(
        body1.contains("rena_http_requests_total"),
        "请求发生后 exposition 应含 rena_http_requests_total（中间件层记账）"
    );
    let q_now = metric_value(
        &body1,
        "rena_query_total",
        &["ds=\"default\"", "form=\"select\""],
    );
    assert!(
        q_now >= q_base + 2,
        "rena_query_total{{select}} 应 ≥ 基线+2（基线 {q_base}，实得 {q_now}）"
    );

    // ③更新计数：POST /update × 1 → rena_update_requests_total{result="ok"} ≥ 基线+1
    let u_base = metric_value(&body1, "rena_update_requests_total", &["result=\"ok\""]);
    let resp = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body("INSERT DATA { <http://ex/a> <http://ex/p> <http://ex/b> }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    let body2 = scrape(&client, &base).await;
    let u_now = metric_value(&body2, "rena_update_requests_total", &["result=\"ok\""]);
    assert!(
        u_now > u_base,
        "rena_update_requests_total{{ok}} 应 ≥ 基线+1（基线 {u_base}，实得 {u_now}）"
    );

    // ④GSP 计数：PUT /data?default × 1 → rena_gsp_operations_total{verb="put"} ≥ 基线+1
    let g_base = metric_value(&body2, "rena_gsp_operations_total", &["verb=\"put\""]);
    let resp = client
        .put(format!("{base}/dataset/default/data?default"))
        .header("Content-Type", "text/turtle")
        .body("<http://ex/g> <http://ex/p> <http://ex/h> .")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "PUT ?default（批 Z gap④：默认图恒 200）"
    );
    let body3 = scrape(&client, &base).await;
    let g_now = metric_value(&body3, "rena_gsp_operations_total", &["verb=\"put\""]);
    assert!(
        g_now > g_base,
        "rena_gsp_operations_total{{put}} 应 ≥ 基线+1（基线 {g_base}，实得 {g_now}）"
    );

    // ⑤SHACL 计数：POST /shacl（conforms）× 1 →
    //   rena_shacl_validations_total{conforms="true"} ≥ 基线+1
    let s_base = metric_value(
        &body3,
        "rena_shacl_validations_total",
        &["conforms=\"true\""],
    );
    let resp = client
        .post(format!("{base}/dataset/default/shacl"))
        .header("Content-Type", "text/turtle")
        .body(SHAPES_MINCOUNT)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "conforms 夹具应 200");
    let body4 = scrape(&client, &base).await;
    let s_now = metric_value(
        &body4,
        "rena_shacl_validations_total",
        &["conforms=\"true\""],
    );
    assert!(
        s_now > s_base,
        "rena_shacl_validations_total{{conforms=true}} 应 ≥ 基线+1（基线 {s_base}，实得 {s_now}）"
    );
}

// 覆盖:INT-041~046（延迟直方图：查询后 rena_query_duration_seconds_count 出现且递增；
// 评审 spec M-4 + 质量 M-6：补 _bucket 形态断言 + ds="default" label frag 约束）
#[tokio::test]
async fn int042_query_duration_histogram_recorded() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let body0 = scrape(&client, &base).await;
    let h_base = metric_value(
        &body0,
        "rena_query_duration_seconds_count",
        &["ds=\"default\""],
    );
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body1 = scrape(&client, &base).await;
    // _bucket 形态断言：exporter 必须出 Prometheus 直方图三件套
    // （_bucket{le=...}/_sum/_count），退化为 summary 分位数形态即违背 ADR-H7
    assert!(
        body1
            .lines()
            .any(|l| l.starts_with("rena_query_duration_seconds_bucket")
                && l.contains("ds=\"default\"")
                && l.contains("le=\"")),
        "exposition 应含 rena_query_duration_seconds_bucket{{ds=\"default\",le=...}} 行\n{body1}"
    );
    let h_now = metric_value(
        &body1,
        "rena_query_duration_seconds_count",
        &["ds=\"default\""],
    );
    assert!(
        h_now > h_base,
        "rena_query_duration_seconds_count{{ds=default}} 应 ≥ 基线+1（基线 {h_base}，实得 {h_now}）\n{body1}"
    );
}

// 覆盖:接口文档错误码表「500 + traceId」（协议层纯文本 + traceId= 后缀形态，ADR-H6）
#[tokio::test]
async fn int043_500_carries_trace_id() {
    // 诚实注入点（见模块注释）：白名单根内 LOAD 不存在文件 → 库级 read 失败
    // → QueryError::Eval → 500。非测试专用假错误路径。
    let tmp = tempfile::tempdir().unwrap();
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    let app = build_router_with_config(datasets, vec![tmp.path().to_path_buf()]);
    let base = spawn(app).await;
    let client = reqwest::Client::new();
    let missing = tmp.path().join("nonexistent.ttl");
    // SPARQL IRI 不允许反斜杠——Windows 路径转正斜杠（tests/update.rs iri_path 先例）
    let missing_iri = missing.to_string_lossy().replace('\\', "/");
    let resp = client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body(format!("LOAD <{missing_iri}>"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        500,
        "白名单内不存在文件 LOAD 应映射 500（QueryError::Eval）"
    );
    let body = resp.text().await.unwrap();
    let pos = body
        .find("traceId=")
        .unwrap_or_else(|| panic!("500 响应体应携带 traceId= 后缀（ADR-H6），实得：{body}"));
    let trace_id = body[pos + "traceId=".len()..].trim();
    // 格式 {hex}-{hex}（ADR-H6：{启动种子 hex}-{序号 hex}）
    let (seed, seq) = trace_id
        .split_once('-')
        .unwrap_or_else(|| panic!("traceId 应为 {{hex}}-{{hex}} 形态，实得：{trace_id}"));
    assert!(
        !seed.is_empty() && seed.chars().all(|c| c.is_ascii_hexdigit()),
        "traceId 种子段应非空 hex：{trace_id}"
    );
    assert!(
        !seq.is_empty() && seq.chars().all(|c| c.is_ascii_hexdigit()),
        "traceId 序号段应非空 hex：{trace_id}"
    );
}

// 覆盖:INT-041~046（endpoint label 覆盖四业务端点：query/update/data/shacl）
#[tokio::test]
async fn int044_metrics_endpoint_labels() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    // 依次打四端点（成败不计——endpoint label 由中间件按路径记账）
    client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    client
        .post(format!("{base}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body("INSERT DATA { <http://ex/a> <http://ex/p> <http://ex/b> }")
        .send()
        .await
        .unwrap();
    client
        .post(format!("{base}/dataset/default/data?default"))
        .header("Content-Type", "text/turtle")
        .body("<http://ex/g> <http://ex/p> <http://ex/h> .")
        .send()
        .await
        .unwrap();
    client
        .post(format!("{base}/dataset/default/shacl"))
        .header("Content-Type", "text/turtle")
        .body(SHAPES_MINCOUNT)
        .send()
        .await
        .unwrap();
    let body = scrape(&client, &base).await;
    for ep in ["query", "update", "data", "shacl"] {
        assert!(
            body.contains(&format!("endpoint=\"{ep}\"")),
            "exposition 应含 endpoint=\"{ep}\" label\n{body}"
        );
    }
}

// 覆盖:双审 I-1（ds label 基数归一防 DoS）：未注册 dataset 名的请求 404 后，
// /$/metrics 不得出现该随机名字符串（label 基数无界 = 任意客户端可无限制造
// series）；归一静态值 ds="-" 的直方图序列应存在（404 计时全样本语义不变）
#[tokio::test]
async fn int045_unregistered_ds_label_normalized_no_series_leak() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    // 进程内唯一随机名（绝不被任何测试注册；含本测试名锚定可溯源）
    let evil = "evil-unregistered-t6-i1-xqz";
    let resp = client
        .post(format!("{base}/dataset/{evil}/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未注册 dataset 应 404");
    // 再打一发 update（外壳计数点归一路径同步覆盖）
    let resp = client
        .post(format!("{base}/dataset/{evil}/update"))
        .header("Content-Type", "application/sparql-update")
        .body("INSERT DATA { <http://ex/a> <http://ex/p> <http://ex/b> }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未注册 dataset 应 404");
    let body = scrape(&client, &base).await;
    assert!(
        !body.contains(evil),
        "未注册 dataset 名不得出现在 exposition（I-1 防 DoS）：{evil}\n{body}"
    );
    assert!(
        body.lines()
            .any(|l| l.starts_with("rena_query_duration_seconds_count") && l.contains("ds=\"-\"")),
        "未注册请求应归一到 ds=\"-\" 的直方图序列\n{body}"
    );
}

// 覆盖:批 H 深审补丁轮② I-7（endpoint_of 次级面：health/server/metrics/other
// 四标签值无断言的死角——既有 int044 只锁 query/update/data/shacl 四业务端点，
// 管理端点与兜底臂的标签映射拼错全绿）：
// ①GET /$/health → endpoint="health"；②GET /$/server → endpoint="server"；
// ③GET /$/metrics 自身 → endpoint="metrics"（注意：render 在中间件对本请求
//   计数之前执行，故须刮第二次方见本标签——与 int041 ①同口径）；
// ④未知路径 → endpoint="other" 兜底臂（axum 404 路由未命中同样经中间件记账）
#[tokio::test]
async fn int_metrics_endpoint_labels_admin_and_fallback() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();

    // ①health + ②server（各自 200，中间件按路径记账）
    let resp = client.get(format!("{base}/$/health")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client.get(format!("{base}/$/server")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    // ④other 兜底臂：未注册路径（axum 404）也经中间件按 endpoint="other" 记账
    let resp = client
        .get(format!("{base}/$/no-such-admin-endpoint-t84i7"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未知路径应 404");

    // ③第一刮：本次 GET /$/metrics 的 endpoint="metrics" 计数在 render 之后
    //   （中间件出口记账），本体未必含；第二刮必含（进程级共享计数只增不减，
    //   并行测试的其他刮取只会使该标签更早出现，存在性断言天然免疫）
    let _ = scrape(&client, &base).await;
    let body = scrape(&client, &base).await;
    for ep in ["health", "server", "metrics", "other"] {
        assert!(
            body.lines()
                .any(|l| l.starts_with("rena_http_requests_total")
                    && l.contains(&format!("endpoint=\"{ep}\""))),
            "exposition 应含 rena_http_requests_total{{endpoint=\"{ep}\"}} 序列\n{body}"
        );
    }
    // 反向锚：other 兜底不得吞并管理端点——health/server/metrics 各自独立序列
    // （上面逐标签断言已锁，此处防「全部归一到 other」的反向漂移：
    //   endpoint="health" 行不得同时挂别的 endpoint 值——行级标签组合唯一性
    //   由 exposition 格式保证，无需额外断言，注释说明即可）
}

// 覆盖:批 H 终审 T8.4 探针④转正（rena_http_requests_total 的 status_class
// 错误路径维度）：触发 404（未注册 dataset 查询）+ 400（语法错误查询）+
// 422（SHACL 违例）→ 对应 endpoint 的 status_class="4xx" 递增；update LOAD
// 白名单根内不存在文件 → 500 → endpoint="update" status_class="5xx" 递增。
// 基线相对 + 下界断言写法对齐 int041 先例（I-6 进程级单例共享计数，
// 并发增量只可能使实测值更大，下界断言天然免疫）
#[tokio::test]
async fn int_metrics_status_class_error_paths() {
    // 数据面 A：注册 default——查询夹具 + SHACL 违例种子（ex:y a ex:P 缺 name，
    // 在 seed_dataset 的 conforms 夹具 ex:x 之外补一条违例实例）
    let ds = seed_dataset();
    let mut tx = ds.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(nn("y")),
        NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        Term::NamedNode(nn("P")),
    ))
    .unwrap();
    tx.commit().unwrap();
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), ds);
    let base_a = spawn(build_router(datasets)).await;

    // 数据面 B：update 500 注入面（int043 同口径——白名单根内不存在文件 LOAD
    // → 库级 read 失败 QueryError::Eval → 500，生产真实可达的用户错误路径）
    let tmp = tempfile::tempdir().unwrap();
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    let base_b = spawn(build_router_with_config(
        datasets,
        vec![tmp.path().to_path_buf()],
    ))
    .await;

    let client = reqwest::Client::new();

    // 基线刮取（进程级单例：任一 Router 的 /$/metrics 刮同一 recorder）
    let body0 = scrape(&client, &base_a).await;
    let q4_base = metric_value(
        &body0,
        "rena_http_requests_total",
        &["endpoint=\"query\"", "status_class=\"4xx\""],
    );
    let s4_base = metric_value(
        &body0,
        "rena_http_requests_total",
        &["endpoint=\"shacl\"", "status_class=\"4xx\""],
    );
    let u5_base = metric_value(
        &body0,
        "rena_http_requests_total",
        &["endpoint=\"update\"", "status_class=\"5xx\""],
    );

    // ①404：未注册 dataset 查询（名字含本测试锚，绝不被注册）
    let resp = client
        .post(format!("{base_a}/dataset/unregistered-t84-probe4/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未注册 dataset 查询应 404");

    // ②400：注册 dataset 语法错误查询
    let resp = client
        .post(format!("{base_a}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT WHERE {")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "语法错误查询应 400");

    // ③422：SHACL 违例（ex:y 缺 name → Violation 级 → 422）
    let resp = client
        .post(format!("{base_a}/dataset/default/shacl"))
        .header("Content-Type", "text/turtle")
        .body(SHAPES_MINCOUNT)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 422, "SHACL 违例应 422");

    // ④500：LOAD 白名单根内不存在文件（int043 同注入点）
    let missing = tmp.path().join("nonexistent.ttl");
    let missing_iri = missing.to_string_lossy().replace('\\', "/");
    let resp = client
        .post(format!("{base_b}/dataset/default/update"))
        .header("Content-Type", "application/sparql-update")
        .body(format!("LOAD <{missing_iri}>"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 500, "根内不存在文件 LOAD 应 500");

    // 终态刮取：status_class 维度按 endpoint 相对基线递增
    let body1 = scrape(&client, &base_a).await;
    let q4_now = metric_value(
        &body1,
        "rena_http_requests_total",
        &["endpoint=\"query\"", "status_class=\"4xx\""],
    );
    assert!(
        q4_now >= q4_base + 2,
        "endpoint=query status_class=4xx 应 ≥ 基线+2（404+400；基线 {q4_base}，实得 {q4_now}）"
    );
    let s4_now = metric_value(
        &body1,
        "rena_http_requests_total",
        &["endpoint=\"shacl\"", "status_class=\"4xx\""],
    );
    assert!(
        s4_now > s4_base,
        "endpoint=shacl status_class=4xx 应 ≥ 基线+1（422；基线 {s4_base}，实得 {s4_now}）"
    );
    let u5_now = metric_value(
        &body1,
        "rena_http_requests_total",
        &["endpoint=\"update\"", "status_class=\"5xx\""],
    );
    assert!(
        u5_now > u5_base,
        "endpoint=update status_class=5xx 应 ≥ 基线+1（LOAD 500；基线 {u5_base}，实得 {u5_now}）"
    );
}
