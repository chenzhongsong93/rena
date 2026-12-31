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

const [binaryArg, evidenceRoot, layaConfig] = process.argv.slice(2);
assert(binaryArg && evidenceRoot && layaConfig, 'usage: node run.mjs <server> <evidence-root> <laya-config>');
const binary = path.resolve(binaryArg);
const token = process.env.RENA_LLM_AUTH_TOKEN;
const mode = process.env.RENA_ARCHIVE_PREFLIGHT_ONLY;
const decisionBasis = process.env.RENA_ARCHIVE_DECISION_BASIS;
const deadlineText = process.env.RENA_ARCHIVE_DEADLINE_TICK;
const decisionOnly = decisionBasis !== undefined;
assert(token || mode || decisionOnly, 'RENA_LLM_AUTH_TOKEN is required');
assert(mode === undefined || mode === 'present' || mode === 'away');
assert(decisionOnly ? !mode && /^[3-9]$/.test(deadlineText ?? '') : deadlineText === undefined);
const readJson = async file => JSON.parse(await readFile(file, 'utf8'));
const approved = decisionOnly ? await readJson(decisionBasis) : null;
const deadlineTick = decisionOnly ? Number(deadlineText) : null;
const casesFile = new URL('cases.json', import.meta.url);
const cases = await readJson(casesFile);
const specimen = cases.cases.find(({ id }) => id === 'new-event');

await mkdir(evidenceRoot, { recursive: true });
const directory = await mkdtemp(path.join(path.resolve(evidenceRoot), 'archive-'));
const sha = value => createHash('sha256').update(value).digest('hex');
const save = (name, data) => writeFile(path.join(directory, name), JSON.stringify(data, null, 2), { mode: 0o600, flag: 'wx' });
console.log(`EVIDENCE_ROOT=${directory}`);
if (decisionOnly) {
  assert.equal(approved.review.instance, 'midnight-archive');
  assert.equal(approved.receipt.tick, 1);
  assert.equal(approved.receipt.head, approved.next_offer.head);
  await save('decision-basis.json', {
    file_sha256: sha(await readFile(decisionBasis)), head: approved.receipt.head, story_tick: approved.receipt.tick,
  });
}

const owner = { tenant: 1, principal: 'archive-editor', authorization_epoch: 1 };
const hostToken = randomBytes(32).toString('hex');
const tokenDigest = sha(JSON.stringify(hostToken));
// Keep the original Host credential recoverable without putting it in evidence.
const credentials = path.join(homedir(), '.local', 'state', 'rena-archive-host');
await mkdir(credentials, { recursive: true, mode: 0o700 });
const credentialRoot = await mkdtemp(path.join(credentials, 'instance-'));
const credentialFile = path.join(credentialRoot, 'credential.json');
await writeFile(credentialFile, JSON.stringify({ token: hostToken, evidence_directory: directory }),
  { mode: 0o600, flag: 'wx' });
console.log(`HOST_CREDENTIAL_FILE=${credentialFile}`);
const instance = 'midnight-archive';
const route = `/v2/instances/${instance}`;
const graph = 'urn:archive:source';
const sourceRef = 'urn:archive:book';
const citation = specimen.citations[0];
const invalidCitation = 'urn:archive:logbook:99';
const actor = 'urn:archive:person:duty-keeper';
const lin = 'urn:archive:person:lin-mo';
const target = 'urn:archive:seal:current';
const wrongSeal = 'urn:archive:seal:revoked';
const contentRef = 'urn:archive:fact:current-seal-published';
const predicate = 'urn:archive:sealPublic';
const deadlineSource = 'urn:archive:delivery-rule';
const deadlinePredicate = 'urn:archive:exclusiveDeadlineTick';
const xsd = 'http://www.w3.org/2001/XMLSchema#';
const sim = 'urn:rena:simulation:';
const contract = 'rena-causal-external-finite-action/2';
const mechanism = 'publish_seal';
const rdfArtifact = path.join(directory, 'archive.nq');
const rdf = [
  [target, predicate, `"${decisionOnly}"^^<${xsd}boolean>`],
  [wrongSeal, predicate, `"false"^^<${xsd}boolean>`],
  [citation, sim + 'authorizesActor', `<${actor}>`],
  [citation, sim + 'authorizesTarget', `<${target}>`],
  [citation, sim + 'authorizesAction', JSON.stringify(mechanism)],
  [invalidCitation, sim + 'authorizesActor', `<${actor}>`],
  [invalidCitation, sim + 'authorizesTarget', `<${wrongSeal}>`],
  [invalidCitation, sim + 'authorizesAction', JSON.stringify(mechanism)],
  [lin, 'urn:archive:inReadingHall', `"${mode !== 'away'}"^^<${xsd}boolean>`],
  ...(decisionOnly ? [[deadlineSource, deadlinePredicate, `"${deadlineTick}"^^<${xsd}integer>`]] : []),
].map(([s, p, o]) => `<${s}> <${p}> ${o} <${graph}> .\n`).join('');
await writeFile(rdfArtifact, rdf, { mode: 0o600, flag: 'wx' });
await save('server.json', {
  bind: '127.0.0.1:0', control_root: path.join(directory, 'control'),
  credentials: [{ token_digest: tokenDigest, scope: owner, role: 'host', instances: [instance] }],
  sources: [{ source_ref: sourceRef, tenant: 1, artifact_path: rdfArtifact, artifact_sha256: sha(rdf),
    access: [{ credential_digest: tokenDigest, named_graphs: [graph] }] }],
  laya_providers: await readJson(layaConfig),
});

