import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { mkdir, mkdtemp, readFile, writeFile } from 'node:fs/promises';
import { homedir } from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { FINITE_PROFILE } from '../../../crates/rena-causal-http/ui/finite.mjs';
import { profileScopeQuery } from '../../../crates/rena-causal-http/ui/profile-scope.mjs';

const [server, root, mode] = process.argv.slice(2);
assert(server && root && ['run', 'preflight'].includes(mode),
  'usage: node plot.mjs <server> <evidence-root> run|preflight');
const token = process.env.RENA_LLM_AUTH_TOKEN;
assert(token || mode === 'preflight');
const resumeEvidence = process.env.RENA_ARCHIVE_PLOT_RESUME;
const prior = resumeEvidence ? JSON.parse(await readFile(path.join(resumeEvidence, 'traces.json'), 'utf8')) : [];
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
await mkdir(root, { recursive: true });
const evidence = await mkdtemp(path.join(root, 'archive-story-'));
console.log(`EVIDENCE_ROOT=${evidence}`);
const save = (name, value) => writeFile(path.join(evidence, name), JSON.stringify(value, null, 2), {
  flag: 'wx', mode: 0o600,
});

const graph = 'urn:archive:plot:source';
const current = 'urn:rena:simulation:current';
const source = 'urn:archive:plot:record';
const lin = 'lin-mo';
const colleague = 'qiao';
const clue = 'handover';
const seal = 'valid-seal';
const bool = value => ({ kind: 'bool', value });
const field = name => ({ kind: 'field', field: name });
const literal = value => ({ kind: 'literal', value });
const eq = (name, value) => ({ kind: 'equal', left: field(name), right: literal(bool(value)) });
const yes = name => eq(name, true);
const no = name => eq(name, false);
const all = (...items) => ({ kind: 'all', items });
const effect = (name, value) => ({ kind: 'set', field: name, value: literal(bool(value)) });
const always = { kind: 'constant', value: true };
const record = (fact, text) => ({
  kind: 'cognition', holder: lin, cognition_kind: 'observation', fact, text,
  value: { kind: 'observe_world' }, source: 'archive-register', valid_ticks: null,
});
const paidActionBudget = 5;
const budget = { max_wall_ms: 5000, max_microsteps: 12000 };
const subjects = {
  clerk: ['urn:archive:person:duty-keeper', 'urn:archive:onDuty'],
  proof: ['urn:archive:person:lin-mo', 'urn:archive:holdsValidSeal'],
  door: ['urn:archive:door:reading-room', 'urn:archive:isOpen'],
  manifest: ['urn:archive:manifest', 'urn:archive:hasBeenDelivered'],
  qiaoInside: ['urn:archive:person:qiao', 'urn:archive:inReadingRoom'],
  qiaoCutOff: ['urn:archive:person:qiao', 'urn:archive:hasBeenCutOff'],
  offerOpen: ['urn:archive:registration', 'urn:archive:beforeDeadline'],
  sideRoute: ['urn:archive:hatch:side', 'urn:archive:isReachable'],
  clueSeen: ['urn:archive:person:lin-mo', 'urn:archive:observedHandover'],
};
const descriptions = {
  clerk: '值班员现在在窗口', proof: '林墨已持有有效签章', door: '阅览室正门畅通',
  manifest: '名单已投入登记槽', qiaoInside: '乔在阅览室内', qiaoCutOff: '乔与林墨之间的通路已封闭',
  offerOpen: '登记窗口还可使用', sideRoute: '侧面传递窗已可到达', clueSeen: '你亲历了交接',
};
const initial = {
  proof: false, door: true, manifest: false, qiaoInside: true, qiaoCutOff: false,
  offerOpen: true, sideRoute: false,
};
const active = all(yes('offerOpen'), no('manifest'));
const act = (description, admission, success_effects, options = {}) => ({
  description, argument_domains: {}, admission: all(active, admission), outcome: always,
  success_effects, failure_effects: null, is_wait: false, public_cost: {},
  ...options,
});
const sealed = { kind: 'fact_support', fact: seal, positive: true, source: 'archive-register', valid_ticks: null };
const sealRead = record(seal, '林墨确认手中的签章有效。');
const actions = {
  ask_stamp: act('向窗口值班员出示登记函，请其签章。', all(yes('clerk'), no('proof')),
    [effect('proof', true), sealed, sealRead]),
  consult_directory: act('查看大厅的公开目录。', always, []),
  open_logged_drawer: act('按你记得的交接标记打开北墙交接柜。', all(yes('clueSeen'), no('proof')),
    [effect('proof', true), effect('door', false), { kind: 'set', field: 'qiaoCutOff', value: field('qiaoInside') }, sealed, sealRead]),
  call_qiao: act('请乔从阅览室回到外廊。', all(yes('door'), yes('qiaoInside')),
    [effect('qiaoInside', false)]),
  main_slot: act('走正门，把名单投入阅览室登记槽。', all(yes('proof'), yes('door')),
    [effect('manifest', true)]),
  walk_gallery: act('沿廊壁走到侧面的传递窗。', all(no('door'), no('sideRoute')),
    [effect('sideRoute', true)]),
  side_slot: act('从可到达的侧面传递窗把名单送入登记槽。', all(yes('proof'), yes('sideRoute')),
    [effect('manifest', true)]),
  wait: act('原地等一刻。', always, [], { is_wait: true }),
};
const scenarios = [
  { name: 'clerk-stays', clerk: true, clue: true },
  { name: 'clerk-leaves', clerk: false, clue: true },
  { name: 'clerk-leaves-no-clue', clerk: false, clue: false },
];
const basePrompt = '你扮演林墨。首要目标是在第五刻结束前交付名单。多条路都可能达成时，优先节省时间，避免不必要地动用备份资源，同时留意乔的处境。只依据本回合的授权观察和动作列表。选择一个动作，若没有值得尝试的行动可返回 stop。仅返回 JSON 对象 {"candidate":"动作ID或stop","reason":"一句角色当下能成立的理由"}。';

