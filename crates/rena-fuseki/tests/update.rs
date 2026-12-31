//! /update 端点契约测试（批 H T3；测试设计§2.6 FSK-001~012 update 两形态因子 +
//! FSK-021~030 错误映射；§3.3 INT-050~065 子集；Debt #13 附注 LOAD 白名单，ADR-H3）
//!
//! 契约面：
//! - 两形态等价：`application/sparql-update` 裸体 = form-urlencoded `update=` 字段；
//! - 成功 204 No Content（接口文档 §1.2 契约行，评审 M-11 钉死防漂移）；
//! - 错误映射：语法 400 / dataset 404 / 缺 update 字段 400 / LOAD 越白名单 403 /
//!   远程 LOAD 非 SILENT 400（库级 Unsupported 映射）/ SILENT 远程 LOAD 204 no-op；
//! - LOAD 白名单（ADR-H3）：协议层 AST 预检 + 根目录 canonicalize，
//!   `..`/符号链接/file:// 变体/大小写均无逃逸；空白名单 = 全拒（安全默认）。

use rena_fuseki::state::AppState;
use rena_fuseki::{build_router, build_router_with_config};
use rena_storage::MemoryDataset;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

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

fn app_with_roots(load_roots: Vec<PathBuf>) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    build_router_with_config(datasets, load_roots)
}

/// application/sparql-update 裸体形态
fn post_update_naked(client: &reqwest::Client, url: &str, update: &str) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("Content-Type", "application/sparql-update")
        .body(update.to_string())
}

/// SPARQL IRI 内不允许反斜杠——Windows 路径统一转正斜杠形态（std::fs 两侧均接受）
fn iri_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// 创建文件符号链接（逃逸向量验证用）；Windows 需权限，创建失败返回 false 跳过对应断言（不伪造）
fn create_file_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
}

/// 创建目录链接（逃逸向量验证用，审查 I-1：文件符号链接的免权限等价覆盖）。
/// Windows 用目录 junction（`cmd /c mklink /J`，**无需管理员权限**——junction 不是
/// 符号链接，不受 SeCreateSymbolicLinkPrivilege 约束）；Unix 用目录符号链接
/// （无权限问题）。canonicalize 两侧同口径解析真实位置。
fn create_dir_link(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        // mklink /J 目标须绝对路径；cmd 内部命令只认反斜杠形态
        let link = link.to_string_lossy().replace('/', "\\");
        let target = target.to_string_lossy().replace('/', "\\");
        std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J", &link, &target])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

// 覆盖:FSK-001~012（update 两形态等价：sparql-update 裸体 = form-urlencoded update=）
#[tokio::test]
async fn fsk_update_two_forms_equivalent() {
    let base = spawn(app_with_roots(Vec::new())).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/update");

    // ①裸体：Content-Type: application/sparql-update
    let resp = post_update_naked(
        &client,
        &url,
        "INSERT DATA { <http://ex/a> <http://ex/p> <http://ex/b> }",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 204, "裸体形态成功应为 204 No Content");

    // ②form-urlencoded：update= 字段
    let resp = client
        .post(&url)
        .form(&[(
            "update",
            "INSERT DATA { <http://ex/c> <http://ex/p> <http://ex/d> }",
        )])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "form 形态成功应为 204 No Content");

    // ③两形态写入均可见（等价性 = 语义等价非字节等价）
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 2, "两形态各写入 1 条均应可见");
    let mut subjects: Vec<&str> = bindings
        .iter()
        .map(|b| b["s"]["value"].as_str().unwrap())
        .collect();
    subjects.sort_unstable();
    assert_eq!(subjects, ["http://ex/a", "http://ex/c"]);
}

