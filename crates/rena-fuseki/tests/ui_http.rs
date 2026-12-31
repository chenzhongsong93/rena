//! /ui 控制台 HTTP 测试（批 I T6，ADR-I2 起；批 BN 企业级轮扩面）
//!
//! 覆盖:ADR-I2（测试设计§4.3 E2E-022 扩展面；UI 设计 §4.1a/§4.1b 实态锚）
//!
//! 锁定契约：
//! - `GET /ui` → 200 text/html + **七面板锚点**（panel-query/explore/shacl/health
//!   四锚点为批 I 旧面、smoke ⑦ 同源断言零退化；批 BN 新增 panel-dashboard/
//!   panel-data/panel-datasets 三锚点同锁）；
//! - `/ui/assets/{*path}` allowlist 静态服务（include_str!/include_bytes! 内嵌，
//!   零 fs 访问——路径穿越按构造不可能，本文件以编码穿越序列锁行为）；
//! - HTML 引用的全部资产（含 modulepreload 的 js/ 十三模块）逐个 GET 零 404
//!   （防「页面引用不存在资产」的静默破窗）；
//! - 静态响应安全头（批 I T6 双审 B I-2）：X-Content-Type-Options: nosniff +
//!   Cache-Control: no-cache 两头齐（/ui 与全部资产 200 响应逐个断言）；
//! - SHACL 预置 shapes 内置常量模板（批 I T6 双审 A M-1；批 BN 移位）：
//!   index.html 含「内置示例 shapes」按钮锚点 + **js/panel-shacl.js** 含
//!   BUILTIN_SHAPES 常量（干净实例可用）；
//! - XSS 军规机器锁（批 I T6 双审 B I-1 加固；批 BN 扩面）：**app.js +
//!   ui/js/*.js 全量文件**全文扫禁令 token（innerHTML/outerHTML/
//!   insertAdjacentHTML/document.write(/eval(/new Function），不剥注释——
//!   登记制豁免**每文件可选**恰一对 `// XSS-自审-豁免-起/止` 精确标记围住的
//!   头部自审注释块（当前仅 js/dom.js 登记），豁免块外出现即红。
//!
//! T7 评估登记（本批不开码）：CSP default-src 'self' / X-Frame-Options 纵深
//! 防御（src/ui_http.rs 头注释同步登记）。
//!
//! 红/绿证据（TDD 留档，计划执行纪律 2）：
//! - 红（2026-08-11，路由未挂）：6 用例全 FAIL——
//!   `ui_index_200_html_four_panels` 等 5 个 HTTP 用例 404≠200；
//!   `ui_no_innerhtml_injection_surface` 读不到 ui/app.js（文件不存在）panic。
//! - 绿：ui_http.rs 路由 + ui/ 资产落地后 6 用例全 PASS（见提交信息）。
//! - 红（2026-08-11，B I-1 加固自验证）：app.js 尾部注入 `el.innerHTML = x;`
//!   → 新锁 FAIL「豁免区外含禁令 API innerHTML」；注入旧锁绕过形态
//!   `const q = "/*"; el.innerHTML = x;` → 同样 FAIL（旧锁对此全绿）。
//! - 绿：还原注入行后新锁 PASS（豁免块内头注释 token 不误报）。
//! - 红（2026-09-01，批 BN 扩面自验证）：js/panel-query.js 尾部注入
//!   `el.outerHTML = x;` → 全量扫锁 FAIL 点名该文件；js/graph.js 注入第二对
//!   豁免标记 → FAIL「豁免起标记应恰好 1 处」。还原后全绿。

use rena_fuseki::build_router;
use rena_storage::MemoryDataset;
use std::collections::HashMap;

/// 起空数据集服务（/ui 为静态面，不依赖数据内容——数据集仅满足 build_router 装配）
async fn spawn_ui() -> String {
    ensure_no_proxy();
    let mut datasets = HashMap::new();
    datasets.insert("default".to_string(), MemoryDataset::new(1));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, build_router(datasets)).await.unwrap() });
    format!("http://{addr}")
}

/// NO_PROXY 进程内置一次（http.rs / disk_http.rs / depth_limit_http.rs 同例）：
/// Windows 系统代理（ProxyEnable=1）下 reqwest 0.12 默认读注册表代理，127.0.0.1
/// 进程内服务请求被劫持返 502（批 S2 T6 零退化轮实测复现）；全部测试经 spawn_ui
/// 收口后建 reqwest Client（env 于 Client 构建期读取）。
fn ensure_no_proxy() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

