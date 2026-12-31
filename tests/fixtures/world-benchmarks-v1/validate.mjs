#!/usr/bin/env node
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(root, '..', '..', '..');

const readJson = rel => JSON.parse(readFileSync(join(root, rel), 'utf8'));
const readText = rel => readFileSync(join(root, rel), 'utf8');

// 1. Validate Guandu benchmark (Anchor 1)
const ttl = readText('guandu-supply-v1/world.ttl');
for (const token of ['@prefix gd:', '@prefix cog:', 'gd:CaoGuanduCamp', 'gd:YuanYangwuCamp', 'gd:WuchaoDepot', 'gd:Route_WuchaoToYangwu', 'cog:Assertion']) {
  assert.ok(ttl.includes(token), `guandu world.ttl missing token: ${token}`);
}
const gdMech = readJson('guandu-supply-v1/mechanisms.json');
assert.equal(gdMech.contract, 'rena-world-mechanisms/1');
assert.ok(Array.isArray(gdMech.flow_templates) && gdMech.flow_templates.length >= 3);
assert.ok(Array.isArray(gdMech.threshold_rules) && gdMech.threshold_rules.length >= 2);
assert.ok(Array.isArray(gdMech.action_schemas) && gdMech.action_schemas.length >= 4);

const gdScenarios = readJson('guandu-supply-v1/scenarios.json');
assert.equal(gdScenarios.contract, 'rena-world-scenarios/1');
assert.equal(gdScenarios.scenarios.length, 3);
const isoScenario = gdScenarios.scenarios.find(s => s.id === 'S3_isomorphic_anonymized');
assert.ok(isoScenario, 'Missing S3_isomorphic_anonymized');
const isoPayloadText = JSON.stringify({
  description: isoScenario.description,
  goal: isoScenario.goal,
  initial_overrides: isoScenario.initial_overrides,
  mapped_targets: Object.values(isoScenario.entity_map),
});
for (const leaked of ['曹操', '袁绍', '乌巢', '官渡', '许攸', '张郃', '沮授', 'CaoCao', 'YuanShao', 'Wuchao']) {
  assert.ok(!isoPayloadText.includes(leaked), `S3 anonymized target leaked source name: ${leaked}`);
}

const gdOracle = readJson('guandu-supply-v1/oracle.json');
assert.equal(gdOracle.contract, 'rena-world-oracle/1');
const s1Check = gdOracle.independent_math_checks.S1_canon_wuchao_raid;
assert.equal(s1Check.expected_famine_panic_day, 9.0);
const s2Check = gdOracle.independent_math_checks.S2_counterfactual_jushou_reinforce;
assert.equal(s2Check.expected_famine_panic_day_if_cut_at_day_1, 10.125);

// 2. Validate Archive Variants anchor (Anchor 2)
const archiveSpec = readJson('archive-variants-v1/spec.json');
assert.equal(archiveSpec.contract, 'rena-world-archive-variants-anchor/1');
assert.equal(archiveSpec.variants.length, 7);
for (const refPath of Object.values(archiveSpec.source_fixtures)) {
  const abs = resolve(join(root, 'archive-variants-v1'), refPath);
  assert.ok(existsSync(abs), `archive-variants-v1 missing referenced file: ${refPath}`);
}
assert.equal(archiveSpec.m2_acceptance_targets.feasible_variants_solved_by_rena_planner, '5/5');

// 3. Validate Jueqinggu benchmark & copyright isolation (Anchor 3)
const mountSchema = readJson('jueqinggu-epistemic-v1/local-mount-schema.json');
assert.equal(mountSchema.properties.mount_env_var.const, 'RENA_PRIVATE_BENCHMARK_CORPUS_DIR');
const jqIso = readJson('jueqinggu-epistemic-v1/isomorphic-counterfactual.json');
assert.equal(jqIso.contract, 'rena-world-isomorphic-benchmark/1');
assert.ok(Array.isArray(jqIso.initial_epistemic_ledger) && jqIso.initial_epistemic_ledger.length >= 3);
assert.ok(Array.isArray(jqIso.counterfactual_perturbations) && jqIso.counterfactual_perturbations.length >= 1);

const jqAllText = readText('jueqinggu-epistemic-v1/isomorphic-counterfactual.json') + '\n' + readText('jueqinggu-epistemic-v1/local-mount-schema.json');
for (const forbiddenName of ['杨过', '小龙女', '公孙止', '裘千尺', '黄蓉', '郭襄', '李莫愁', '天竺', '情花', '断肠草', '绝情丹', '南海神尼']) {
  assert.ok(!jqAllText.includes(forbiddenName), `Copyright/memorization leak in jueqinggu JSON: ${forbiddenName}`);
}