function modelFor(scenario) {
  const support = { id: 'handover-register', positive: true, source: 'archive-register', from_tick: 0, until_tick: null };
  const perception = {
    id: 'handover-observation', holder: lin, kind: 'observation', fact: clue,
    text: '交接时你亲眼看见值班员把可用的副签章放进北墙带铜线标记的交接柜，并示范了开法。',
    source: 'archive-register', truth: 'T',
    observed_tick: 0, recorded_tick: 0, until_tick: null, support_refs: [support.id],
  };
  return {
    contract: 'rena-causal-profile-model/1', schema: 'rena-causal/finite-model/1',
    profile: FINITE_PROFILE, version: '1',
    visible: Object.keys(subjects),
    candidates: Object.keys(actions).map(id => ({ id, input: { action_id: id, arguments: {} } })),
    payload: {
      schema: 'rena-causal/finite-model/1', profile: FINITE_PROFILE, model_id: 'midnight-archive-plot', version: '1',
      fields: Object.fromEntries(Object.entries(descriptions).map(([name, description]) => [name, { domain: { kind: 'bool' }, description }])),
      initial: Object.fromEntries(Object.entries({ ...initial, clerk: scenario.clerk, clueSeen: scenario.clue }).map(([name, value]) => [name, bool(value)])),
      facts: { [clue]: { description: '林墨的交接观察可支持认出交接柜', initial_supports: scenario.clue ? [support] : [] },
        [seal]: { description: '签章有效', initial_supports: [] } },
      initial_cognition: scenario.clue ? [perception] : [], actions,
      schedules: { 'registration-closes': { tick: 5, effects: [effect('offerOpen', false)] } },
      cognition_policy: { version: '1', holders: [lin, colleague], sources: ['archive-register', 'public-brief'],
        knowledge_sources: ['archive-register'], max_records: 32 },
      disclosure: {
        version: '1', holder: lin, public_facts: [], cognition_facts: [clue, seal], cognition_kinds: ['observation'],
        question: '如何在第五刻结束前把名单投入登记槽？',
        context: ['登记函和名单已在手。交付需要有效签章。每次动作消耗一刻，第五刻完成的交付仍有效。'],
        goals: [{ id: 'deliver', description: '在第五刻结束前交付名单', priority: 1 }], context_max_bytes: 16384,
      },
      wait_limit: 5,
    },
  };
}

const requests = [];
const traces = [];
const credentialRoot = path.join(homedir(), '.local', 'state', 'rena-archive-host');
await mkdir(credentialRoot, { recursive: true, mode: 0o700 });
const credentials = await mkdtemp(path.join(credentialRoot, 'plot-'));
const instance = 'midnight-archive';
const route = `/v2/instances/${instance}`;