/// GET 辅助：返回 (status, content-type, body bytes)
async fn get_raw(client: &reqwest::Client, url: &str) -> (u16, String, Vec<u8>) {
    let resp = client.get(url).send().await.unwrap();
    let status = resp.status().as_u16();
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp.bytes().await.unwrap().to_vec();
    (status, ct, body)
}

/// GET 辅助：返回 (status, x-content-type-options, cache-control)——
/// 静态响应安全头断言专用（批 I T6 双审 B I-2）
async fn get_security_headers(client: &reqwest::Client, url: &str) -> (u16, String, String) {
    let resp = client.get(url).send().await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers();
    let nosniff = headers
        .get(reqwest::header::X_CONTENT_TYPE_OPTIONS)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let cache = headers
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    (status, nosniff, cache)
}

/// 从 HTML 体抽取 src="/ui/..." 与 href="/ui/..." 资产引用（去重保序）；
/// 本页资产一律站内绝对路径（离线约束：禁任何 http(s) 外链资源——
/// 扫到 http(s):// 引用视同破窗，一并返回由调用方断言为空）
fn extract_ui_asset_refs(html: &str) -> (Vec<String>, Vec<String>) {
    let mut ui_refs = Vec::new();
    let mut external_refs = Vec::new();
    for attr in ["src=\"", "href=\""] {
        let mut rest = html;
        while let Some(pos) = rest.find(attr) {
            let after = &rest[pos + attr.len()..];
            let end = after.find('"').unwrap_or(after.len());
            let val = &after[..end];
            if val.starts_with("/ui/") {
                if !ui_refs.contains(&val.to_string()) {
                    ui_refs.push(val.to_string());
                }
            } else if val.starts_with("http://") || val.starts_with("https://") {
                external_refs.push(val.to_string());
            }
            rest = &after[end..];
        }
    }
    (ui_refs, external_refs)
}

/// 从 CSS 体抽取 url(...) 相对引用（字体等；相对 style.css 所在 /ui/assets/ 解析）
fn extract_css_url_refs(css: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut rest = css;
    while let Some(pos) = rest.find("url(") {
        let after = &rest[pos + 4..];
        let end = after.find(')').unwrap_or(after.len());
        let val = after[..end].trim_matches(|c| c == '"' || c == '\'');
        if !val.is_empty() && !refs.contains(&val.to_string()) {
            refs.push(val.to_string());
        }
        rest = &after[end..];
    }
    refs
}

// 覆盖:ADR-I2——GET /ui → 200 text/html + 七面板锚点 + 安全头（B I-2）。
// 前四锚点 = 批 I 旧面（smoke ⑦ 同源断言零退化）；后三锚点 = 批 BN 新增。
#[tokio::test]
async fn ui_index_200_html_four_panels() {
    let base = spawn_ui().await;
    let client = reqwest::Client::new();
    let (status, ct, body) = get_raw(&client, &format!("{base}/ui")).await;
    assert_eq!(status, 200, "/ui 应 200");
    assert!(
        ct.starts_with("text/html"),
        "/ui content-type 应 text/html，实际 {ct}"
    );
    // 安全头（批 I T6 双审 B I-2）：nosniff + no-cache 两头齐
    let (h_status, nosniff, cache) = get_security_headers(&client, &format!("{base}/ui")).await;
    assert_eq!(h_status, 200);
    assert_eq!(nosniff, "nosniff", "/ui 缺 X-Content-Type-Options: nosniff");
    assert_eq!(cache, "no-cache", "/ui 缺 Cache-Control: no-cache");
    let html = String::from_utf8(body).unwrap();
    for anchor in [
        "id=\"panel-query\"",
        "id=\"panel-explore\"",
        "id=\"panel-shacl\"",
        "id=\"panel-health\"",
        "id=\"panel-dashboard\"",
        "id=\"panel-data\"",
        "id=\"panel-datasets\"",
        "id=\"panel-workbench\"",
    ] {
        assert!(html.contains(anchor), "/ui 缺面板锚点 {anchor}");
    }
}

