## 已知 parser bug（修复追踪）

> 本段由 runner 读取并追加到报告末尾（非设计裁剪单类别，不豁免；adj 仍 ≥95% 时门禁 PASS，但 bug 须在 v2 前修）。

### trig

- `#trig-graph-bad-09` [Neg]：已修（0.3.1 候选，2026-10-09）。
  - 根因：graph_statement 接受块内 PREFIX/BASE，并允许缺句点的 triple 接任意下一个 token。
    修复拒绝块内 PREFIX/BASE/@prefix/@base，缺句点时必须紧接右花括号。
    原始 vendored bad09 回归由红转绿；合法 final-dot 省略及 CR/LF/CRLF lexical 保真通过。
    LF evaluation 另一红灯来自 Windows 自动 CRLF 检出，语料已恢复 Git blob 字节并由 -text 钉定；
    不改变 parser literal、不添加豁免、不修改 runner 采样。证据见 docs/ledger/rena-031-trig-conformance-fix.md。

### rdfxml

- `#rdfms-empty-property-elements-test015` / `#rdfms-not-id-and-resource-attr-test002`
  - 已修（v1）：property 元素含 property attribute 时对象为隐式 bnode / rdf:resource 对象
    挂额外属性（原实现误挂新 bnode 或漏挂）。修复见 rdfxml.rs handle_prop。