// 4. Validate Datacenter Thermal benchmark (Anchor 4 - cyber-physical industrial)
const dcTtl = readText('datacenter-thermal-v1/world.ttl');
for (const token of ['@prefix dc:', 'dc:RackA', 'dc:LoopPrimary', 'dc:LoopBackup', 'dc:OpsLead', 'cog:Assertion']) {
  assert.ok(dcTtl.includes(token), `datacenter world.ttl missing token: ${token}`);
}
const dcMech = readJson('datacenter-thermal-v1/mechanisms.json');
assert.equal(dcMech.contract, 'rena-world-mechanisms/1');
assert.ok(Array.isArray(dcMech.flow_templates) && dcMech.flow_templates.length >= 2);
assert.ok(Array.isArray(dcMech.threshold_rules) && dcMech.threshold_rules.length >= 1);
assert.ok(Array.isArray(dcMech.action_schemas) && dcMech.action_schemas.length >= 3);

// 5. Validate Supply-Chain Bullwhip benchmark (Anchor 5 - logistics/enterprise)
const scTtl = readText('supply-chain-bullwhip-v1/world.ttl');
for (const token of ['@prefix sc:', 'sc:PortHub', 'sc:EmergencyReserve', 'sc:RegionalHub', 'sc:SeaLink', 'sc:AirBridge']) {
  assert.ok(scTtl.includes(token), `supply-chain world.ttl missing token: ${token}`);
}
const scMech = readJson('supply-chain-bullwhip-v1/mechanisms.json');
assert.equal(scMech.contract, 'rena-world-mechanisms/1');
assert.ok(Array.isArray(scMech.flow_templates) && scMech.flow_templates.length >= 2);
assert.ok(Array.isArray(scMech.threshold_rules) && scMech.threshold_rules.length >= 1);
assert.ok(Array.isArray(scMech.action_schemas) && scMech.action_schemas.length >= 3);

// 6. Validate 3 narrative scenario benchmarks (`rena-narrative-world/1`)
for (const [sub, id, prefix] of [
  ['jubensha-mystery-v1', 'jubensha_clocktower_v1', 'jb'],
  ['escape-room-v1', 'escape_submarine_v1', 'esc'],
  ['rpg-quest-branch-v1', 'rpg_starport_v1', 'rpg'],
]) {
  const doc = readJson(`${sub}/narrative.json`);
  assert.equal(doc.contract, 'rena-narrative-world/1', `${sub} invalid contract`);
  assert.equal(doc.world_id, id, `${sub} unexpected world_id`);
  assert.equal(doc.prefix, prefix, `${sub} unexpected prefix`);
  assert.ok(Array.isArray(doc.locations) && doc.locations.length >= 3, `${sub} missing locations`);
  assert.ok(Array.isArray(doc.actors) && doc.actors.length >= 1, `${sub} missing actors`);
}

// 7. Ensure no host-specific absolute drive paths leaked into benchmark manifests
for (const rel of [
  'README.md',
  'guandu-supply-v1/world.ttl',
  'guandu-supply-v1/mechanisms.json',
  'guandu-supply-v1/scenarios.json',
  'guandu-supply-v1/oracle.json',
  'archive-variants-v1/spec.json',
  'jueqinggu-epistemic-v1/README.md',
  'jueqinggu-epistemic-v1/local-mount-schema.json',
  'jueqinggu-epistemic-v1/isomorphic-counterfactual.json',
  'datacenter-thermal-v1/README.md',
  'datacenter-thermal-v1/world.ttl',
  'datacenter-thermal-v1/mechanisms.json',
  'supply-chain-bullwhip-v1/README.md',
  'supply-chain-bullwhip-v1/world.ttl',
  'supply-chain-bullwhip-v1/mechanisms.json',
  'jubensha-mystery-v1/README.md',
  'jubensha-mystery-v1/narrative.json',
  'escape-room-v1/README.md',
  'escape-room-v1/narrative.json',
  'rpg-quest-branch-v1/README.md',
  'rpg-quest-branch-v1/narrative.json',
]) {
  const txt = readText(rel);
  assert.ok(!/[A-Za-z]:[\\/]/.test(txt.replace(/https?:\/\//g, '')) && !txt.includes('/mnt/'), `Host absolute path leaked in ${rel}`);
  assert.ok(existsSync(join(repoRoot, 'tests/fixtures/world-benchmarks-v1', rel)));
}

console.log(JSON.stringify({
  status: 'pass',
  anchors: [
    'guandu-supply-v1',
    'archive-variants-v1',
    'jueqinggu-epistemic-v1',
    'datacenter-thermal-v1',
    'supply-chain-bullwhip-v1',
  ],
  narrative_scenarios: [
    'jubensha-mystery-v1',
    'escape-room-v1',
    'rpg-quest-branch-v1',
  ],
  guandu_s1_panic_day: s1Check.expected_famine_panic_day,
  guandu_s2_panic_day: s2Check.expected_famine_panic_day_if_cut_at_day_1,
  archive_variants: archiveSpec.variants.length,
}, null, 2));
