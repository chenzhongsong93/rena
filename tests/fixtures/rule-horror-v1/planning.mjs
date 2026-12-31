// Real model proposes plans; public Rena trial/guarded-step contracts execute them.
// The only prior-run files read are frozen model, initial RDF, and declared rules.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {createInterface} from 'node:readline';
import {readFile,writeFile,mkdir,mkdtemp} from 'node:fs/promises';
import {createHash,randomBytes} from 'node:crypto';
import path from 'node:path';
import {profileScopeQuery} from '../../../crates/rena-causal-http/ui/profile-scope.mjs';

const [binary,root,definitions,mode='run']=process.argv.slice(2);
assert(binary&&root&&definitions&&['run','preflight'].includes(mode));
await mkdir(root,{recursive:true});const evidence=await mkdtemp(path.join(root,'planning-'));console.log('EVIDENCE_ROOT='+evidence);
const sha=x=>createHash('sha256').update(x).digest('hex'),hash=x=>sha(JSON.stringify(x));
const save=(name,value)=>writeFile(path.join(evidence,name),JSON.stringify(value,null,2),{flag:'wx',mode:0o600});
const model=JSON.parse(await readFile(path.join(definitions,'leaves-feedback/model.json'),'utf8'));
const source=await readFile(path.join(definitions,'leaves-feedback/source.nq'),'utf8');
const rules=JSON.parse(await readFile(path.join(definitions,'protocol.json'),'utf8'));
delete rules.noDynamics;delete rules.limits;
const sourceFiles=['leaves-feedback/model.json','leaves-feedback/source.nq','protocol.json'];
await save('input-whitelist.json',await Promise.all(sourceFiles.map(async file=>({file,sha256:sha(await readFile(path.join(definitions,file)))}))));
const graph='urn:archive:feedback:source',iri=id=>'urn:archive:feedback:'+id;
const tasks=Object.keys(rules.tasks),actors=['lin','qiao'];
const cmp=(stock,operator,value)=>({kind:'compare',stock,operator,value:{value,unit:'1'}});
const beforeDigest=hash(model);
model.candidates=model.candidates.filter(c=>!['allocation-certify-certify','allocation-deliver-deliver'].includes(c.id)).map(c=>{
 const [,lin,qiao]=c.id.split('-'),assignment={lin,qiao};
 const checks=[{id:'before_deadline',condition:{kind:'tick_before',tick:7}},{id:'not_already_delivered',condition:cmp('delivered','less',1-1e-9)}];
 for(const actor of actors){
  if(assignment[actor]==='certify'){
   checks.push({id:actor+'_unsigned',condition:cmp('sealed','less',.5)});
   checks.push({id:actor+'_certification_authority',condition:{kind:'any',items:[cmp('clerk','equal',1),...(actor==='lin'?[cmp('lin_clue','equal',1)]:[])]}});
  }
  if(assignment[actor]==='deliver')for(const [name,condition] of [['signed',cmp('sealed','greater_or_equal',1-1e-9)],['backlog',cmp('backlog','less_or_equal',3+1e-9)],['alarm',cmp('alarm','less_or_equal',3+1e-9)]])checks.push({id:actor+'_delivery_'+name,condition});
 }
 return {...c,input:{contract:'rena-causal-guarded-numerical-action/1',description:actors.map(a=>rules.actors[a]+rules.tasks[assignment[a]]).join('；'),checks,
  occurrences:actors.map(actor=>({actor:iri(actor),target:iri(rules.targets[assignment[actor]]==='self'?actor:rules.targets[assignment[actor]]),mechanism:iri(assignment[actor]),source:iri('operating-rules'),exclusive_resources:assignment[actor]==='certify'?[iri('seal')]:assignment[actor]==='deliver'?[iri('registration-slot')]:[]})),numerical:c.input}};
});
assert.equal(hash(model.payload),hash(JSON.parse(await readFile(path.join(definitions,'leaves-feedback/model.json'),'utf8')).payload),'equations and initial state must not change');
await save('model.json',model);await save('protocol.json',{rules,baseModelDigest:beforeDigest,guardedModelDigest:hash(model)});
const artifact=path.join(evidence,'source.nq');
const rdf=source+tasks.map(task=>`<${iri('operating-rules')}> <${iri('defines')}> <${iri(task)}> <${graph}> .\n`).join('');await writeFile(artifact,rdf);
const token=randomBytes(32).toString('hex'),other=randomBytes(32).toString('hex');
const instance='archive-planning',route='/v2/instances/'+instance,sourceRef=iri('planning-source');
const config={bind:'127.0.0.1:0',control_root:path.join(evidence,'control'),credentials:[{token_digest:hash(token),scope:{tenant:1,principal:'archive-planner',authorization_epoch:1},role:'host',instances:[instance]},{token_digest:hash(other),scope:{tenant:1,principal:'other',authorization_epoch:1},role:'restricted',instances:[instance]}],sources:[{source_ref:sourceRef,tenant:1,artifact_path:artifact,artifact_sha256:sha(rdf),access:[{credential_digest:hash(token),named_graphs:[graph]}]}]};
await writeFile(path.join(evidence,'server.json'),JSON.stringify(config),{mode:0o600});
await save('source-identity.json',{script:sha(await readFile(new URL(import.meta.url))),binary:sha(await readFile(binary)),guardedModel:hash(model)});
const wire=[],attempts=[],receipts=[],checks=[],modelCalls=[];let selected=null;
const child=spawn(binary,[path.join(evidence,'server.json')],{stdio:['ignore','pipe','pipe']});
const close=once(child,'close');const logs=[];child.stderr.on('data',x=>logs.push(x));
const state=cp=>Object.fromEntries(Object.entries(cp.stocks).map(([k,v])=>[k,v.value]));
const idOf=step=>'allocation-'+step.lin+'-'+step.qiao;
let serial=0;
async function generate(input,selectOnly=false){
 const id=++serial;
 const request={model:'deepseek-v4.1-flash',stream:false,temperature:0,max_tokens:6500,thinking:{type:'disabled'},messages:[
  {role:'system',content:'你为《零点档案室》规划人物行动。你有Rena真实多步试演工具，先提出自己的多个完整行动方案，再依据逐步计算结果比较并修正。没有别人提供的解法。每人每分钟一个操作，严格使用英文verb rest/process/quiet/certify/deliver；每步形如 {"lin":"process","qiao":"rest"}，此例仅说明结构，不是行动建议。只能依据给定角色知识和规则。返回JSON：{"plans":[{"id":"自定唯一ID","steps":[步骤对象],"reason":"为什么尝试此方案"}],"analysis":"比较思路"}，每次1至3个方案、每个最多7步。收到试演结果后，可以修订方案；只有某个你自己提出的方案已经由试演确认实际delivered>=0.999999999且无拒绝时，才能返回 {"select":"该方案ID","reason":"根据真实比较的选择依据"}。不要根据自然语言自称成功，也不能伪造权限、道具或机制。所有方案仍从当前真实开局试演，不把试演当已发生。'},
  {role:'user',content:JSON.stringify(input)}]};
 if(selectOnly)request.messages[0].content='你正在比较并选择自己已经提出且经Rena真实试演的方案。现在是选择阶段，不再生成方案。请按原目标从feasible_plan_ids中选一个，依据history里的真实后果比较耗时、积压、低语和疲劳。只返回JSON {"select":"你选择的方案ID","reason":"根据试演数据的理由"}。选择不意味着发生；后续仍由Rena重新校验并提交。';
 await save(`llm-${id}-request.json`,request);
 const response=await fetch('https://st8tp3ajl0df3n8b8l8qu.apigateway-cn-beijing.volceapi.com/v1/chat/completions',{method:'POST',headers:{authorization:'Bearer '+process.env.RENA_LLM_AUTH_TOKEN,'content-type':'application/json'},body:JSON.stringify(request),redirect:'error',signal:AbortSignal.timeout(120000)});
 const raw=await response.text();await writeFile(path.join(evidence,`llm-${id}-response.json`),raw,{flag:'wx'});
 const decoded=JSON.parse(raw);modelCalls.push({id,status:response.status,model:decoded.model,usage:decoded.usage,sha256:sha(raw)});
 assert(response.ok,'MODEL_HTTP_'+response.status);assert.notEqual(decoded.choices?.[0]?.finish_reason,'length','MODEL_TRUNCATED');
 return JSON.parse(decoded.choices[0].message.content.replace(/^```(?:json)?\s*/,'').replace(/\s*```$/,''));
}
let result={status:'running'};
try{
 const lines=createInterface({input:child.stdout});const [line]=await Promise.race([once(lines,'line',{signal:AbortSignal.timeout(60000)}),close.then(()=>{throw Error('SERVER_EXIT');})]);
 const base=new URL(JSON.parse(line).listening);assert.equal(base.hostname,'127.0.0.1');assert.notEqual(base.port,'3030');
 const call=async(p,body,deny=false,credential=token)=>{
  const response=await fetch(base.origin+p,{method:body===undefined?'GET':'POST',headers:{authorization:'Bearer '+credential,'content-type':'application/json'},body:body===undefined?undefined:JSON.stringify(body),signal:AbortSignal.timeout(60000)});
  const reply=await response.json();wire.push({route:p,request:body,status:response.status,reply});
  if(deny){assert(!response.ok&&!reply.ok,'EXPECTED_REJECTION');return {status:response.status,reply};}
  assert(response.ok&&reply.ok,p+': '+JSON.stringify(reply));return reply.result;
 };
 const solver=(await call('/v2/solvers')).find(s=>s.reference.id==='native-volume-guarded-actions');assert(solver);
 const capture=await call('/v1/scopes/preview',await profileScopeQuery({sourceRef,graph,profile:model.profile,query:`SELECT ?entity WHERE { GRAPH <${graph}> { ?entity ?p ?v } }`}));
 await call(`/v1/scopes/${capture.capture_id}/confirm`,{reviewed_digest:capture.draft.draft_digest});
 await call(`/v2/scopes/${capture.capture_id}/install`,{instance_id:instance,solver_ref:solver.reference,package:{contract:'rena-rdf-profile-binding/1',schema_revision:'archive-guarded/1',binding_revision:'archive-guarded/1',mechanism_revision:'archive-guarded/1',template:model,
  slots:Object.keys(model.payload.stocks).map(stock=>{const entity={backlog:'queue',alarm:'whispers',fatigue_lin:'lin',fatigue_qiao:'qiao',sealed:'manifest',delivered:'manifest',clerk:'clerk',lin_clue:'lin'}[stock];return {target_pointer:`/stocks/${stock}/initial/value`,path:{subject:{kind:'iri',iri:iri(entity)},steps:[{graph,predicate:iri(stock)}]},codec:{kind:'typed_double',datatype:'http://www.w3.org/2001/XMLSchema#double',target_unit_pointer:`/stocks/${stock}/initial/unit`,unit:{source_unit:'1',target_unit:'1',source_dimension:'dimensionless',target_dimension:'dimensionless',scale:'ratio',numerator:1,denominator:1,source_unit_path:null}}};})}});
 const initial=await call(route),offer=await call(route+'/offers',{});await save('initial.json',initial);
 assert(!offer.input.ordered_candidates.includes('allocation-rest-certify'));
 assert(!offer.input.ordered_candidates.includes('allocation-deliver-rest'));
 const draftBody=candidate=>({operation_id:'negative-'+randomBytes(8).toString('hex'),offer,candidate,budget:{max_wall_ms:5000,max_microsteps:100},expires_at_unix_ms:Date.now()+60000});
 for(const candidate of ['allocation-rest-certify','allocation-deliver-rest'])checks.push({name:candidate,...await call(route+'/drafts',draftBody(candidate),true)});
 const forged=structuredClone(offer);forged.input.ordered_candidates.push('allocation-rest-certify');
 checks.push({name:'forged-offer',...await call(route+'/drafts',{...draftBody('allocation-rest-certify'),offer:forged},true)});
 const trialBody=plans=>({contract:'rena-causal-profile-trial/1',expected_head:initial.head,expected_epoch:initial.epoch,plans,budget:{max_wall_ms:30000,max_microsteps:1000}});
 const safe=[{id:'budget-probe',candidates:['allocation-rest-rest']}];
 checks.push({name:'trial-other-subject',...await call(route+'/trials',trialBody(safe),true,other)});
 checks.push({name:'trial-stale-head',...await call(route+'/trials',{...trialBody(safe),expected_head:'0'.repeat(64)},true)});
 checks.push({name:'trial-budget',...await call(route+'/trials',{...trialBody(safe),budget:{max_wall_ms:30000,max_microsteps:1}},true)});
 assert.deepEqual(await call(route),initial,'negative requests must not advance instance');
 // Server diagnostic reasons, not client business validation.
 const negativeTrial=await call(route+'/trials',trialBody([{id:'unauthorized',candidates:['allocation-rest-certify']},{id:'premature',candidates:['allocation-deliver-rest']} ]));
 assert(negativeTrial.plans.every(p=>p.rejection&&p.steps.length===0));checks.push({name:'server-trial-preconditions',result:negativeTrial});
 if(mode==='preflight'){result={status:'preflight',checks:checks.length};}
 else{
  const history=[];const plans=new Map();
  for(let round=0;round<6;round++){
   const answer=await generate({rules,scenario:{clerk:false,clue:true},current:state(initial.checkpoint),currentOffer:offer.input,history,remainingProposalRounds:5-round});
   attempts.push({round,answer});
   if(answer.select){
    const chosen=plans.get(answer.select);assert(chosen&&chosen.trial.final_checkpoint.stocks.delivered.value>=1-1e-9&&!chosen.trial.rejection,'UNVERIFIED_SELECTION');selected={...chosen,reason:answer.reason};break;
   }
   assert(Array.isArray(answer.plans)&&answer.plans.length>=1&&answer.plans.length<=3,'PLAN_FORMAT');
   for(const plan of answer.plans){assert(typeof plan.id==='string'&&!plans.has(plan.id));assert(Array.isArray(plan.steps)&&plan.steps.length>0&&plan.steps.length<=7);for(const s of plan.steps)assert(actors.every(a=>tasks.includes(s[a])));}
   const trials=await call(route+'/trials',trialBody(answer.plans.map(p=>({id:p.id,candidates:p.steps.map(idOf)}))));
   assert.equal(trials.committed,false);assert.equal(trials.basis.head,initial.head);
   assert.deepEqual(await call(route),initial,'multi-step trial must leave actual head and history unchanged');
   const compact=trials.plans.map(t=>({id:t.id,steps:t.steps.map(s=>({candidate:s.candidate,tick:s.tick,state:state(s.output.checkpoint)})),rejection:t.rejection,final:state(t.final_checkpoint)}));
   for(const plan of answer.plans)plans.set(plan.id,{plan,trial:trials.plans.find(t=>t.id===plan.id)});
   history.push({proposed:answer.plans,results:compact});attempts.at(-1).trials=trials;
   console.log('TRIAL='+JSON.stringify(compact));
   const feasible=[...plans].filter(([,v])=>!v.trial.rejection&&v.trial.final_checkpoint.stocks.delivered.value>=1-1e-9).map(([id])=>id);
   if(feasible.length){
    const choice=await generate({rules,current:state(initial.checkpoint),history,feasible_plan_ids:feasible},true);
    attempts.push({phase:'selection',answer:choice});assert(feasible.includes(choice.select),'UNVERIFIED_SELECTION');
    selected={...plans.get(choice.select),reason:choice.reason};break;
   }
  }
  if(!selected){result={status:'model-did-not-find-and-select-feasible-plan',initialHead:initial.head};}
  else{
   await save('model-selected-plan.json',selected);
   for(const [index,step] of selected.plan.steps.entries()){
    const before=await call(route),currentOffer=await call(route+'/offers',{}),operation='model-plan-'+index+'-'+hash(step);
    const draft=await call(route+'/drafts',{operation_id:operation,offer:currentOffer,candidate:idOf(step),budget:{max_wall_ms:10000,max_microsteps:100},expires_at_unix_ms:Date.now()+60000});
    assert.equal((await call(route)).head,before.head);
    const receipt=await call(route+'/operations/'+operation+'/commit',{expected_draft_digest:draft.draft_digest});
    assert.deepEqual(await call(route+'/receipts/'+operation),receipt);assert.deepEqual(await call(route+'/operations/'+operation+'/commit',{expected_draft_digest:draft.draft_digest}),receipt);
    assert.equal(receipt.parent,before.head);
    const actual=state(receipt.output.checkpoint),predicted=state(selected.trial.steps[index].output.checkpoint);assert.deepEqual(actual,predicted);
    const sparql=await call(route+'/simulation/sparql',{query:'SELECT ?s ?p ?v WHERE { GRAPH <urn:rena:simulation:current> { ?s ?p ?v } }'});
    const events=await call(route+'/simulation/sparql',{query:'SELECT ?event ?actor ?target ?mechanism ?source ?head WHERE { GRAPH <urn:rena:simulation:events> { ?event a <urn:rena:simulation:GuardedNumericalAction>; <urn:rena:simulation:actor> ?actor; <urn:rena:simulation:target> ?target; <urn:rena:simulation:mechanism> ?mechanism; <urn:rena:simulation:source> ?source; <urn:rena:simulation:head> ?head } }'});
    assert.equal(events.results.bindings.length,(index+1)*2);assert.equal(events.results.bindings.filter(r=>r.head.value===receipt.head).length,2);
    for(const [key,val] of Object.entries(actual)){const r=sparql.results.bindings.find(r=>r.p.value===iri(key));assert(r);assert.equal(Number(r.v.value),val);}
    receipts.push({step,receipt,sha256:hash(receipt),sparql,events});console.log('COMMIT='+JSON.stringify({tick:receipt.tick,step,actual}));
   }
   const final=await call(route);assert(final.checkpoint.stocks.delivered.value>=1-1e-9);
   checks.push({name:'old-trial-after-commit',...await call(route+'/trials',trialBody(safe),true)});
   result={status:'real-model-plan-delivered',selected:selected.plan,reason:selected.reason,initialHead:initial.head,finalHead:final.head,finalTick:final.tick,final:state(final.checkpoint)};
  }
 }
}catch(error){result={status:'error',error:String(error)};console.error(error);process.exitCode=1;}
finally{
 child.kill('SIGTERM');await Promise.race([close,new Promise(r=>setTimeout(r,5000))]);await writeFile(path.join(evidence,'server.log'),Buffer.concat(logs));
 await save('http.json',wire);await save('attempts.json',attempts);await save('receipts.json',receipts);await save('checks.json',checks);await save('model-calls.json',modelCalls);await save('result.json',result);console.log('FINAL='+JSON.stringify(result));
}