#[tokio::test]
async fn ui_world_assets_retired_return_410_gone_and_legacy_sd_assets_404() {
    let base = spawn_ui().await;
    let client = reqwest::Client::new();
    for path in [
        "/ui/assets/world",
        "/ui/assets/world/",
        "/ui/assets/world/index.html",
        "/ui/assets/world/core.mjs",
        "/ui/assets/world/app.mjs",
        "/ui/assets/world/models.json",
    ] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 410, "path={path} 应 410 Gone");
        assert_eq!(
            resp.headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            resp.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        let body = resp.text().await.unwrap();
        assert!(
            body.contains("RETIRED"),
            "unexpected 410 body for {path}: {body}"
        );
        assert!(
            body.contains("panel=workbench"),
            "unexpected 410 body for {path}: {body}"
        );
    }
    for removed in [
        "/ui/assets/sd.css",
        "/ui/assets/js/panel-sd.js",
        "/ui/assets/js/sd-api.js",
        "/ui/assets/js/sd-simulation.js",
    ] {
        let (status, _, _) = get_raw(&client, &format!("{base}{removed}")).await;
        assert_eq!(status, 404, "已退场 SD 资产应 404：{removed}");
    }
    let (ctx_status, _, _) =
        get_raw(&client, &format!("{base}/ui/assets/js/request-context.js")).await;
    assert_eq!(ctx_status, 200, "共享 request-context.js 必须保留 200");
}

// 覆盖:ADR-I2——allowlist 资产全 200 + content-type 正确
// （js→text/javascript；css→text/css；woff2→font/woff2）。
// 批 BN 扩面：js/ 十三模块 + gsap + inter/jetbrains-mono 字体 + phosphor 图标字体。
#[tokio::test]
async fn ui_assets_all_200_content_type() {
    let base = spawn_ui().await;
    let client = reqwest::Client::new();
    let cases: &[(&str, &str)] = &[
        ("/ui/assets/app.js", "text/javascript"),
        ("/ui/assets/style.css", "text/css"),
        ("/ui/assets/js/dom.js", "text/javascript"),
        ("/ui/assets/js/state.js", "text/javascript"),
        ("/ui/assets/js/api.js", "text/javascript"),
        ("/ui/assets/js/motion.js", "text/javascript"),
        ("/ui/assets/js/highlight.js", "text/javascript"),
        ("/ui/assets/js/graph.js", "text/javascript"),
        ("/ui/assets/js/panel-dashboard.js", "text/javascript"),
        ("/ui/assets/js/panel-query.js", "text/javascript"),
        ("/ui/assets/js/panel-explore.js", "text/javascript"),
        ("/ui/assets/js/panel-shacl.js", "text/javascript"),
        ("/ui/assets/js/panel-data.js", "text/javascript"),
        ("/ui/assets/js/panel-datasets.js", "text/javascript"),
        ("/ui/assets/js/panel-health.js", "text/javascript"),
        ("/ui/assets/js/panel-workbench.js", "text/javascript"),
        ("/ui/assets/js/workbench-api.js", "text/javascript"),
        ("/ui/assets/js/workbench-inbox.js", "text/javascript"),
        ("/ui/assets/js/workbench-canvas.js", "text/javascript"),
        ("/ui/assets/js/request-context.js", "text/javascript"),
        ("/ui/assets/workbench.css", "text/css"),
        ("/ui/assets/img/rena-logo.png", "image/png"),
        ("/ui/assets/vendor/vis-network.min.js", "text/javascript"),
        ("/ui/assets/vendor/gsap.min.js", "text/javascript"),
        (
            "/ui/assets/vendor/fonts/ibm-plex-mono-latin-400-normal.woff2",
            "font/woff2",
        ),
        (
            "/ui/assets/vendor/fonts/ibm-plex-mono-latin-500-normal.woff2",
            "font/woff2",
        ),
        (
            "/ui/assets/vendor/fonts/inter-latin-400-normal.woff2",
            "font/woff2",
        ),
        (
            "/ui/assets/vendor/fonts/inter-latin-500-normal.woff2",
            "font/woff2",
        ),
        (
            "/ui/assets/vendor/fonts/inter-latin-600-normal.woff2",
            "font/woff2",
        ),
        (
            "/ui/assets/vendor/fonts/jetbrains-mono-latin-400-normal.woff2",
            "font/woff2",
        ),
        (
            "/ui/assets/vendor/fonts/jetbrains-mono-latin-600-normal.woff2",
            "font/woff2",
        ),
        (
            "/ui/assets/vendor/icons/phosphor-regular.woff2",
            "font/woff2",
        ),
    ];
    for (path, expect_ct) in cases {
        let (status, ct, body) = get_raw(&client, &format!("{base}{path}")).await;
        assert_eq!(status, 200, "{path} 应 200");
        assert_eq!(&ct, expect_ct, "{path} content-type 不符");
        assert!(!body.is_empty(), "{path} 不应空体");
        // 安全头（批 I T6 双审 B I-2）：nosniff + no-cache 两头齐
        let (h_status, nosniff, cache) =
            get_security_headers(&client, &format!("{base}{path}")).await;
        assert_eq!(h_status, 200);
        assert_eq!(
            nosniff, "nosniff",
            "{path} 缺 X-Content-Type-Options: nosniff"
        );
        assert_eq!(cache, "no-cache", "{path} 缺 Cache-Control: no-cache");
    }
}

