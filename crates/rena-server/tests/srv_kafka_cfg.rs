//! 批 BY（ADR-BY4）：`parse_stream_spec` 解析面正反矩阵（SRV-KF 段）。
//! 覆盖: spec `specs/2026-09-04-batchby-stream-ingestion-design/spec.md`
//! ADR-BY4 配置面 + ADR-BY7-① 单分区边界。
//! 默认 feature 下运行（纯解析面零外部依赖）；broker 行为面归 e2e
//! （scripts/by-stream-e2e.sh，无 broker 环境不做 connect/poll 断言）。

use rena_server::stream_kafka::{
    parse_stream_spec, KafkaStreamConfig, StreamFormatCli, StreamFromCli, MAX_STREAM_BATCH,
};
use rena_storage::stream::{StreamFormat, StreamFrom, DEFAULT_STREAM_BATCH_SIZE};

/// SRV-KF-001 合法全参：全字段精确映射（覆盖: ADR-BY4 配置面正例）
#[test]
fn srv_kf_001_full_spec() {
    let cfg = parse_stream_spec(
        "orders=broker1:9092,broker2:9092/topic-a?from=latest&format=turtle&batch=100&partition=3",
    )
    .expect("合法全参 spec 必须解析成功");
    assert_eq!(
        cfg,
        KafkaStreamConfig {
            name: "orders".to_string(),
            brokers: vec!["broker1:9092".to_string(), "broker2:9092".to_string()],
            topic: "topic-a".to_string(),
            partition: 3,
            from: StreamFromCli::Latest,
            format: StreamFormatCli::Turtle,
            batch: 100,
        }
    );
}

/// SRV-KF-002 最小 spec 缺省值：partition=0 / from=earliest /
/// format=ntriples / batch=500（覆盖: ADR-BY4 缺省面 + spec §6 诚实口径）
#[test]
fn srv_kf_002_minimal_defaults() {
    let cfg = parse_stream_spec("s1=localhost:9092/t1").expect("最小 spec 必须解析成功");
    assert_eq!(
        cfg,
        KafkaStreamConfig {
            name: "s1".to_string(),
            brokers: vec!["localhost:9092".to_string()],
            topic: "t1".to_string(),
            partition: 0,
            from: StreamFromCli::Earliest,
            format: StreamFormatCli::NTriples,
            batch: DEFAULT_STREAM_BATCH_SIZE,
        }
    );
    // 缺省值与 storage 侧单源咬合（500 = DEFAULT_STREAM_BATCH_SIZE）
    assert_eq!(DEFAULT_STREAM_BATCH_SIZE, 500);
}

/// SRV-KF-003 流名白名单：空 / 非法字符（冒号——图 IRI 段分隔符）/ 超长
/// （覆盖: ADR-BY4 流名白名单 [A-Za-z0-9_-]{1,64}）
#[test]
fn srv_kf_003_bad_name() {
    let err = parse_stream_spec("=b:9092/t").unwrap_err();
    assert_eq!(err, "流名为空（要求 [A-Za-z0-9_-]{1,64}，进命名图 IRI 段）");
    let err = parse_stream_spec("bad:name=b:9092/t").unwrap_err();
    assert_eq!(err, "流名含非法字符（仅允许 [A-Za-z0-9_-]）：\"bad:name\"");
    let long = "a".repeat(65);
    let err = parse_stream_spec(&format!("{long}=b:9092/t")).unwrap_err();
    assert_eq!(err, format!("流名超长（65 字符 > 64 上限）：{long:?}"));
    // 白名单内字符全通过（含数字/下划线/连字符，恰 64 字符）
    let ok64 = format!("{}=b:9092/t", "A-z_09".repeat(10) + "A-z_");
    assert_eq!(ok64.split('=').next().unwrap().len(), 64);
    parse_stream_spec(&ok64).expect("64 字符白名单名必须解析成功");
}

/// SRV-KF-004 缺 '='（覆盖: ADR-BY4 形态校验）
#[test]
fn srv_kf_004_missing_equals() {
    let err = parse_stream_spec("no-equals-sign").unwrap_err();
    assert_eq!(
        err,
        "stream spec 缺 '='（形态 <name>=<brokers>/<topic>[?from=..&format=..&batch=..&partition=..]）：\"no-equals-sign\""
    );
}

/// SRV-KF-005 目标缺 '/'（覆盖: ADR-BY4 形态校验）
#[test]
fn srv_kf_005_missing_slash() {
    let err = parse_stream_spec("s=broker:9092").unwrap_err();
    assert_eq!(
        err,
        "stream spec 目标缺 '/'（<brokers>/<topic>）：\"broker:9092\""
    );
}

/// SRV-KF-006 brokers/topic 空段矩阵（覆盖: ADR-BY4 形态校验）
#[test]
fn srv_kf_006_empty_segments() {
    let err = parse_stream_spec("s=/t").unwrap_err();
    assert_eq!(err, "brokers 为空（逗号分隔 host:port 列表，至少一个）");
    let err = parse_stream_spec("s=a:9092,,b:9092/t").unwrap_err();
    assert_eq!(
        err,
        "brokers 含空段（逗号分隔 host:port）：\"a:9092,,b:9092\""
    );
    let err = parse_stream_spec("s=b:9092/").unwrap_err();
    assert_eq!(err, "topic 为空");
    let err = parse_stream_spec("s=b:9092/t/extra").unwrap_err();
    assert_eq!(err, "topic 含 '/'（单 topic 名）：\"t/extra\"");
}