// 覆盖:批 H 终审 T8.4 探针①转正（update 多操作两形态等价）：单请求多操作
// `INSERT;INSERT`（SPARQL 1.1 Update §3 操作序列），裸体 vs form-urlencoded
// 两形态各自执行后终态绑定集完全一致——既有两形态等价测试仅覆盖单操作，
// 本测试锁定多操作序列在两形态下解析/执行语义无分叉
#[tokio::test]
async fn fsk_update_multi_op_two_forms_equivalent() {
    // 双 dataset 隔离：ds_a 走裸体、ds_b 走 form——终态互比不互染
    let mut datasets = HashMap::new();
    datasets.insert("ds_a".to_string(), MemoryDataset::new(1));
    datasets.insert("ds_b".to_string(), MemoryDataset::new(2));
    let base = spawn(build_router_with_config(datasets, Vec::new())).await;
    let client = reqwest::Client::new();

    // 多操作 update：两 INSERT 以 `;` 分隔（同一请求内顺序执行）
    const MULTI: &str = "INSERT DATA { <http://ex/m1> <http://ex/p> <http://ex/o1> } ; \
                         INSERT DATA { <http://ex/m2> <http://ex/p> <http://ex/o2> }";

    // ①裸体形态 → ds_a
    let resp = post_update_naked(&client, &format!("{base}/dataset/ds_a/update"), MULTI)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "多操作裸体形态应 204");

    // ②form-urlencoded 形态 → ds_b
    let resp = client
        .post(format!("{base}/dataset/ds_b/update"))
        .form(&[("update", MULTI)])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "多操作 form 形态应 204");

    // ③终态绑定集对比：两 dataset 各 SELECT 同一模式，绑定集须完全一致
    async fn select_bindings(
        client: &reqwest::Client,
        base: &str,
        ds: &str,
    ) -> Vec<(String, String)> {
        let resp = client
            .post(format!("{base}/dataset/{ds}/query"))
            .header("Content-Type", "application/sparql-query")
            .body("SELECT ?s ?o WHERE { ?s <http://ex/p> ?o }")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let json: Value = resp.json().await.unwrap();
        let mut rows: Vec<(String, String)> = json["results"]["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                (
                    b["s"]["value"].as_str().unwrap().to_string(),
                    b["o"]["value"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        rows.sort();
        rows
    }
    let a = select_bindings(&client, &base, "ds_a").await;
    let b = select_bindings(&client, &base, "ds_b").await;
    assert_eq!(a.len(), 2, "多操作两 INSERT 应各落 1 条，ds_a 实得 {a:?}");
    assert_eq!(
        a, b,
        "裸体 vs form 两形态多操作终态绑定集应完全一致（探针①）"
    );
}

// 覆盖:批 CC 终审——多操作前项已提交、后项失败时仍须 touch data_version，
// 使统计缓存重建；HTTP 首错误保持返回，已提交数据不回滚。
#[tokio::test]
async fn cc_partial_update_failure_still_invalidates_stats() {
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    let st = AppState::new(datasets, Vec::new());
    let before_version = st.data_version.load(std::sync::atomic::Ordering::Relaxed);
    let before_stats = st.resolve_stats("default");
    let base = spawn(rena_fuseki::routes::router(st.clone())).await;
    let client = reqwest::Client::new();
    let response = post_update_naked(
        &client,
        &format!("{base}/dataset/default/update"),
        "INSERT DATA { <urn:cc:partial> <urn:cc:p> <urn:cc:o> } ; \
         LOAD <http://example.org/unsupported.ttl>",
    )
    .send()
    .await
    .expect("partial update response");
    assert_eq!(response.status(), 400, "后项 LOAD Unsupported 保持首错误");
    let after_version = st.data_version.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        after_version > before_version,
        "前项提交后必须 touch cache 世代"
    );
    let after_stats = st.resolve_stats("default");
    assert!(
        !std::sync::Arc::ptr_eq(&before_stats, &after_stats),
        "stats cache 必须重建"
    );
    let query = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("ASK { <urn:cc:partial> <urn:cc:p> <urn:cc:o> }")
        .send()
        .await
        .expect("read committed prefix");
    let body: Value = query.json().await.expect("ASK JSON");
    assert_eq!(body["boolean"], true, "前项已提交事实必须可见");
}

