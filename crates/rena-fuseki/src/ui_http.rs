//! /ui 企业级控制台静态服务（批 I T6 ADR-I2 起；批 BN 企业级轮扩面）
//!
//! include_str!/include_bytes! 内嵌二进制——**零文件系统访问**：单二进制分发
//! （交付物约束），路径穿越按构造不可能（allowlist 精确匹配，非 allowlist
//! 一律 404，tests/ui_http.rs 以编码穿越序列锁行为）。
//! 资产树（ui/，批 BN 定版）：
//! - index.html（七面板侧栏壳）、style.css（设计 token 双主题 + 图标码位类）、
//!   app.js（ES module 入口：导航/主题/命令面板/快捷键）；
//! - js/ 十三模块：dom（XSS 安全 DOM 助手 + toast/modal）、state（共享态 +
//!   localStorage）、api（既有端点薄壳）、motion（GSAP 动效层，reduced-motion
//!   短路）、highlight（SPARQL 编辑器 overlay 高亮）、graph（vis-network 主题
//!   感知封装）、panel-{dashboard,query,explore,shacl,data,datasets,health}；
//! - vendor/：vis-network.min.js（UMD 钉版 10.1.1，MIT/Apache-2.0 双证）、
//!   gsap.min.js（3.13.0，Standard 'no charge' license 留档 LICENSE-NOTE）、
//!   fonts/ ibm-plex-mono ×2 + inter ×3 + jetbrains-mono ×2（OFL 1.1）、
//!   icons/phosphor-regular.woff2（MIT）。SHA256SUMS 留档，license 复检机器位。
//! - img/：rena-logo.png（品牌 logo，与 README 引用的
//!   docs/user-guide/assets/logo.png 同源拷贝）。
//!
//! 零新增数据 API（ADR-I2 铁律）：本模块只服务静态资产，七面板消费既有
//! query/update/GSP/shacl/$/datasets/compact/neurosym 端点。

use axum::extract::Path;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};

const INDEX_HTML: &str = include_str!("../ui/index.html");
const APP_JS: &str = include_str!("../ui/app.js");
const STYLE_CSS: &str = include_str!("../ui/style.css");

// ES module 十三件（批 BN：app.js 入口静态 import，浏览器逐个 GET）
const JS_DOM: &str = include_str!("../ui/js/dom.js");
const JS_STATE: &str = include_str!("../ui/js/state.js");
const JS_API: &str = include_str!("../ui/js/api.js");
const JS_MOTION: &str = include_str!("../ui/js/motion.js");
const JS_HIGHLIGHT: &str = include_str!("../ui/js/highlight.js");
const JS_GRAPH: &str = include_str!("../ui/js/graph.js");
const JS_PANEL_DASHBOARD: &str = include_str!("../ui/js/panel-dashboard.js");
const JS_PANEL_QUERY: &str = include_str!("../ui/js/panel-query.js");
const JS_PANEL_EXPLORE: &str = include_str!("../ui/js/panel-explore.js");
const JS_PANEL_SHACL: &str = include_str!("../ui/js/panel-shacl.js");
const JS_PANEL_DATA: &str = include_str!("../ui/js/panel-data.js");
const JS_PANEL_DATASETS: &str = include_str!("../ui/js/panel-datasets.js");
const JS_PANEL_HEALTH: &str = include_str!("../ui/js/panel-health.js");

const VIS_NETWORK_JS: &str = include_str!("../ui/vendor/vis-network.min.js");
const GSAP_JS: &str = include_str!("../ui/vendor/gsap.min.js");

const FONT_PLEX_MONO_400: &[u8] =
    include_bytes!("../ui/vendor/fonts/ibm-plex-mono-latin-400-normal.woff2");
const FONT_PLEX_MONO_500: &[u8] =
    include_bytes!("../ui/vendor/fonts/ibm-plex-mono-latin-500-normal.woff2");
