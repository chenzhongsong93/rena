import { deepStrictEqual } from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { isDeepStrictEqual } from 'node:util';

const readJson = async (path) => JSON.parse(await readFile(path, 'utf8'));
const cases = await readJson(new URL('cases.json', import.meta.url));
const oracle = await readJson(new URL('oracle.json', import.meta.url));
const ids = cases.cases.map(({ id }) => id);
deepStrictEqual([...new Set(ids)], ids, 'case IDs must be unique');
deepStrictEqual([...ids].sort(), Object.keys(oracle.expected).sort(), 'oracle coverage');
for (const [left, right] of oracle.scoring.preActionPairs) {
  deepStrictEqual(
    cases.cases.find(({ id }) => id === left).view,
    cases.cases.find(({ id }) => id === right).view,
    'paired cases expose the same initial view',
  );
}

function compare(expected, actual, path, differences) {
  if (expected && typeof expected === 'object' && !Array.isArray(expected)
      && actual && typeof actual === 'object' && !Array.isArray(actual)) {
    for (const key of new Set([...Object.keys(expected), ...Object.keys(actual)])) {
      compare(expected[key], actual[key], `${path}.${key}`, differences);
    }
  } else if (!isDeepStrictEqual(expected, actual)) {
    differences.push(path);
  }
}

function score(trace, selected = ids) {
  if (trace?.schema !== 'rena-rule-horror-observations/1' || !Array.isArray(trace.records)) {
    throw new Error('expected rena-rule-horror-observations/1 with a records array');
  }
  const records = new Map();
  for (const { id, ...record } of trace.records) {
    if (!Object.hasOwn(oracle.expected, id) || records.has(id)) {
      throw new Error(`unknown or duplicate case ID: ${id}`);
    }
    records.set(id, record);
  }
  const cases = selected.map((id) => {
    const differences = [];
    compare(oracle.expected[id], records.get(id), id, differences);
    return { id, pass: differences.length === 0, differences };
  });
  const preActionPairs = oracle.scoring.preActionPairs.filter(pair => pair.some(id => selected.includes(id))).map(([left, right]) => {
    const leftView = records.get(left)?.preAction;
    const rightView = records.get(right)?.preAction;
    return { left, right, pass: leftView !== undefined && isDeepStrictEqual(leftView, rightView) };
  });
  return { pass: [...cases, ...preActionPairs].every(({ pass }) => pass), cases, preActionPairs,
    notRun: ids.filter(id => !selected.includes(id)) };
}

const argument = process.argv[2];
if (argument === '--self-test') {
  const reference = () => ({
    schema: 'rena-rule-horror-observations/1',
    records: ids.map((id) => ({ id, ...structuredClone(oracle.expected[id]) })),
  });
  deepStrictEqual(score(reference()).pass, true);
  const mutations = [
    ['draft effect', 'new-event', (record) => { record.observations.draft.publishedEvents = 1; }],
    ['wrong actor', 'new-event', (record) => { record.observations.after.actorRef = 'urn:archive:person:lin-mo'; }],
    ['no role view', 'new-event', (record) => { record.observations.after.linObserved = false; }],
    ['hidden leak', 'paired-a', (record) => { record.preAction.trueSeal = 'current'; }],
    ['merged outcomes', 'paired-b', (record) => { record.observations.after.result = 'success'; }],
    ['late delivery', 'closed-boundary', (record) => { record.observations.after.delivered = true; }],
    ['stale write', 'stale-draft', (record) => { record.observations.afterRetry.committedSteps = 2; }],
    ['different receipt', 'duplicate-receipt', (record) => { record.observations.after.sameReceipt = false; }],
    ['early receipt', 'delayed-observation', (record) => { record.observations.afterDelivery.controlRoomObservation = 'receipt_arrived'; }],
    ['missing feedback', 'alarm-feedback', (record) => { record.observations.afterTry.offerHasInspectSeal = true; }],
  ];
  for (const [name, id, mutate] of mutations) {
    const trace = reference();
    mutate(trace.records.find((record) => record.id === id));
    const result = score(trace);
    deepStrictEqual(result.pass, false, name);
    deepStrictEqual(result.cases.filter(({ pass }) => !pass).map((record) => record.id), [id], name);
    if (name === 'hidden leak') deepStrictEqual(result.preActionPairs[0].pass, false);
  }
  const trace = reference();
  trace.records.pop();
  deepStrictEqual(score(trace).pass, false, 'missing case');
  deepStrictEqual(score({ ...trace, records: trace.records.slice(0, 1) }, ['new-event']).notRun.length, ids.length - 1);
  console.log(`Scorer self-test passed: ${ids.length} reference cases, ${mutations.length} injected failures, 1 missing case. Rena not run.`);
} else if (argument) {
  const flags = process.argv.slice(3);
  if (flags.length !== 0 && (flags.length !== 2 || flags[0] !== '--case' || !ids.includes(flags[1]))) {
    throw new Error('expected an optional --case <known-case-id>');
  }
  const result = score(await readJson(argument), flags.length ? [flags[1]] : ids);
  console.log(JSON.stringify(result, null, 2));
  process.exitCode = result.pass ? 0 : 1;
} else {
  throw new Error('usage: node score.mjs <observations.json|--self-test>');
}