// 覆盖:FSK-021~030（update 错误映射：语法错误 400 / dataset 404 / 缺 update 字段 400）
#[tokio::test]
async fn fsk_update_error_mapping() {
    let base = spawn(app_with_roots(Vec::new())).await;
    let client = reqwest::Client::new();

    // ①语法错误 → 400
    let resp = post_update_naked(
        &client,
        &format!("{base}/dataset/default/update"),
        "INSERT DATA WHERE {",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 400, "语法错误应映射 400");

    // ②dataset 不存在 → 404
    let resp = post_update_naked(
        &client,
        &format!("{base}/dataset/nope/update"),
        "INSERT DATA { <http://ex/a> <http://ex/p> <http://ex/b> }",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 404, "dataset 不存在应映射 404");
    // 批 H 深审补丁轮② I-6：错误体关键内容断言（404 体含 dataset 名——
    // 仅断状态码则体内容错误/张冠李戴全绿）
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("nope"),
        "404 错误体应含不存在 dataset 名，body={body}"
    );

    // ③form 体无 update= 字段 → 400
    let resp = client
        .post(format!("{base}/dataset/default/update"))
        .form(&[("query", "SELECT * WHERE { ?s ?p ?o }")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "缺 update 字段应映射 400");
    // I-6：400 体含缺失字段名（排查者可定位缺哪个字段）
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("update"),
        "400 错误体应含缺失字段名 update，body={body}"
    );

    // ④不存在 dataset + 语法错误 → 404（审查 M-1：dataset 查找先于 parse_update，
    // 与 routes.rs run_query 错误优先级同序）
    let resp = post_update_naked(
        &client,
        &format!("{base}/dataset/nope/update"),
        "INSERT DATA WHERE {",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 404, "dataset 不存在应优先于语法错误返回 404");
}

// 覆盖:批 H 深审补丁轮② I-2（update 两形态 CT 分派大小写归一，与 query 侧
// 同口径修复；RFC 2045 §5.1 媒体类型大小写不敏感）：
// ①`Application/X-Www-Form-Urlencoded` 大写形态按 form 解析（旧未 lowercase
//   按裸体处理 → parse 失败 400，红）；
// ②带 charset 参数形态按 form 解析（回归锁——防等值比较忘切 `;`）；
// ③`application/x-www-form-urlencodedx` 非法近似类型按裸体处理（严格分派
//   不猜；旧 starts_with 过宽误当 form → 缺 update 字段 400，红）
#[tokio::test]
async fn fsk_update_form_content_type_case_and_params() {
    let base = spawn(app_with_roots(Vec::new())).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/update");

    // ①大写形态 form CT
    let resp = client
        .post(&url)
        .header("Content-Type", "Application/X-Www-Form-Urlencoded")
        .body("update=INSERT%20DATA%20%7B%20%3Chttp%3A%2F%2Fex%2Fuc%3E%20%3Chttp%3A%2F%2Fex%2Fp%3E%20%3Chttp%3A%2F%2Fex%2Fud%3E%20%7D")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        204,
        "大写形态 form CT 应按 form 解析（RFC 2045 大小写不敏感）"
    );
    // ②带 charset 参数形态 form CT
    let resp = client
        .post(&url)
        .header(
            "Content-Type",
            "application/x-www-form-urlencoded; charset=utf-8",
        )
        .body("update=INSERT%20DATA%20%7B%20%3Chttp%3A%2F%2Fex%2Fue%3E%20%3Chttp%3A%2F%2Fex%2Fp%3E%20%3Chttp%3A%2F%2Fex%2Fuf%3E%20%7D")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        204,
        "带 charset 参数的 form CT 应按 form 解析"
    );
    // ③非法近似类型 + 裸体 update → 按裸体处理 204
    let resp = client
        .post(&url)
        .header("Content-Type", "application/x-www-form-urlencodedx")
        .body("INSERT DATA { <http://ex/ug> <http://ex/p> <http://ex/uh> }")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        204,
        "非法近似类型 urlencodedx 应按裸体 SPARQL update 处理（严格分派不猜）"
    );
    // 三条写入均可见（三形态各自真实执行，非仅状态码空转）
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?s WHERE { ?s <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    let json: Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"].as_array().unwrap().len(),
        3,
        "三形态各写入 1 条均应可见，json={json}"
    );
}