/// SRV-KF-007 未知参数 fail-closed（覆盖: ADR-BY4 「未知参数 fail-closed」）
#[test]
fn srv_kf_007_unknown_key() {
    let err = parse_stream_spec("s=b:9092/t?foo=1").unwrap_err();
    assert_eq!(
        err,
        "未知 stream 参数：\"foo\"（允许 from/format/batch/partition）"
    );
    // 参数对缺 '='（含空参数段形态 `?from=latest&`）
    let err = parse_stream_spec("s=b:9092/t?from=latest&").unwrap_err();
    assert_eq!(err, "stream 参数缺 '='：\"\"");
}

/// SRV-KF-008 from 参数：两合法值 + 非法值 + 重复参数（覆盖: ADR-BY3
/// from=earliest|latest 配置面）
#[test]
fn srv_kf_008_from_param() {
    assert_eq!(
        parse_stream_spec("s=b/t?from=earliest").unwrap().from,
        StreamFromCli::Earliest
    );
    assert_eq!(
        parse_stream_spec("s=b/t?from=latest").unwrap().from,
        StreamFromCli::Latest
    );
    let err = parse_stream_spec("s=b/t?from=middle").unwrap_err();
    assert_eq!(err, "from 取值非法：\"middle\"（允许 earliest|latest）");
    let err = parse_stream_spec("s=b/t?from=latest&from=earliest").unwrap_err();
    assert_eq!(err, "重复 stream 参数：\"from\"");
}

/// SRV-KF-009 format 参数：ntriples/nt/turtle 三合法形态 + 非法值
/// （覆盖: spec §1.2-④ 消息格式配置面）
#[test]
fn srv_kf_009_format_param() {
    assert_eq!(
        parse_stream_spec("s=b/t?format=ntriples").unwrap().format,
        StreamFormatCli::NTriples
    );
    assert_eq!(
        parse_stream_spec("s=b/t?format=nt").unwrap().format,
        StreamFormatCli::NTriples
    );
    assert_eq!(
        parse_stream_spec("s=b/t?format=turtle").unwrap().format,
        StreamFormatCli::Turtle
    );
    let err = parse_stream_spec("s=b/t?format=jsonld").unwrap_err();
    assert_eq!(
        err,
        "format 取值非法：\"jsonld\"（允许 ntriples|nt|turtle）"
    );
}

/// SRV-KF-010 batch 参数：边界 1 / 10_000 通过，0 / 10_001 越界，
/// 非数非法（覆盖: ADR-BY4 batch 上限护栏）
#[test]
fn srv_kf_010_batch_bounds() {
    assert_eq!(parse_stream_spec("s=b/t?batch=1").unwrap().batch, 1);
    assert_eq!(
        parse_stream_spec("s=b/t?batch=10000").unwrap().batch,
        MAX_STREAM_BATCH
    );
    let err = parse_stream_spec("s=b/t?batch=0").unwrap_err();
    assert_eq!(err, "batch 越界：0（允许 1..=10000）");
    let err = parse_stream_spec("s=b/t?batch=10001").unwrap_err();
    assert_eq!(err, "batch 越界：10001（允许 1..=10000）");
    let err = parse_stream_spec("s=b/t?batch=abc").unwrap_err();
    assert_eq!(err, "batch 取值非法：\"abc\"（1..=10000 整数）");
}

/// SRV-KF-011 partition 参数：负值 / 非数非法，0 与正整数通过
/// （覆盖: ADR-BY7-① 单分区边界——绑所绑分区）
#[test]
fn srv_kf_011_partition_param() {
    assert_eq!(parse_stream_spec("s=b/t?partition=0").unwrap().partition, 0);
    assert_eq!(parse_stream_spec("s=b/t?partition=7").unwrap().partition, 7);
    let err = parse_stream_spec("s=b/t?partition=-1").unwrap_err();
    assert_eq!(err, "partition 取值非法：-1（必须 >= 0）");
    let err = parse_stream_spec("s=b/t?partition=x").unwrap_err();
    assert_eq!(err, "partition 取值非法：\"x\"（非负整数）");
}

/// SRV-KF-012 CLI 枚举 → 引擎枚举映射（覆盖: 装配层接线单源——
/// rena-storage StreamFrom/StreamFormat 零漂移）
#[test]
fn srv_kf_012_engine_mapping() {
    assert_eq!(StreamFromCli::Earliest.to_engine(), StreamFrom::Earliest);
    assert_eq!(StreamFromCli::Latest.to_engine(), StreamFrom::Latest);
    assert_eq!(
        StreamFormatCli::NTriples.to_engine(),
        StreamFormat::NTriples
    );
    assert_eq!(StreamFormatCli::Turtle.to_engine(), StreamFormat::Turtle);
}