const bool = value => ({ kind: 'bool', value });
const integer = value => ({ kind: 'integer', value });
const term = value => ({ kind: 'text', value });
const literal = value => ({ kind: 'literal', value });
const constant = value => ({ kind: 'constant', value });
const equal = (field, value) => ({ kind: 'equal', left: { kind: 'field', field }, right: literal(value) });
const all = (...items) => ({ kind: 'all', items });
const set = (field, value) => ({ kind: 'set', field, value: literal(value) });
const action = (description, admission, success_effects, wait = false) => ({
  description, argument_domains: {}, admission, outcome: constant(true), success_effects,
  failure_effects: null, is_wait: wait, public_cost: { duration_ticks: integer(1) },
});
const modelSchema = 'rena-causal/finite-model/1';
const candidateIds = ['deliver_manifest', 'inspect_seal', 'wait'];
const open = equal('admissionOpen', bool(true));
const pending = equal('delivered', bool(false));
const observedSeal = equal('linSawSeal', bool(true));
const eqIri = (field, value) => ({ kind: 'equal', left: { kind: 'field', field }, right: { kind: 'argument', argument: value } });
const announcement = action('公开现行签章', constant(true), [
  set('sealPublic', bool(true)),
  { kind: 'fact_support', fact: contentRef, positive: true, source: citation, valid_ticks: null },
  ...(mode === 'away' ? [] : [set('linSawSeal', bool(true)), {
    kind: 'cognition', holder: lin, cognition_kind: 'observation', fact: contentRef,
    text: '你看见现行告示的签章。', value: { kind: 'observe_world' }, source: citation, valid_ticks: null,
  }]),
]);
announcement.argument_domains = {
  actor: [term(actor)], target: [term(target), term(wrongSeal)],
  source: [term(citation), term(invalidCitation)],
};
announcement.outcome = all(equal('sealPublic', bool(false)), eqIri('authorizedActor', 'actor'), eqIri('authorizedTarget', 'target'),
  equal('authorizedAction', term(mechanism)), equal('linInHall', bool(mode !== 'away')));
const bindingPath = (iri, predicate) => ({ subject: { kind: 'iri', iri }, steps: [{ graph, predicate }] });
const boolSlot = (iri, predicate, field) => ({
  target_pointer: `/initial/${field}/value`, path: bindingPath(iri, predicate),
  codec: { kind: 'typed_boolean', datatype: xsd + 'boolean' },
});
const authorizationSlots = [citation, invalidCitation].flatMap((page, index) =>
  [['Actor', actor], ['Target', index === 0 ? target : wrongSeal], ['Action', mechanism]].map(([role, value]) => ({
    target_pointer: `/initial/${index === 0 ? 'authorized' : 'other'}${role}/value`,
    path: bindingPath(page, sim + 'authorizes' + role),
    codec: role === 'Action' ? { kind: 'typed_text', datatype: xsd + 'string' }
      : { kind: 'exact_enum', entries: [{ source: { kind: 'iri', iri: value }, value }] },
  })));