const FONT_INTER_400: &[u8] = include_bytes!("../ui/vendor/fonts/inter-latin-400-normal.woff2");
const FONT_INTER_500: &[u8] = include_bytes!("../ui/vendor/fonts/inter-latin-500-normal.woff2");
const FONT_INTER_600: &[u8] = include_bytes!("../ui/vendor/fonts/inter-latin-600-normal.woff2");
const FONT_JB_MONO_400: &[u8] =
    include_bytes!("../ui/vendor/fonts/jetbrains-mono-latin-400-normal.woff2");
const FONT_JB_MONO_600: &[u8] =
    include_bytes!("../ui/vendor/fonts/jetbrains-mono-latin-600-normal.woff2");
const FONT_PHOSPHOR: &[u8] = include_bytes!("../ui/vendor/icons/phosphor-regular.woff2");
const LOGO_PNG: &[u8] = include_bytes!("../ui/img/rena-logo.png");

/// 静态资产 Content-Type（逐个硬编码，不猜扩展名——allowlist 条数有界）
const TEXT_HTML: &str = "text/html; charset=utf-8";
const TEXT_JAVASCRIPT: &str = "text/javascript";
const TEXT_CSS: &str = "text/css";
const FONT_WOFF2: &str = "font/woff2";
const IMAGE_PNG: &str = "image/png";

/// 静态响应安全头（批 I T6 双审 B I-2）：nosniff 防 MIME 嗅探；内嵌资产随
/// 二进制版本，Cache-Control: no-cache 最稳（重新协商成本可忽略，杜绝旧版
/// 资产滞留）。两个 handler 全响应（含 404）统一施加。
/// CH: static console permits authenticated operators; data ACL remains per API.
/// Local canvas/GSAP needs inline style attributes, but scripts never permit eval.
const NOSNIFF: &str = "nosniff";
const NO_CACHE: &str = "no-cache";

/// GET /ui → 七面板控制台单页（text/html）
pub async fn ui_index() -> Response {
    html_asset(INDEX_HTML)
}

fn html_asset(body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, TEXT_HTML),
            (header::X_CONTENT_TYPE_OPTIONS, NOSNIFF),
            (header::CACHE_CONTROL, NO_CACHE),
            (header::CONTENT_SECURITY_POLICY, "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "same-origin"),
        ],
        body,
    )
        .into_response()
}

