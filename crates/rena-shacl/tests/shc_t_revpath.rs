//! 批 T T8 行为锁：Debt #15① 清偿——复杂内层逆路径 ReverseIndex + 反向求值
//! （ADR-T8）。锁定反向索引求值面正确性：序列逆/逆嵌序列/逆闭包/双逆/零一逆。
//!
//! 编号段：SHC-176~178。

mod common;
use common::validate_str;

// 覆盖:Debt #15① 清偿锁①（SHC-176：Inverse(Sequence) 反向两级解析 + 负向对照）
#[test]
fn shc176_inverse_sequence_values() {
    let data = "@prefix : <http://ex.org/> .\n\
                :x1 :p :y1 . :y1 :q :f .\n\
                :x2 :p :y2 . :y2 :q :g .\n";
    // ^( :p :q ) 于 :f = { s | s :p y, y :q :f } = { :x1 }
    let ok = "@prefix : <http://ex.org/> . @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
              :S a sh:NodeShape ; sh:targetNode :f ;\n\
              sh:property [ sh:path [ sh:inversePath ( :p :q ) ] ; sh:hasValue :x1 ] .\n";
    let rep = validate_str(data, ok);
    assert!(rep.conforms, "逆序列应解析出 :x1: {:?}", rep.results);
    // 负向对照：:x2 经 :y2 到 :g，不在 :f 的逆像中
    let bad = "@prefix : <http://ex.org/> . @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
               :S a sh:NodeShape ; sh:targetNode :f ;\n\
               sh:property [ sh:path [ sh:inversePath ( :p :q ) ] ; sh:hasValue :x2 ] .\n";
    let rep = validate_str(data, bad);
    assert!(!rep.conforms, ":x2 不得误入 :f 的逆像");
}

// 覆盖:Debt #15① 清偿锁②（SHC-177：序列内嵌逆步 + 逆传递闭包〔反向 BFS〕）
#[test]
fn shc177_mixed_and_inverse_closure() {
    let data = "@prefix : <http://ex.org/> .\n\
                :f :r :a . :b :s :a .\n\
                :c1 :k :c2 . :c2 :k :c3 .\n";
    // ( :r ^:s ) 于 :f：:f :r :a，:a 逆 :s → :b
    let mixed = "@prefix : <http://ex.org/> . @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
                 :S a sh:NodeShape ; sh:targetNode :f ;\n\
                 sh:property [ sh:path ( :r [ sh:inversePath :s ] ) ; sh:hasValue :b ] .\n";
    let rep = validate_str(data, mixed);
    assert!(rep.conforms, "序列内逆步应解析出 :b: {:?}", rep.results);
    // ^:k+ 于 :c3 = { :c2, :c1 }（反向 BFS 逐级）
    let closure = "@prefix : <http://ex.org/> . @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
                   :S a sh:NodeShape ; sh:targetNode :c3 ;\n\
                   sh:property [ sh:path [ sh:oneOrMorePath [ sh:inversePath :k ] ] ;\n\
                   sh:hasValue :c1, :c2 ] .\n";
    let rep = validate_str(data, closure);
    assert!(rep.conforms, "逆闭包应含 :c1 与 :c2: {:?}", rep.results);
    // ^:k* 于 :c3 含自身（自反口径与前向臂一致）
    let refl = "@prefix : <http://ex.org/> . @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
                :S a sh:NodeShape ; sh:targetNode :c3 ;\n\
                sh:property [ sh:path [ sh:zeroOrMorePath [ sh:inversePath :k ] ] ;\n\
                sh:hasValue :c3 ] .\n";
    let rep = validate_str(data, refl);
    assert!(
        rep.conforms,
        "逆 zeroOrMore 应含 focus 自身: {:?}",
        rep.results
    );
}

// 覆盖:Debt #15① 清偿锁③（SHC-178：双重取逆 ≡ 前向 + 零一逆含自身 + 替代并集）
#[test]
fn shc178_double_inverse_and_zeroone() {
    let data = "@prefix : <http://ex.org/> .\n:f :p :v . :w :p :f .\n";
    // ^(^:p) ≡ :p：:f → :v
    let dbl = "@prefix : <http://ex.org/> . @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
               :S a sh:NodeShape ; sh:targetNode :f ;\n\
               sh:property [ sh:path [ sh:inversePath [ sh:inversePath :p ] ] ;\n\
               sh:hasValue :v ] .\n";
    let rep = validate_str(data, dbl);
    assert!(rep.conforms, "双逆应等同前向: {:?}", rep.results);
    // (^:p)? 于 :f = { :f, :w }（含自身）
    let zo = "@prefix : <http://ex.org/> . @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
              :S a sh:NodeShape ; sh:targetNode :f ;\n\
              sh:property [ sh:path [ sh:zeroOrOnePath [ sh:inversePath :p ] ] ;\n\
              sh:hasValue :f, :w ] .\n";
    let rep = validate_str(data, zo);
    assert!(rep.conforms, "零一逆应含自身与 :w: {:?}", rep.results);
    // 替代臂并集：(^:p | :p) 于 :f = { :w, :v }（Turtle 形态 = sh:alternativePath 列表）
    let alt = "@prefix : <http://ex.org/> . @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
               :S a sh:NodeShape ; sh:targetNode :f ;\n\
               sh:property [ sh:path [ sh:alternativePath ( [ sh:inversePath :p ] :p ) ] ;\n\
               sh:hasValue :v, :w ] .\n";
    let rep = validate_str(data, alt);
    assert!(rep.conforms, "替代臂并集应含 :v 与 :w: {:?}", rep.results);
}