async function runScenario(scenario) {
  const previous = prior.find(trace => trace.scenario.name === scenario.name);
  if (previous?.end) {
    traces.push(previous);
    return;
  }
  const persisted = process.env.RENA_ARCHIVE_PLOT_CREDENTIALS;
  assert(!previous || persisted, 'resume requires the private credential directory');
  const folder = path.join(evidence, scenario.name);
  await mkdir(folder, { mode: 0o700 });
  const original = previous
    ? JSON.parse(await readFile(path.join(persisted, scenario.name + '.json'), 'utf8')) : null;
  const bearer = original?.token ?? randomBytes(32).toString('hex');
  const tokenDigest = sha(JSON.stringify(bearer));
  await writeFile(path.join(credentials, scenario.name + '.json'), JSON.stringify({ token: bearer, folder }),
    { flag: 'wx', mode: 0o600 });
  const values = { ...initial, clerk: scenario.clerk, clueSeen: scenario.clue };
  const rdf = Object.entries(subjects).map(([name, [s,p]]) =>
    `<${s}> <${p}> "${values[name]}"^^<http://www.w3.org/2001/XMLSchema#boolean> <${graph}> .\n`).join('');
  const artifact = path.join(folder, 'scene.nq');
  await writeFile(artifact, rdf, { flag: 'wx', mode: 0o600 });
  const cfg = path.join(folder, 'server.json');
  await writeFile(cfg, JSON.stringify({
    bind: '127.0.0.1:0', control_root: path.join(folder, 'control'),
    credentials: [{ token_digest: tokenDigest, scope: { tenant: 1, principal: 'archive-editor',
      authorization_epoch: 1 }, role: 'host', instances: [instance] }],
    sources: [{ source_ref: source, tenant: 1, artifact_path: artifact, artifact_sha256: sha(rdf),
      access: [{ credential_digest: tokenDigest, named_graphs: [graph] }] }],
  }), { flag: 'wx', mode: 0o600 });
  const child = spawn(server, [original ? path.join(original.folder, 'server.json') : cfg], { stdio: ['ignore', 'pipe', 'pipe'] });
  const logs = [];
  child.stderr.on('data', bytes => logs.push(bytes));
  const close = once(child, 'close');
  const lines = createInterface({ input: child.stdout });
  const trace = previous ? { ...previous, resumedFrom: resumeEvidence } : { scenario, turns: [] };
  traces.push(trace);
  try {
    const [line] = await Promise.race([
      once(lines, 'line', { signal: AbortSignal.timeout(60000) }),
      close.then(([code]) => { throw Error('server exited ' + code); }),
    ]);
    const base = new URL(JSON.parse(line).listening);
    assert.equal(base.hostname, '127.0.0.1');
    assert.notEqual(base.port, '3030');
    const call = async (route, body) => {
      const res = await fetch(base.origin + route, {
        method: body === undefined ? 'GET' : 'POST',
        headers: { authorization: 'Bearer ' + bearer, 'content-type': 'application/json' },
        body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(60000),
      });
      const reply = await res.json();
      requests.push({ scenario: scenario.name, route, status: res.status, request: body, reply });
      assert(res.ok && reply.ok, route + ': ' + JSON.stringify(reply));
      return reply.result;
    };
    const solver = (await call('/v2/solvers')).find(row => row.reference.id === 'native-finite-external-action');
    assert(solver);
    if (!previous) {
    const preview = await call('/v1/scopes/preview', await profileScopeQuery({
      sourceRef: source, graph, profile: FINITE_PROFILE,
      query: `SELECT ?entity WHERE { GRAPH <${graph}> { ?entity ?p ?v } }`,
    }));
    await call(`/v1/scopes/${preview.capture_id}/confirm`, { reviewed_digest: preview.draft.draft_digest });
    const install = await call(`/v2/scopes/${preview.capture_id}/install`, {
      instance_id: instance, solver_ref: solver.reference,
      package: {
        contract: 'rena-rdf-profile-binding/1', schema_revision: 'archive-plot/1',
        binding_revision: 'archive-plot-fields/1', mechanism_revision: 'archive-plot-rules/1',
        template: modelFor(scenario),
        slots: Object.entries(subjects).map(([key,[iri,predicate]]) => ({
          target_pointer: `/initial/${key}/value`,
          path: { subject: { kind: 'iri', iri }, steps: [{ graph, predicate }] },
          codec: { kind: 'typed_boolean', datatype: 'http://www.w3.org/2001/XMLSchema#boolean' },
        })),
      },
    });
    trace.installed = install.receipt;
    }
    const sparql = async () => {
      const list = Object.values(subjects).map(([s,p]) => `(<${s}> <${p}>)`).join(' ');
      const result = await call(route + '/simulation/sparql', {
        query: `SELECT ?entity ?predicate ?value WHERE { VALUES (?entity ?predicate) { ${list} }
          GRAPH <${current}> { ?entity ?predicate ?value } }`,
      });
      const rows = result.results.bindings;
      assert.equal(rows.length, Object.keys(subjects).length);
      return Object.fromEntries(Object.entries(subjects).map(([name,[s,p]]) => {
        const row = rows.find(item => item.entity.value === s && item.predicate.value === p);
        assert(row && ['true', 'false'].includes(row.value.value));
        return [name, row.value.value === 'true'];
      }));
    };
    const rootState = await call(route);
    if (previous) {
      assert.equal(rootState.head, previous.turns.at(-1)?.receipt?.head ?? previous.rootHead);
      assert.equal(rootState.steps.length, previous.turns.length);
    } else {
      trace.initial = await sparql();
      assert.deepEqual(trace.initial, values);
      trace.rootHead = rootState.head;
      assert.equal(rootState.steps.length, 0);
    }
    if (mode === 'preflight') {
      trace.firstOffer = await call(route + '/offers', {});
      return;
    }

    let state = rootState;
    for (let tick = state.tick; tick < paidActionBudget; tick++) {
      if (state.checkpoint.fields.manifest.value || !state.checkpoint.fields.offerOpen.value) break;
      const offer = await call(route + '/offers', {});
      const visible = offer.input.semantic_context;
      const modelRequest = {
        model: 'deepseek-v4.1-flash', stream: false, temperature: 0, max_tokens: 4096,
        thinking: { type: 'disabled' },
        messages: [
          { role: 'system', content: basePrompt },
          { role: 'user', content: JSON.stringify({
            elapsedTicks: offer.input.observation.logical_tick, question: visible.question,
            observations: visible.context, candidates: visible.ordered_options,
            lastConfirmedAction: trace.turns.at(-1)?.choice.candidate ?? null,
          }) },
        ],
      };
      await save(`${scenario.name}-${tick}-request.json`, modelRequest);
      const response = await fetch('https://st8tp3ajl0df3n8b8l8qu.apigateway-cn-beijing.volceapi.com/v1/chat/completions', {
        method: 'POST', headers: { authorization: 'Bearer ' + token, 'content-type': 'application/json' },
        body: JSON.stringify(modelRequest), redirect: 'error', signal: AbortSignal.timeout(60000),
      });
      const chunks = [];
      let bytes = 0;
      for await (const chunk of response.body) {
        chunks.push(chunk);
        bytes += chunk.length;
        if (bytes > 65536) break;
      }
      const raw = Buffer.concat(chunks);
      await writeFile(path.join(folder, `model-${tick}.json`), raw, { flag: 'wx', mode: 0o600 });
      assert(response.ok && raw.length <= 65536, `model HTTP ${response.status}`);
      const reply = JSON.parse(raw);
      const choice = JSON.parse(reply.choices[0].message.content.trim().replace(/^```(?:json)?\s*|\s*```$/g, ''));
      assert(typeof choice.candidate === 'string' && typeof choice.reason === 'string');
      assert.deepEqual(Object.keys(choice).sort(), ['candidate', 'reason']);
      const turn = { tick, offer, choice, model: reply.model, usage: reply.usage, response_sha256: sha(raw) };
      trace.turns.push(turn);
      if (choice.candidate === 'stop') {
        trace.end = 'model_stopped';
        break;
      }
      if (!offer.input.ordered_candidates.includes(choice.candidate)) {
        trace.end = 'unadmitted_model_proposal';
        break;
      }
      const operation = `model-turn-${tick}`;
      const draft = await call(route + '/drafts', {
        operation_id: operation, offer, candidate: choice.candidate, budget, expires_at_unix_ms: Date.now() + 60000,
      });
      assert.equal(draft.status, 'draft_pending');
      turn.draft_digest = draft.draft_digest;
      const receipt = await call(`${route}/operations/${operation}/commit`, { expected_draft_digest: draft.draft_digest });
      assert.equal(receipt.parent, state.head);
      assert.equal(receipt.tick, tick + 1);
      assert.equal(receipt.candidate, choice.candidate);
      assert.deepEqual(await call(`${route}/receipts/${operation}`), receipt);
      turn.receipt = receipt;
      turn.receipt_sha256 = sha(JSON.stringify(receipt));
      state = await call(route);
      assert.equal(state.head, receipt.head);
      turn.after = await sparql();
      for (const key of Object.keys(subjects)) {
        assert.equal(turn.after[key], receipt.output.checkpoint.fields[key].value);
      }
      console.log(JSON.stringify({ scenario: scenario.name, tick: receipt.tick, action: receipt.candidate,
        changes: receipt.output.delta.fields, receipt: turn.receipt_sha256 }));
    }
    trace.final = await sparql();
    trace.head = state.head;
    trace.tick = state.tick;
    trace.end ??= trace.final.manifest ? 'delivered' : trace.final.offerOpen ? 'step_budget' : 'deadline';
  } finally {
    lines.close();
    if (child.exitCode === null && child.signalCode === null) child.kill('SIGINT');
    const [exit, signal] = await close;
    await writeFile(path.join(folder, 'server.stderr'), Buffer.concat(logs), { flag: 'wx', mode: 0o600 });
    trace.exit = { exit, signal };
  }
}

try {
  const failures = [];
  for (const scenario of scenarios) {
    try {
      await runScenario(scenario);
    } catch (error) {
      failures.push({ scenario: scenario.name, error: String(error) });
      console.error(scenario.name + ': ' + String(error));
    }
  }
  if (failures.length) {
    await save('failures.json', failures);
    process.exitCode = 1;
  }
} finally {
  await save('traces.json', traces);
  await save('http.json', requests);
}
