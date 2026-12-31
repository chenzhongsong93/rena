//! 批 CE Wave 2b（P3 #14 移门回拉）：多模态 shapes 库测试（SHC-180~185，
//! 测试设计 §2.3 批 CE 面——引用层 SHACL 校验件）。

mod common;
use common::validate_str;

const SHAPES: &str = include_str!("../shapes/media.ttl");

const GOOD: &str = r#"@prefix mm: <https://rena.dev/mm#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
<http://ex.org/m1> a mm:MediaObject ;
    mm:mediaUrl <https://cdn.ex.org/m1.png> ;
    mm:mediaType "image/png" ;
    mm:fieldOf <https://rena.dev/ns#embedding> .
"#;

// 覆盖:§2.3 SHC-180
#[test]
fn shc180_media_shapes_valid_instance_conforms() {
    let report = validate_str(GOOD, SHAPES);
    assert!(report.conforms, "合法媒体引用须通过: {:?}", report);
}

// 覆盖:§2.3 SHC-181
#[test]
fn shc181_media_shapes_missing_url_violates() {
    let bad = r#"@prefix mm: <https://rena.dev/mm#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
<http://ex.org/m2> a mm:MediaObject ; mm:mediaType "image/png" .
"#;
    let report = validate_str(bad, SHAPES);
    assert!(!report.conforms, "缺 mediaUrl 须违例");
}

// 覆盖:§2.3 SHC-182
#[test]
fn shc182_media_shapes_literal_url_violates() {
    // mediaUrl 必须 IRI（blob 不入库——字面量内容形态直接违例）
    let bad = r#"@prefix mm: <https://rena.dev/mm#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
<http://ex.org/m3> a mm:MediaObject ;
    mm:mediaUrl "iVBORw0KGgo..." ;
    mm:mediaType "image/png" .
"#;
    let report = validate_str(bad, SHAPES);
    assert!(!report.conforms, "字面量 mediaUrl 须违例（nodeKind IRI）");
}

// 覆盖:§2.3 SHC-183
#[test]
fn shc183_media_shapes_duplicate_type_violates() {
    let bad = r#"@prefix mm: <https://rena.dev/mm#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
<http://ex.org/m4> a mm:MediaObject ;
    mm:mediaUrl <https://cdn.ex.org/m4.png> ;
    mm:mediaType "image/png" ;
    mm:mediaType "image/jpeg" .
"#;
    let report = validate_str(bad, SHAPES);
    assert!(!report.conforms, "双 mediaType 须违例（maxCount 1）");
}

// 覆盖:§2.3 SHC-184
#[test]
fn shc184_media_shapes_optional_field_absent_ok() {
    let ok = r#"@prefix mm: <https://rena.dev/mm#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
<http://ex.org/m5> a mm:MediaObject ;
    mm:mediaUrl <https://cdn.ex.org/m5.png> ;
    mm:mediaType "image/png" .
"#;
    let report = validate_str(ok, SHAPES);
    assert!(report.conforms, "fieldOf 可选缺席不违例");
}