/// GET /ui/assets/{*path} → allowlist 静态资产（精确匹配，其余 404；
/// 内嵌字节不经 fs，路径穿越按构造不可能——`..` 序列不可能命中任何分支；
/// 退场旧 `/ui/assets/world*` 全路径固定 410 Gone）
pub async fn ui_asset(Path(path): Path<String>) -> Response {
    if path == "world" || path.starts_with("world/") {
        return retired_world_asset();
    }
    match path.as_str() {
        "app.js" => text_asset(APP_JS, TEXT_JAVASCRIPT),
        "style.css" => text_asset(STYLE_CSS, TEXT_CSS),
        "workbench.css" => text_asset(include_str!("../ui/workbench.css"), TEXT_CSS),
        "js/panel-workbench.js" => {
            text_asset(include_str!("../ui/js/panel-workbench.js"), TEXT_JAVASCRIPT)
        }
        "js/workbench-api.js" => {
            text_asset(include_str!("../ui/js/workbench-api.js"), TEXT_JAVASCRIPT)
        }
        "js/workbench-inbox.js" => {
            text_asset(include_str!("../ui/js/workbench-inbox.js"), TEXT_JAVASCRIPT)
        }
        "js/workbench-canvas.js" => text_asset(
            include_str!("../ui/js/workbench-canvas.js"),
            TEXT_JAVASCRIPT,
        ),
        "js/request-context.js" => {
            text_asset(include_str!("../ui/js/request-context.js"), TEXT_JAVASCRIPT)
        }
        "js/dom.js" => text_asset(JS_DOM, TEXT_JAVASCRIPT),
        "js/state.js" => text_asset(JS_STATE, TEXT_JAVASCRIPT),
        "js/api.js" => text_asset(JS_API, TEXT_JAVASCRIPT),
        "js/motion.js" => text_asset(JS_MOTION, TEXT_JAVASCRIPT),
        "js/highlight.js" => text_asset(JS_HIGHLIGHT, TEXT_JAVASCRIPT),
        "js/graph.js" => text_asset(JS_GRAPH, TEXT_JAVASCRIPT),
        "js/panel-dashboard.js" => text_asset(JS_PANEL_DASHBOARD, TEXT_JAVASCRIPT),
        "js/panel-query.js" => text_asset(JS_PANEL_QUERY, TEXT_JAVASCRIPT),
        "js/panel-explore.js" => text_asset(JS_PANEL_EXPLORE, TEXT_JAVASCRIPT),
        "js/panel-shacl.js" => text_asset(JS_PANEL_SHACL, TEXT_JAVASCRIPT),
        "js/panel-data.js" => text_asset(JS_PANEL_DATA, TEXT_JAVASCRIPT),
        "js/panel-datasets.js" => text_asset(JS_PANEL_DATASETS, TEXT_JAVASCRIPT),
        "js/panel-health.js" => text_asset(JS_PANEL_HEALTH, TEXT_JAVASCRIPT),
        "img/rena-logo.png" => binary_asset(LOGO_PNG, IMAGE_PNG),
        "vendor/vis-network.min.js" => text_asset(VIS_NETWORK_JS, TEXT_JAVASCRIPT),
        "vendor/gsap.min.js" => text_asset(GSAP_JS, TEXT_JAVASCRIPT),
        "vendor/fonts/ibm-plex-mono-latin-400-normal.woff2" => {
            binary_asset(FONT_PLEX_MONO_400, FONT_WOFF2)
        }
        "vendor/fonts/ibm-plex-mono-latin-500-normal.woff2" => {
            binary_asset(FONT_PLEX_MONO_500, FONT_WOFF2)
        }
        "vendor/fonts/inter-latin-400-normal.woff2" => binary_asset(FONT_INTER_400, FONT_WOFF2),
        "vendor/fonts/inter-latin-500-normal.woff2" => binary_asset(FONT_INTER_500, FONT_WOFF2),
        "vendor/fonts/inter-latin-600-normal.woff2" => binary_asset(FONT_INTER_600, FONT_WOFF2),
        "vendor/fonts/jetbrains-mono-latin-400-normal.woff2" => {
            binary_asset(FONT_JB_MONO_400, FONT_WOFF2)
        }
        "vendor/fonts/jetbrains-mono-latin-600-normal.woff2" => {
            binary_asset(FONT_JB_MONO_600, FONT_WOFF2)
        }
        "vendor/icons/phosphor-regular.woff2" => binary_asset(FONT_PHOSPHOR, FONT_WOFF2),
        _ => (
            StatusCode::NOT_FOUND,
            [
                (header::X_CONTENT_TYPE_OPTIONS, NOSNIFF),
                (header::CACHE_CONTROL, NO_CACHE),
            ],
        )
            .into_response(),
    }
}

fn text_asset(body: &'static str, content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::X_CONTENT_TYPE_OPTIONS, NOSNIFF),
            (header::CACHE_CONTROL, NO_CACHE),
        ],
        body,
    )
        .into_response()
}

fn retired_world_asset() -> Response {
    (
        StatusCode::GONE,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::X_CONTENT_TYPE_OPTIONS, NOSNIFF),
            (header::CACHE_CONTROL, NO_CACHE),
        ],
        r#"{"error":{"code":"RETIRED","status":410,"message":"/ui/assets/world/* 已于 WP-P3-3 退场停用，请访问 /ui#panel=workbench 并通过 /v1/api/lo/v1/datasets/{dataset}/refs 执行推演"}}"#,
    )
        .into_response()
}

fn binary_asset(body: &'static [u8], content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::X_CONTENT_TYPE_OPTIONS, NOSNIFF),
            (header::CACHE_CONTROL, NO_CACHE),
        ],
        body,
    )
        .into_response()
}