// 覆盖:Debt #13 附注 + ADR-H3（LOAD 白名单：根内 204 且数据可见；根外 403；
// .. 逃逸 403；file:// 前缀同校验；符号链接逃逸 403；目录 junction 逃逸 403
// （审查 I-1 免权限等价覆盖）；大小写变体无逃逸；
// 远程 LOAD 非 SILENT 400 / SILENT 204 no-op）
#[tokio::test]
async fn fsk_update_load_whitelist() {
    let tmp = tempfile::tempdir().unwrap();
    let allowed = tmp.path().join("allowed");
    std::fs::create_dir(&allowed).unwrap();
    // 白名单内数据文件
    let data = allowed.join("data.ttl");
    std::fs::write(&data, "<http://ex/ls> <http://ex/lp> <http://ex/lo> .\n").unwrap();
    // 白名单外数据文件（逃逸目标）
    let outside = tmp.path().join("outside.ttl");
    std::fs::write(&outside, "<http://ex/xs> <http://ex/xp> <http://ex/xo> .\n").unwrap();

    let base = spawn(app_with_roots(vec![allowed.clone()])).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/update");

    // ①白名单内 LOAD → 204，随后 SELECT 数据可见
    let resp = post_update_naked(&client, &url, &format!("LOAD <{}>", iri_path(&data)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "白名单内 LOAD 应放行");
    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?o WHERE { <http://ex/ls> <http://ex/lp> ?o }")
        .send()
        .await
        .unwrap();
    let json: Value = resp.json().await.unwrap();
    assert_eq!(
        json["results"]["bindings"].as_array().unwrap().len(),
        1,
        "白名单内 LOAD 的数据应可见"
    );

    // ②白名单外路径 → 403，响应体含被拒路径提示
    let resp = post_update_naked(&client, &url, &format!("LOAD <{}>", iri_path(&outside)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "白名单外 LOAD 应拒绝");
    let body = resp.text().await.unwrap();
    assert!(
        body.contains(&iri_path(&outside)),
        "403 响应体应含被拒路径：{body}"
    );

    // ③`..` 逃逸：词法上经白名单根穿入、规范化后出根 → 403
    let escape = format!("{}/../outside.ttl", iri_path(&allowed));
    let resp = post_update_naked(&client, &url, &format!("LOAD <{escape}>"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, ".. 逃逸规范化后出根应拒绝");

    // ④file:// 前缀变体：剥离后与裸路径同校验 → 204
    let resp = post_update_naked(&client, &url, &format!("LOAD <file://{}>", iri_path(&data)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "file:// 前缀剥离后同校验应放行");

    // ⑤file:// + `..` 逃逸组合变体 → 403（前缀剥离不削弱逃逸防护）
    let resp = post_update_naked(&client, &url, &format!("LOAD <file://{escape}>"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403, "file:// + .. 逃逸组合应拒绝");

    // ⑥符号链接逃逸：白名单内链接指向根外文件，canonicalize 解析真实位置出根 → 403
    // （Windows 创建符号链接需权限，创建失败跳过本断言不伪造）
    let link = allowed.join("link.ttl");
    if create_file_symlink(&outside, &link) {
        let resp = post_update_naked(&client, &url, &format!("LOAD <{}>", iri_path(&link)))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "符号链接逃逸应拒绝（真实位置出根）");
    }

    // ⑥b目录链接逃逸（审查 I-1：⑥的免权限等价覆盖，真跑不跳过）：
    // 白名单根内建目录 junction/目录符号链接指向根外目录，LOAD 经该链接的
    // 路径 canonicalize 解析真实位置出根 → 403。
    // 两变体权限依赖矩阵——
    //   ⑥文件符号链接：Windows 需 SeCreateSymbolicLinkPrivilege（管理员或
    //     开发者模式），无权限环境跳过；Unix 无权限要求；
    //   ⑥b目录链接：Windows mklink /J 建 junction **无需权限**；Unix 目录
    //     符号链接无权限要求。两变体互补，任何环境至少一个真跑（本断言直接
    //     assert 创建成功，杜绝假绿）。
    let jlink = allowed.join("jlink");
    assert!(
        create_dir_link(tmp.path(), &jlink),
        "目录 junction/符号链接创建无需权限，失败属环境异常"
    );
    let via_link = jlink.join("outside.ttl"); // 经 junction 指向根外的 outside.ttl
    let resp = post_update_naked(&client, &url, &format!("LOAD <{}>", iri_path(&via_link)))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        403,
        "目录 junction 逃逸应拒绝（canonicalize 真实位置出根）"
    );

    // ⑦大小写变体（Windows 文件系统大小写不敏感）：canonicalize 归一为盘上真实大小写——
    // 白名单内路径大小写打乱不得误拒（204），大小写打乱的 .. 逃逸不得放行（403）
    #[cfg(windows)]
    {
        // 大小写打乱仅作用目录/文件主名——扩展名保持小写（.TTL 会触发库级
        // 「未知格式」Unsupported → 400，与大小写逃逸面无关，不混淆断言目标）
        let data_iri = iri_path(&data);
        let mixed = format!("{}.ttl", data_iri[..data_iri.len() - 4].to_uppercase());
        let resp = post_update_naked(&client, &url, &format!("LOAD <{mixed}>"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204, "大小写变体的白名单内路径不得误拒");
        let mixed_escape = escape.to_uppercase();
        let resp = post_update_naked(&client, &url, &format!("LOAD <{mixed_escape}>"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "大小写变体的 .. 逃逸不得放行");
    }

    // ⑧远程 LOAD 非 SILENT → 400（库级 Unsupported 映射，真实抓取是 v2）
    let resp = post_update_naked(&client, &url, "LOAD <http://example.org/x.ttl>")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400, "远程 LOAD 非 SILENT 应映射 400");

    // ⑨远程 LOAD SILENT → 204（SILENT no-op 语义保持，Debt #13）
    let resp = post_update_naked(&client, &url, "LOAD SILENT <http://example.org/x.ttl>")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "SILENT 远程 LOAD 应为 no-op 成功");
}

// 覆盖:批 H 终审 T8.4 探针⑤转正（LOAD 不存在文件回落 + SILENT 组合矩阵 +
// ghost 根终审 M-1 新语义）：
//   ①存在根下不存在文件 + SILENT → 204（协议层预检对不存在文件按 lexical
//     前缀放行，库级 read 失败 SILENT 降级 no-op——SPARQL 1.1 SILENT 语义
//     不被预检破坏，Debt #13）；
//   ②同路径非 SILENT → 500（库级 read 失败 QueryError::Eval 映射，
//     tests/metrics.rs int043 同注入点口径）；
//   ③根外不存在文件 + SILENT → 403（SILENT 不豁免白名单——预检先于库级，
//     与 SILENT 无关的越名单一律拒绝）；
//   ④/allowed vs /allowed2 逐组件前缀陷阱：allowed2 内真实存在文件 → 403
//     （纯字符串前缀匹配会把 /allowed2 误配进 /allowed，path_starts_with
//     逐组件比较防误配）；
//   ⑤ghost 根（装配期不存在）：批 H 终审 M-1 真 fail-closed 后该根在
//     normalize_root 被丢弃、不进入白名单，其下 LOAD SILENT → 403
//     （旧口径「lexical 回落等同全拒」经终审实证失实——实得 204 放行，
//     本断言锁定修复后的真 fail-closed 语义，防回退）
#[tokio::test]
async fn fsk_update_load_fallback_silent_matrix() {
    let tmp = tempfile::tempdir().unwrap();
    let allowed = tmp.path().join("allowed");
    std::fs::create_dir(&allowed).unwrap();
    // 前缀陷阱对照目录：与 allowed 共享字符串前缀 "allowed"，逐组件比较须区分
    let allowed2 = tmp.path().join("allowed2");
    std::fs::create_dir(&allowed2).unwrap();
    let trap_data = allowed2.join("trap.ttl");
    std::fs::write(
        &trap_data,
        "<http://ex/ts> <http://ex/tp> <http://ex/to> .\n",
    )
    .unwrap();
    // ghost 根：装配期不存在（终审 M-1：normalize_root 丢弃，不进入白名单）
    let ghost = tmp.path().join("ghost-nonexistent");
    assert!(!ghost.exists(), "夹具自检：ghost 根装配前必须不存在");

    let base = spawn(app_with_roots(vec![allowed.clone(), ghost.clone()])).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/dataset/default/update");

    // ①存在根下不存在文件 + SILENT → 204（库级 SILENT no-op 兜底）
    let missing_in = allowed.join("missing.ttl");
    let resp = post_update_naked(
        &client,
        &url,
        &format!("LOAD SILENT <{}>", iri_path(&missing_in)),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        204,
        "根内不存在文件 + SILENT 应为 no-op 成功（SILENT 语义保持）"
    );

    // ②同路径非 SILENT → 500（库级 read 失败 QueryError::Eval）
    let resp = post_update_naked(&client, &url, &format!("LOAD <{}>", iri_path(&missing_in)))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        500,
        "根内不存在文件非 SILENT 应映射 500（int043 同口径）"
    );

    // ③根外不存在文件 + SILENT → 403（SILENT 不豁免白名单预检）
    let outside_missing = tmp.path().join("nope.ttl"); // tmp 根本身在名单外
    let resp = post_update_naked(
        &client,
        &url,
        &format!("LOAD SILENT <{}>", iri_path(&outside_missing)),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        403,
        "根外路径 + SILENT 仍应 403（预检先于库级）"
    );

    // ④/allowed2 前缀陷阱：真实存在的 allowed2 内文件 → 403（逐组件比较防误配）
    let resp = post_update_naked(&client, &url, &format!("LOAD <{}>", iri_path(&trap_data)))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        403,
        "/allowed2 不得被字符串前缀误配进 /allowed 根（逐组件比较）"
    );

    // ⑤ghost 根下 LOAD SILENT → 403（终审 M-1 真 fail-closed 新语义：
    //   ghost 根装配期被丢弃，其下一切 LOAD 视同空白名单拒绝）
    let ghost_file = ghost.join("g.ttl");
    let resp = post_update_naked(
        &client,
        &url,
        &format!("LOAD SILENT <{}>", iri_path(&ghost_file)),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        403,
        "ghost 根（装配期不存在）终审 M-1 真 fail-closed：其下 LOAD 应 403\
         （旧 lexical 回落口径实得 204，终审实证失实已修复）"
    );
}

// 覆盖:ADR-H3④（空白名单 = 全拒：未配置 --load-root 时本地 LOAD 一律 403，安全默认）
#[tokio::test]
async fn fsk_update_load_empty_whitelist_denies_all() {
    // 即便目标文件真实存在，空白名单下本地 LOAD 也一律拒绝
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data.ttl");
    std::fs::write(&data, "<http://ex/s> <http://ex/p> <http://ex/o> .\n").unwrap();

    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    let base = spawn(build_router(datasets)).await; // build_router = 空 load_roots
    let client = reqwest::Client::new();
    let resp = post_update_naked(
        &client,
        &format!("{base}/dataset/default/update"),
        &format!("LOAD <{}>", iri_path(&data)),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        403,
        "空白名单 = 一切本地 LOAD 拒绝（安全默认）"
    );
}

// 覆盖:INT-050~065 子集（update 写后读：INSERT DATA → SELECT 立即可见，读已提交）
#[tokio::test]
async fn int_update_write_then_read_visible() {
    let base = spawn(app_with_roots(Vec::new())).await;
    let client = reqwest::Client::new();

    let resp = post_update_naked(
        &client,
        &format!("{base}/dataset/default/update"),
        "INSERT DATA { <http://ex/w> <http://ex/p> \"v1\" }",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 204);

    let resp = client
        .post(format!("{base}/dataset/default/query"))
        .header("Content-Type", "application/sparql-query")
        .body("SELECT ?o WHERE { <http://ex/w> <http://ex/p> ?o }")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    let bindings = json["results"]["bindings"].as_array().unwrap();
    assert_eq!(
        bindings.len(),
        1,
        "update 写入后 SELECT 应立即可见（读已提交）"
    );
    assert_eq!(bindings[0]["o"]["value"], serde_json::json!("v1"));
}