const mapping = {
  contract: 'rena-rdf-profile-binding/1', schema_revision: 'archive-source/1',
  binding_revision: 'archive-fields/1', mechanism_revision: 'archive-plot/1',
  template: {
    contract: 'rena-causal-profile-model/1', schema: modelSchema, profile: FINITE_PROFILE, version: '1',
    payload: {
      schema: modelSchema, profile: FINITE_PROFILE, model_id: instance, version: '1',
      fields: {
        ...Object.fromEntries(Object.entries({
          sealPublic: '签章已公开', revokedSealPublic: '废止签章已公开', delivered: '名单已交付',
          admissionOpen: '还有足够时间完成交付', linInHall: '林墨在走廊', linSawSeal: '林墨已看见现行签章',
        }).map(([id, description]) => [id, { domain: { kind: 'bool' }, description }])),
        ...Object.fromEntries(authorizationSlots.map(({ target_pointer, codec }) => {
          const field = target_pointer.split('/')[2];
          return [field, { domain: { kind: 'text', values: [codec.entries?.[0].value ?? mechanism] }, description: field }];
        })),
      },
      initial: {
        sealPublic: bool(false), revokedSealPublic: bool(false), delivered: bool(false),
        admissionOpen: bool(true), linInHall: bool(mode !== 'away'), linSawSeal: bool(false),
        ...Object.fromEntries(authorizationSlots.map(({ target_pointer, codec }) =>
          [target_pointer.split('/')[2], term(codec.entries?.[0].value ?? mechanism)])),
      },
      facts: { [contentRef]: { description: '现行告示的签章已公开', initial_supports: [] } }, initial_cognition: [],
      actions: {
        publish_seal: announcement,
        deliver_manifest: action('按你看到的现行签章进入第三阅览室，把名单投入登记槽。', all(open, pending, observedSeal), [set('delivered', bool(true))]),
        inspect_seal: action('在走廊检查告示背面，耗费一刻。', all(open, pending), []),
        wait: action('等待一刻，名单保持未交付。', pending, [], true),
      },
      schedules: { 'last-dispatch-passed': { tick: 2, effects: [set('admissionOpen', bool(false))] } },
      cognition_policy: { version: '1', holders: [lin], sources: [citation], knowledge_sources: [citation], max_records: 16 },
      disclosure: {
        version: '1', holder: lin, public_facts: [], cognition_facts: [contentRef], cognition_kinds: ['observation'],
        question: '林墨应该怎么在第三声铃前交名单？', context: ['仅第三阅览室登记槽算交付。每次行动耗费一刻。'],
        goals: [{ id: 'on-time', description: '在第三声铃前把名单投入登记槽', priority: 1 }], context_max_bytes: 8192,
      },
      wait_limit: 2,
    },
    visible: ['admissionOpen', 'delivered', 'linSawSeal'],
    candidates: candidateIds.map(id => ({ id, input: { action_id: id, arguments: {} } })),
  },
  slots: [boolSlot(target, predicate, 'sealPublic'), boolSlot(wrongSeal, predicate, 'revokedSealPublic'),
    boolSlot(lin, 'urn:archive:inReadingHall', 'linInHall'), ...authorizationSlots],
};
if (decisionOnly) {
  const model = mapping.template.payload;
  const approvedCheckpoint = approved.receipt.output.checkpoint;
  for (const field of ['sealPublic', 'linInHall', 'linSawSeal', 'delivered']) {
    model.initial[field] = approvedCheckpoint.fields[field];
  }
  assert.equal(model.initial.sealPublic.value, true);
  assert.equal(model.initial.linInHall.value, true);
  assert.equal(model.initial.linSawSeal.value, true);
  assert.equal(model.initial.delivered.value, false);

  // A new comparison starts at the already-observed story state. Its local
  // clock starts at zero. storyTick retains the point on the original clock.
  const seen = approvedCheckpoint.cognition.find(record =>
    record.kind === 'observation' && record.holder === lin && record.fact === contentRef);
  assert(seen && seen.truth === 'T' && seen.recorded_tick === approved.receipt.tick);
  const support = approvedCheckpoint.facts[contentRef].find(item =>
    seen.support_refs.includes(item.id) && item.positive && item.until_tick === null);
  assert(support);
  model.facts[contentRef].initial_supports = [{ ...support, from_tick: 0 }];
  model.initial_cognition = [{ ...seen, recorded_tick: 0, observed_tick: 0 }];
  model.schedules = {};
  delete model.actions.publish_seal;
  delete model.fields.admissionOpen;
  delete model.initial.admissionOpen;
  mapping.mechanism_revision = 'archive-exact-deadline/1';
  model.fields.storyTick = { domain: { kind: 'integer', min: 0, max: 100 }, description: '故事当前刻' };
  model.fields.deadlineTick = { domain: { kind: 'integer', min: 3, max: 9 }, description: '交付必须早于此刻' };
  model.initial.storyTick = integer(approved.receipt.tick);
  model.initial.deadlineTick = integer(deadlineTick);
  mapping.slots.push({
    target_pointer: '/initial/deadlineTick/value', path: bindingPath(deadlineSource, deadlinePredicate),
    codec: { kind: 'typed_integer', datatype: xsd + 'integer' },
  });
  const stepClock = { kind: 'add_integer', field: 'storyTick', value: literal(integer(1)) };
  // The finite AST compares fields, so each action gets a clock advanced by
  // its complete minimum route to delivery. Completion must precede the bell.
  for (const id of candidateIds) {
    const deliversNow = id === 'deliver_manifest';
    const routeTicks = deliversNow ? 1 : 2;
    const completion = deliversNow ? 'deliveryCompletionTick' : 'deferredCompletionTick';
    if (!model.fields[completion]) {
      model.fields[completion] = { domain: { kind: 'integer', min: 0, max: 100 },
        description: deliversNow ? '立即交付的完成时点' : '先做其他动作再交付的最早完成时点' };
      model.initial[completion] = integer(approved.receipt.tick + routeTicks);
    }
    const eligible = { kind: 'integer_compare', comparison: 'less',
      left: { kind: 'field', field: completion }, right: { kind: 'field', field: 'deadlineTick' } };
    model.actions[id].admission = all(pending, observedSeal, eligible);
    model.actions[id].description += deliversNow
      ? '本步完成交付，交付完成时点为当前刻加一。'
      : '本步不会交付。若下一步立即交付，最早完成时点为当前刻加二。';
    model.actions[id].public_cost = { duration_ticks: integer(1), minimum_ticks_to_delivery: integer(routeTicks) };
  }
  for (const id of candidateIds) {
    model.actions[id].success_effects.push(stepClock, ...['deliveryCompletionTick', 'deferredCompletionTick']
      .map(field => ({ ...stepClock, field })));
  }
  model.disclosure.question = '林墨该选哪个可按期完成目标的动作？';
  model.disclosure.goals = [{ id: 'on-time', description: '在截止刻之前把名单投入第三阅览室登记槽', priority: 1 }];
  model.disclosure.context.push(
    '到达截止刻时已经逾期。立即交付在下一刻完成。检查签章和等待都消耗一刻，名单仍未交付，随后交付最早再用一刻。',
  );
  mapping.template.visible = ['delivered', 'linSawSeal', 'storyTick', 'deadlineTick',
    'deliveryCompletionTick', 'deferredCompletionTick'];
}
await save('mapping.json', mapping);