// 覆盖:ADR-I2——解析 index.html 全部 src/href 站内引用 + style.css 的 url(...)
// 字体引用，逐个 GET 断言零 404；且禁任何 http(s) 外链资源（离线约束机器锁）
#[tokio::test]
async fn ui_asset_references_zero_404() {
    let base = spawn_ui().await;
    let client = reqwest::Client::new();
    let (status, _, body) = get_raw(&client, &format!("{base}/ui")).await;
    assert_eq!(status, 200);
    let html = String::from_utf8(body).unwrap();
    let (ui_refs, external_refs) = extract_ui_asset_refs(&html);
    assert!(
        external_refs.is_empty(),
        "index.html 禁 http(s) 外链资源（离线约束）：{external_refs:?}"
    );
    assert!(!ui_refs.is_empty(), "index.html 应至少引用一个 /ui 资产");
    for r in &ui_refs {
        let (status, _, _) = get_raw(&client, &format!("{base}{r}")).await;
        assert_eq!(status, 200, "HTML 引用资产 404：{r}");
    }
    // style.css 内 url(...) 相对引用（相对 /ui/assets/ 解析）同样零 404
    let (status, _, css_body) = get_raw(&client, &format!("{base}/ui/assets/style.css")).await;
    assert_eq!(status, 200);
    let css = String::from_utf8(css_body).unwrap();
    for r in extract_css_url_refs(&css) {
        let resolved = format!("/ui/assets/{r}");
        let (status, _, _) = get_raw(&client, &format!("{base}{resolved}")).await;
        assert_eq!(status, 200, "CSS 引用资产 404：{r}（解析为 {resolved}）");
    }
}

// 覆盖:ADR-I2——路径穿越序列（百分号编码形态，防 HTTP 客户端规范化 `..`）
// 一律 404：allowlist 精确匹配钉死，静态服务零 fs 访问按构造不可能穿越
#[tokio::test]
async fn ui_asset_traversal_rejected() {
    let base = spawn_ui().await;
    let client = reqwest::Client::new();
    for evil in [
        "/ui/assets/..%2f..%2fsrc%2flib.rs",
        "/ui/assets/%2e%2e%2f%2e%2e%2fCargo.toml",
        "/ui/assets/vendor/..%2f..%2f..%2fCargo.toml",
        "/ui/assets/..%2fui%2findex.html",
        "/ui/assets/js/..%2f..%2fsrc%2fui_http.rs",
    ] {
        let (status, _, _) = get_raw(&client, &format!("{base}{evil}")).await;
        assert_eq!(status, 404, "穿越序列应 404：{evil}");
    }
}

// 覆盖:ADR-I2——allowlist 外未知资产 404
#[tokio::test]
async fn ui_asset_unknown_404() {
    let base = spawn_ui().await;
    let client = reqwest::Client::new();
    for path in [
        "/ui/assets/does-not-exist.js",
        "/ui/assets/vendor/evil.min.js",
        "/ui/assets/js/evil.js",
        "/ui/assets/",
    ] {
        let (status, _, _) = get_raw(&client, &format!("{base}{path}")).await;
        assert_eq!(status, 404, "未知资产应 404：{path}");
    }
}

