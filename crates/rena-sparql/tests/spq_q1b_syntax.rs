//! v2 批 Q1b T1 红锁：SPARQL 1.2 triple term 语法面残余（SPQ-135~138）
//!
//! 覆盖（ADR-Q1b-1/2）：
//! - SPQ-135 普通三元组 annotation 序列全形态：`~` reifier 尾挂三形态（iri/bnode/裸 fresh）+ 多 reifier/多块混排序列（annotation-reifier-01~09 + annotation-reifier-multiple-01~10 套件锚，语法 = `(reifier | block)*` 挂最近 reifier/无则 fresh/块后重置——镜像批 P 数据面 turtle.rs [35] 语义）；
//! - SPQ-136 tt/reified 成员项词法：`[]` 空 bnode（模式位 fresh var）、`true`/`false` 布尔字面量、谓语位 `a`（bnode-*-03/compound-*/basic-8/triple-on-triple-terms 套件锚）；
//! - SPQ-137 BGP 模式位 tt 主语嵌套 tt 放宽（nested-tripleterm-02 锚）；
//! - SPQ-138 负例边界保持：数据/表达式位（VALUES/BIND）嵌套 tt 主语仍拒（tripleterm-subject-01~06）+ 字面量主语拒 + 集合主语拒（quoted-list-*）+ 路径谓语拒（quoted-path-*）——收严面不反向开口。

use rena_sparql::parser::parse_query;

fn ok(q: &str) {
    parse_query(q).unwrap_or_else(|e| panic!("应解析成功: {q:?} → {e}"));
}

fn err(q: &str) {
    assert!(parse_query(q).is_err(), "应解析失败: {q:?}");
}

// —— SPQ-135 普通三元组 annotation 序列（`~` 尾挂全形态） ——

#[test]
fn spq135_plain_triple_reifier_trail() {
    // 单 reifier iri（annotation-reifier-multiple-01/06 形态）
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o ~ :iri . }");
    // reifier + block（annotation-reifier-01 形态）
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o ~ :iri {| :r ?Z |} . }");
    // reifier bnode（annotation-reifier-03 形态）
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o ~ _:bnode {| ?q ?z |} }");
    // 裸 `~`（fresh reifier，数据面 rt-07/08 同形态）
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o ~ {| :r ?Z |} . }");
    // 多 reifier 序列无块（multiple-05 形态）
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o ~ :iri1 ~ :iri2 {| :r1 ?Z1 |} {| :r2 ?Z2 |} {| :r3 ?Z3 |} . }");
    // reifier+块混排长序列（multiple-10 形态：CONSTRUCT WHERE 体）
    ok("PREFIX : <http://example.com/ns#>\nCONSTRUCT WHERE { ?s ?p ?o ~ :iri1 ~ :iri2 {| :r1 ?Z1 |} {| :r2 ?Z2 |} ~ :iri3 {| :r3 ?Z3 |} . }");
    // 块内谓宾富形态：路径 / bnode 属性列表 / 嵌套 reified（annotation-reifier-02/04/06/07 形态）
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o ~ :iri {| :source [ :graph <http://example/g> ; :sc 0.5 ] |} . }");
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o ~ :iri {| ?q <<:s1 :p1 ?z>> |} . }");
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o ~ :iri {| :r/:q 'ABC' |} . }");
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o ~ :iri {| :r [ :p1|:p2 'ABC'] |} . }");
    // 反证：`~` 后随非法项仍拒
    err("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o ~ 123 . }");
}

// —— SPQ-136 tt/reified 成员项词法（`[]`/`true`/`false`/`a`） ——

#[test]
fn spq136_tt_member_lexical() {
    // `[]` 空 bnode 成员（bnode-anonreifier-03 / bnode-reifier-03 / bnode-tripleterm-03）
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { <<[] :p [] >> :q :z . }");
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { <<[] :p [] ~ :iri >> :q :z . }");
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { <<([] :p [] )>> :q :z . }");
    // 布尔字面量成员（basic-8 / pattern-10/11 形态）
    ok("PREFIX : <http://example/>\nSELECT ?s WHERE { VALUES ?o { <<( :s :p true )>> } ?s :p ?o . }");
    ok("PREFIX : <http://example/>\nSELECT DISTINCT ?s WHERE { { <<?s ?p true>> ?p2 ?z } }");
    // 谓语位 `a`（triple-on-triple-terms 形态：VALUES 数据位 tt 谓语 `a`）
    ok("PREFIX : <http://example/>\nSELECT ?s WHERE { VALUES ?t { <<(:x a :z)>> } }");
    ok("PREFIX : <http://example/>\nSELECT * { ?s ?p <<( :x a :z )>> }");
    // 反证：非空属性列表 `[ :p :o ]` 成员仍拒（quoted-list-subject-* 边界近邻形态）
    err("PREFIX : <http://example.com/ns#>\nSELECT * { <<([ :p2 :o2 ]) :p :o >> :q :z . }");
}

// —— SPQ-137 BGP 模式位 tt 主语嵌套 tt（放宽） ——

#[test]
fn spq137_nested_tt_subject_pattern_position() {
    // nested-tripleterm-02 形态：BGP 模式位 tt 主语可嵌套 tt
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { <<(?S :p :o )>> :r :z . <<( <<(?S :p :o )>> :r :z )>> :q 1 . }");
    // compound-tripleterm-subject 形态：嵌套 tt 主语 + object 位嵌套
    ok("PREFIX : <http://example.com/ns#>\nSELECT * { <<( <<(:x ?R :z )>> :p <<(:a :b [] )>> )>> :q <<( <<([] ?R :z )>> :p <<(:a :b [] )>> )>> . }");
}

// —— SPQ-138 负例边界保持（收严面零漂移） ——

#[test]
fn spq138_negative_boundary_holds() {
    // 数据位（VALUES）嵌套 tt 主语仍拒（tripleterm-subject-01/02 形态）
    err("PREFIX : <http://example.com/ns#>\nSELECT * { VALUES ?x { <<( <<(:s :p :o )>> :q :z )>> } }");
    err("PREFIX : <http://example.com/ns#>\nSELECT * { VALUES (?x ?y) { ( <<( <<(:s :p :o )>> :q :z )>> 1 ) } }");
    // 表达式位（BIND）嵌套 tt 主语仍拒（tripleterm-subject-03 形态）
    err("PREFIX : <http://example.com/ns#>\nSELECT * { BIND( <<( <<(:s :p :o )>> :q :z )>> AS ?X ) }");
    // 字面量主语全位拒（tripleterm-subject-04~06 形态）
    err("PREFIX : <http://example.com/ns#>\nSELECT * { VALUES ?x { <<( \"literal\" :q :z )>> } }");
    err("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p <<( \"literal\" :q :z )>> }");
    // 集合主语拒（quoted-list-subject-tripleterm 形态）
    err("PREFIX : <http://example.com/ns#>\nSELECT * { <<((\"abc\") :p :o )>> :q 123 . }");
    // 路径谓语拒（quoted-path-tripleterm / quoted-path-bind-tripleterm 形态）
    err("PREFIX : <http://example/>\nSELECT * WHERE { <<(?s :p/:q ?o)>>. }");
    err("PREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o . BIND(<<( ?s :p/:q ?o )>> AS ?t ) }");
}