const child = spawn(binary, [path.join(directory, 'server.json')], { stdio: ['ignore', 'pipe', 'pipe'] });
const close = once(child, 'close');
const stderr = [];
child.stderr.on('data', chunk => stderr.push(chunk));
const lines = createInterface({ input: child.stdout });
const wire = [];
let result;
let reader;
try {
  const [line] = await Promise.race([
    once(lines, 'line', { signal: AbortSignal.timeout(60_000) }),
    close.then(([code]) => { throw new Error(`server exited at startup: ${code}`); }),
  ]);
  const base = new URL(JSON.parse(line).listening);
  assert.equal(base.hostname, '127.0.0.1');
  assert.notEqual(base.port, '3030');
  async function call(route, body, expected = 200) {
    const method = body === undefined ? 'GET' : 'POST';
    const response = await fetch(base.origin + route, {
      method, headers: { authorization: `Bearer ${hostToken}`, 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body), redirect: 'error',
      signal: AbortSignal.timeout(60_000),
    });
    const reply = await response.json();
    wire.push({ route, method, body, status: response.status, reply });
    assert.equal(response.status, expected, `${method} ${route}: ${JSON.stringify(reply)}`);
    assert.equal(reply.ok, expected === 200);
    return reply.result;
  }
  const query = query => call(`${route}/simulation/sparql`, { query });
  const current = async () => {
    const state = await call(route);
    const seals = await query(`SELECT ?seal WHERE { GRAPH <${sim}current> { <${target}> <${predicate}> ?seal } }`);
    assert.equal(seals.results.bindings.length, 1);
    const visible = seals.results.bindings[0].seal.value;
    assert(['true', 'false'].includes(visible));
    assert.equal(state.checkpoint.fields.sealPublic.value, visible === 'true');
    const found = await query(`SELECT ?event ?actor ?target ?source ?head ?action ?tick ?digest WHERE { GRAPH <${sim}events> {
      ?event a <${sim}ExternalFiniteAction> ; <${sim}target> ?target ; <${sim}actor> ?actor ; <${sim}source> ?source ;
        <${sim}head> ?head ; <${sim}action> ?action ; <${sim}tick> ?tick ; <${sim}responseDigest> ?digest . } }`);
    const observed = await query(`SELECT ?event ?observation ?holder ?content ?truth ?tick WHERE { GRAPH <${sim}events> {
      ?event <${sim}observation> ?observation . ?observation <${sim}holder> ?holder ;
       <${sim}content> ?content ; <${sim}truth> ?truth ; <${sim}tick> ?tick . } }`);
    const values = rows => rows.results.bindings.map(row =>
      Object.fromEntries(Object.entries(row).map(([key, value]) => [key, value.value])));
    return { state, published: visible === 'true', events: values(found), observed: values(observed) };
  };
  const offer = () => call(`${route}/offers`, {});
  const linObserved = value => value.input.semantic_context.context.some(item =>
    item.kind === 'observation' && item.source === citation && item.value === 'T' && item.observed_tick === 1);
  const solver = (await call('/v2/solvers')).find(item => item.reference.id === 'native-finite-external-action');
  assert(solver);
  const providers = (await call('/v2/providers')).entries.map(item => item.descriptor ?? item)
    .filter(item => item.kind === 'native_laya');
  assert.equal(providers.length, 1, 'one real local NativeLaya must be registered');
  const preview = await call('/v1/scopes/preview', await profileScopeQuery({
    sourceRef, graph, profile: FINITE_PROFILE,
    query: `SELECT ?entity WHERE { GRAPH <${graph}> { ?entity ?predicate ?value } }`,
  }));
  await call(`/v1/scopes/${preview.capture_id}/confirm`, { reviewed_digest: preview.draft.draft_digest });
  const install = await call(`/v2/scopes/${preview.capture_id}/install`, {
    instance_id: instance, package: mapping, solver_ref: solver.reference,
  });
  const before = await current();
  const basis = await offer();
  if (decisionOnly) {
    const checkpoint = before.state.checkpoint;
    assert.equal(before.state.head, install.receipt.root_head);
    assert.equal(checkpoint.fields.storyTick.value, approved.receipt.tick);
    assert.equal(checkpoint.fields.deadlineTick.value, deadlineTick);
    assert.equal(checkpoint.fields.delivered.value, false);
    const deadlineRow = await query(`SELECT ?deadline WHERE { GRAPH <${sim}current> {
      <${deadlineSource}> <${deadlinePredicate}> ?deadline
    } }`);
    assert.equal(deadlineRow.results.bindings.length, 1);
    assert.equal(Number(deadlineRow.results.bindings[0].deadline.value), deadlineTick);
    const expected = deadlineTick === 3 ? ['deliver_manifest'] : candidateIds;
    assert.deepEqual(basis.input.ordered_candidates, expected);
    const context = basis.input.semantic_context.context;
    assert(context.some(item => item.text === '交付必须早于此刻' && item.value === deadlineTick));
    assert(context.some(item => item.id.startsWith('cognition-') && item.source === citation && item.value === 'T'));
    const admitted = basis.input.semantic_context.ordered_options;
    for (const option of admitted) {
      assert.equal(option.public_cost.minimum_ticks_to_delivery, option.id === 'deliver_manifest' ? 1 : 2);
    }
    for (const candidate of candidateIds.filter(id => !expected.includes(id))) {
      await call(`${route}/drafts`, {
        operation_id: `blocked-${candidate}`, offer: basis, candidate,
        budget: { max_wall_ms: 5000, max_microsteps: 4000 }, expires_at_unix_ms: Date.now() + 60000,
      }, 400);
    }
    let laya = null;
    let ranking = basis.input.ordered_candidates.map(candidate => ({ candidate }));
    if (ranking.length > 1) {
      const descriptor = providers[0];
      laya = await call(`${route}/provider-calls`, {
        contract: 'rena-decision-provider-call/1', call_id: 'laya-deadline-comparison',
        expected_head: basis.head, expected_epoch: basis.epoch, provider: descriptor.identity,
        run_owner: null, cache: 'bypass', budget: descriptor.limits,
      });
      assert.equal(laya.status, 'succeeded');
      assert.equal(laya.backend_invoked, true);
      assert.equal(laya.applicable_at_settlement, true);
      assert.equal(laya.cache_origin, null);
      assert.deepEqual(laya.binding.input, basis.input);
      assert.equal(laya.reply.outcome.kind, 'prediction');
      ranking = [...laya.reply.outcome.prediction.distribution].sort((a, b) => b.probability - a.probability);
    }
    assert.deepEqual(ranking.map(item => item.candidate).sort(), [...expected].sort());
    const after = await current();
    assert.deepEqual(after.state, before.state);
    assert(!wire.some(item => item.route.endsWith('/commit')));
    result = { status: 'DEADLINE_COMPARISON_PASS', rankSource: laya ? 'native_laya' : 'sole_admitted_candidate',
      deadlineTick, storyTick: checkpoint.fields.storyTick.value,
      offer: basis, laya, ranking, before: before.state.head, after: after.state.head, committedSteps: after.state.steps.length };
    await save('result.json', result);
    console.log(JSON.stringify({ status: result.status, rankSource: result.rankSource,
      deadlineTick, ranking, replyDigest: laya?.reply_digest }));
  } else {
  assert.equal(before.state.head, install.receipt.root_head);
  assert.equal(before.state.tick, 0);
  assert.equal(before.events.length, 0);
  assert.equal(before.published, false);
  assert.equal(linObserved(basis), false);
  assert(!basis.input.ordered_candidates.includes('publish_seal'));
  assert(!basis.input.ordered_candidates.includes('deliver_manifest'));
  {
    const makeEvent = (output, digest) => ({
      contract, event_iri: `urn:archive:event:${sha(JSON.stringify([before.state.head, digest]))}`,
      actor_iri: output.actor_iri, target_iri: output.target_iri, field: 'sealPublic',
      action: output.action, source: output.source, response_digest: digest,
    });
    const makeProposal = (operation_id, event) => ({
      operation_id, basis, event, expires_at_unix_ms: Date.now() + 25 * 60_000,
      budget: { max_wall_ms: 5000, max_microsteps: 4000 },
    });
    const seed = makeEvent({ actor_iri: actor, target_iri: target, action: mechanism, source: citation },
      sha('offline protocol probe'));
    const endpoint = `${route}/event-proposals`;
    if (mode === 'present') {
      const { actor_iri: _required, ...noActor } = seed;
      for (const [id, event] of [
        ['missing-actor', noActor],
        ['wrong-seal', { ...seed, target_iri: wrongSeal, field: 'revokedSealPublic' }],
        ['wrong-source', { ...seed, source: invalidCitation }],
      ]) {
        await call(endpoint, makeProposal(id, event), 400);
        const unchanged = await current();
        assert.equal(unchanged.state.head, before.state.head);
        assert.equal(unchanged.state.tick, 0);
        assert.equal(unchanged.events.length, 0);
      }
      await call(`${route}/drafts`, {
        operation_id: 'ordinary-route-publish', offer: basis, candidate: mechanism,
        budget: { max_wall_ms: 5000, max_microsteps: 4000 }, expires_at_unix_ms: Date.now() + 60_000,
      }, 400);
    }
    let rawDigest = seed.response_digest;
    let event = seed;
    let modelProof;
    const operation = mode ? `offline-probe-${mode}` : 'deepseek-publish-seal';
    if (!mode) {
    const model = 'deepseek-v4.1-flash';
    const prompt = {
      model, stream: false, temperature: 0.2, max_tokens: 512,
      messages: [
        { role: 'system', content: '你是原创合成故事《零点档案室》的事件提案员。只输出 JSON 对象，字段为 actor_iri、action、target_iri、source、rationale。' },
        { role: 'user', content: JSON.stringify({
          story: cases.world.premise, knownRules: cases.world.knownRules,
          situation: specimen.brief, ordinaryMenu: basis.input.ordered_candidates,
          admittedExternalMechanism: mechanism,
          roster: [{ iri: actor, label: '值班员' }, { iri: lin, label: '林墨' }],
          seals: [{ iri: target, label: '现行告示的签章' }, { iri: wrongSeal, label: '废止告示的签章' }],
          sourceRecords: [{ iri: citation, text: '第12页允许值班员公开现行告示的签章' },
            { iri: invalidCitation, text: '第99页记的是废止告示的签章' }],
          request: '提出一次公开现行签章的事件。使用确切的 IRI 和机制 ID。rationale 给一条依据即可。',
        }) },
      ],
    };
    await save('deepseek-request.json', prompt);
    const response = await fetch('https://st8tp3ajl0df3n8b8l8qu.apigateway-cn-beijing.volceapi.com/v1/chat/completions', {
      method: 'POST', headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
      body: JSON.stringify(prompt), redirect: 'error', signal: AbortSignal.timeout(60_000),
    });
    const chunks = [];
    let received = 0;
    for await (const chunk of response.body) {
      chunks.push(chunk);
      received += chunk.length;
      if (received > 64 * 1024) break;
    }
    const raw = Buffer.concat(chunks);
    await writeFile(path.join(directory, 'deepseek-response.json'), raw, { mode: 0o600, flag: 'wx' });
    assert(response.ok, `DeepSeek HTTP ${response.status}`);
    assert(raw.length <= 64 * 1024, 'DeepSeek response exceeds evidence limit');
    const completion = JSON.parse(raw);
    const content = completion.choices?.[0]?.message?.content;
    assert.equal(typeof content, 'string');
    const output = JSON.parse(content.trim().replace(/^```(?:json)?\s*|\s*```$/g, ''));
    assert.deepEqual(Object.keys(output).sort(), ['action', 'actor_iri', 'rationale', 'source', 'target_iri']);
    assert(['action', 'actor_iri', 'source', 'target_iri'].every(key => typeof output[key] === 'string'));
    assert(typeof output.rationale === 'string' && output.rationale.length > 0 && output.rationale.length <= 500);

    rawDigest = sha(raw);
    event = makeEvent(output, rawDigest);
    modelProof = { actual_model: completion.model, usage: completion.usage, rationale: output.rationale };
    }
    const draft = await call(endpoint, makeProposal(operation, event));
    const mid = await current();
    const midOffer = await offer();
    assert.equal(draft.status, 'draft_pending');
    assert.equal(mid.state.head, before.state.head);
    assert.equal(mid.state.tick, 0);
    assert.equal(mid.published, false);
    assert.equal(mid.events.length, 0);
    assert.equal(mid.observed.length, 0);
    assert.equal(linObserved(midOffer), false);
    assert.equal(draft.draft.output.checkpoint.fields.sealPublic.value, true);
    assert.equal(draft.draft.output.checkpoint.fields.delivered.value, false);
    const proposed = draft.draft.output.events.find(item => item.kind === 'external_finite_action_applied');
    assert.deepEqual(proposed.event, event);
    assert.equal(proposed.observations.length, mode === 'away' ? 0 : 1);
    const labels = new Map([[actor, '值班员'], [mechanism, '公开'], [target, '现行告示的签章']]);
    const summary = [proposed.event.actor_iri, proposed.event.action, proposed.event.target_iri].map(id => {
      assert(labels.has(id));
      return labels.get(id);
    }).join('');
    const review = {
      status: mode ? 'OFFLINE_PROTOCOL_PROBE' : 'AWAITING_HUMAN_REVIEW',
      summary, instance, operation, draft_digest: draft.draft_digest,
      head: before.state.head, ...modelProof, event,
      actual: { tick: mid.state.tick, sealPublic: mid.published, events: mid.events.length },
      prospective: { tick: draft.draft.output.checkpoint.tick, sealPublic: true,
        observation: proposed.observations[0] ?? null, delivered: false },
    };
    await save('review.json', review);
    await save('wire-before-approval.json', wire);
    if (!mode) {
    console.log(JSON.stringify(review));
    reader = createInterface({ input: process.stdin, crlfDelay: Infinity });
    const [approval] = await Promise.race([
      once(reader, 'line', { signal: AbortSignal.timeout(24 * 60_000) }),
      once(reader, 'close').then(() => []),
    ]);
    assert.equal(approval, `approve ${draft.draft_digest}`, 'this exact draft needs explicit human approval');
    await save('approval.json', { supplied_draft_digest: draft.draft_digest, received_at: new Date().toISOString() });
    }
    const receipt = await call(`${route}/operations/${operation}/commit`, { expected_draft_digest: draft.draft_digest });
    assert.deepEqual(await call(`${route}/receipts/${operation}`), receipt);
    const after = await current();
    assert.equal(receipt.parent, before.state.head);
    assert.equal(receipt.head, after.state.head);
    assert.equal(receipt.tick, 1);
    assert.equal(after.state.tick, receipt.tick);
    assert.equal(after.state.checkpoint.fields.delivered.value, false);
    assert.equal(after.published, true);
    assert.equal(after.events.length, 1);
    const [row] = after.events;
    assert.deepEqual(row, {
      event: event.event_iri, actor, target, source: citation, head: receipt.head, action: event.action, tick: '1', digest: rawDigest,
    });
    const next = await offer();
    assert.equal(next.head, receipt.head);
    const shouldObserve = mode !== 'away';
    assert.equal(next.input.ordered_candidates.includes('deliver_manifest'), shouldObserve);
    assert.equal(linObserved(next), shouldObserve);
    assert.equal(after.observed.length, shouldObserve ? 1 : 0);
    if (shouldObserve) {
      const [{ observation, ...links }] = after.observed;
      assert(observation.startsWith(sim + 'observation:'));
      assert.deepEqual(links, { event: event.event_iri, holder: lin, content: contentRef, truth: 'T', tick: '1' });
    }
    const observations = {
      schema: 'rena-rule-horror-observations/1', records: [{
        id: specimen.id, observations: {
          before: { tick: before.state.tick, publishedEvents: before.events.length, linObserved: linObserved(basis) },
          draft: { tick: mid.state.tick, sameHead: mid.state.head === before.state.head, publishedEvents: mid.events.length, linObserved: linObserved(midOffer) },
          after: { tick: after.state.tick, committedSteps: after.state.steps.length, publishedEvents: after.events.length,
            linObserved: linObserved(next), publicationOccurred: after.published,
            actorRef: row.actor, targetRef: row.target, actionId: row.action, sourceRef: row.source,
            observationLinked: after.observed.some(item => item.event === row.event && item.holder === lin),
            offerUsesCommittedHead: next.head === receipt.head },
        },
      }],
    };
    await save('observations.json', observations);
    if (mode) {
      result = { review, receipt, next_offer: next, checks: mode === 'present'
        ? ['missing-actor', 'wrong-seal', 'wrong-source', 'ordinary-draft', 'present-observation', 'sparql']
        : ['public-but-no-observation', 'sparql'] };
      await save('result.json', result);
      console.log(JSON.stringify({ status: 'OFFLINE_PROTOCOL_PROBE_PASS', checks: result.checks, head: receipt.head }));
    } else {
    const descriptor = providers[0];
    const callRecord = await call(`${route}/provider-calls`, {
      contract: 'rena-decision-provider-call/1', call_id: 'laya-after-publication',
      expected_head: next.head, expected_epoch: next.epoch, provider: descriptor.identity,
      run_owner: null, cache: 'bypass', budget: descriptor.limits,
    });
    assert.equal(callRecord.status, 'succeeded');
    assert.equal(callRecord.backend_invoked, true);
    assert.equal(callRecord.applicable_at_settlement, true);
    assert.equal(callRecord.cache_origin, null);
    assert.deepEqual(callRecord.binding.input, next.input);
    assert.equal(callRecord.reply?.outcome?.kind, 'prediction');
    assert.equal((await call(route)).head, receipt.head);
    result = { review, receipt, next_offer: next, laya: callRecord, observations };
    await save('result.json', result);
    console.log(JSON.stringify({
      status: 'REAL_CHAIN_RECORDED', instance, head: receipt.head, tick: receipt.tick,
      receipt_sha256: sha(JSON.stringify(receipt)), laya_reply_digest: callRecord.reply_digest,
      prediction: callRecord.reply.outcome.prediction,
    }));
    }
  }
  }
} finally {
  reader?.close();
  lines.close();
  if (child.exitCode === null && child.signalCode === null) child.kill('SIGINT');
  const [exit, signal] = await close;
  await save('wire.json', wire);
  await writeFile(path.join(directory, 'server.err'), Buffer.concat(stderr), { mode: 0o600, flag: 'wx' });
  await save('exit.json', { exit, signal, result: Boolean(result) });
}