// 覆盖:ADR-I2 批 I T6 双审 A M-1（批 BN 移位）——SHACL 预置 shapes 内置
// 常量模板：index.html 含「内置示例 shapes」按钮锚点 + js/panel-shacl.js 含
// BUILTIN_SHAPES 常量与按钮接线（干净实例未播种语料可用，非网络加载）
#[tokio::test]
async fn ui_shacl_builtin_shapes_wired() {
    let base = spawn_ui().await;
    let client = reqwest::Client::new();
    let (status, _, html_body) = get_raw(&client, &format!("{base}/ui")).await;
    assert_eq!(status, 200);
    let html = String::from_utf8(html_body).unwrap();
    assert!(
        html.contains("id=\"btn-load-builtin-shapes\""),
        "index.html 缺内置示例 shapes 按钮锚点"
    );
    let (status, _, js_body) =
        get_raw(&client, &format!("{base}/ui/assets/js/panel-shacl.js")).await;
    assert_eq!(status, 200);
    let js = String::from_utf8(js_body).unwrap();
    for anchor in ["const BUILTIN_SHAPES", "btn-load-builtin-shapes"] {
        assert!(
            js.contains(anchor),
            "js/panel-shacl.js 缺内置 shapes 锚点 {anchor}"
        );
    }
}

// 覆盖:ADR-I2 XSS 军规机器锁（批 I T6 双审 B I-1 加固；批 BN 扩面）——
// 旧实现「先剥注释再扫」有两种绕过：①字符串字面量内 `/*` 使后续真实代码被
// 误判为注释剥掉（`const q = "/*"; el.innerHTML = x` 旧锁全绿）；②禁令词
// 只扫旧三词无 eval/new Function。现改为【不剥注释，全文扫禁令 token】+
// 登记制豁免：仅 `// XSS-自审-豁免-起` / `// XSS-自审-豁免-止` 精确标记围住的
// 头部自审注释块可含 token；豁免块外（含字符串字面量/行注释）出现即红。
// 批 BN 扩面：扫描面 = app.js + ui/js/*.js 全量前端源码；豁免标记【每文件
// 可选】——出现则必须恰好一对且起在止前（防「删标记/加标记」逃逸），
// 不出现则全文零 token。
// 残余面诚实登记（绊线非边界）：`el["inner"+"HTML"]` 字符串拼接形态 token 已碎，
// 不在扫描面——能改源码的攻击者同可改本测试，本锁定位是防无意引入非防恶意改码。
#[tokio::test]
async fn ui_no_innerhtml_injection_surface() {
    let ui_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/ui");
    let mut paths = vec![format!("{ui_dir}/app.js")];
    let mut js_modules: Vec<String> = std::fs::read_dir(format!("{ui_dir}/js"))
        .unwrap_or_else(|e| panic!("读不到 ui/js/ 目录：{e}"))
        .map(|entry| entry.unwrap().path().to_string_lossy().into_owned())
        .filter(|p| p.ends_with(".js"))
        .collect();
    js_modules.sort();
    paths.extend(js_modules);
    assert!(
        paths.len() >= 14,
        "ui 前端源码应至少 14 件（app.js + js/ 十三模块），实际 {}",
        paths.len()
    );

    const FORBIDDEN: &[&str] = &[
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write(",
        "eval(",
        "new Function",
    ];
    const EXEMPT_BEGIN: &str = "// XSS-自审-豁免-起";
    const EXEMPT_END: &str = "// XSS-自审-豁免-止";

    for path in &paths {
        let src = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("读不到 {path}：{e}"));
        let begins = src.matches(EXEMPT_BEGIN).count();
        let ends = src.matches(EXEMPT_END).count();
        // 登记制豁免：每文件可选，出现则恰一对、起在止前；缺失/成对异常直接红
        assert!(
            begins <= 1,
            "{path} 豁免起标记至多 1 处（XSS 自审注释块登记制），实际 {begins}"
        );
        assert_eq!(
            begins, ends,
            "{path} 豁免起/止标记应成对（起 {begins} / 止 {ends}）"
        );
        let scanned = if begins == 1 {
            let begin = src.find(EXEMPT_BEGIN).unwrap();
            let end = src.find(EXEMPT_END).unwrap();
            assert!(begin < end, "{path} 豁免起标记应在止标记之前");
            format!("{}{}", &src[..begin], &src[end + EXEMPT_END.len()..])
        } else {
            src
        };
        // 不剥注释：豁免区外全文扫（字符串字面量/注释内出现 token 同样红）
        for token in FORBIDDEN {
            assert!(
                !scanned.contains(token),
                "{path} 豁免区外含禁令 API {token}（XSS 军规：登记制豁免仅头部自审注释块）"
            );
        }
    }
}
