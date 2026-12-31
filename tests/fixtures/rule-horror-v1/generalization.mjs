// Newly frozen variants; no old successful plan or search witness enters model input.
// Rena validates and executes. Native Laya and DeepSeek rank the same trial-derived Offer.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {createInterface} from 'node:readline';
import {readFile,writeFile,mkdir,mkdtemp} from 'node:fs/promises';
import {createHash,randomBytes} from 'node:crypto';
import path from 'node:path';
import {profileScopeQuery} from '../../../crates/rena-causal-http/ui/profile-scope.mjs';

const [binary,root,definition,layaConfig,mode='run']=process.argv.slice(2);
assert(binary&&root&&definition&&layaConfig&&['run','preflight'].includes(mode));
const sha=x=>createHash('sha256').update(x).digest('hex'),hash=x=>sha(JSON.stringify(x));
await mkdir(root,{recursive:true});const evidence=await mkdtemp(path.join(root,'variants-'));console.log('EVIDENCE_ROOT='+evidence);
const save=(name,v)=>writeFile(path.join(evidence,name),JSON.stringify(v,null,2),{flag:'wx',mode:0o600});
const baseline=JSON.parse(await readFile(path.join(definition,'model.json'),'utf8'));
const variants=[
 {id:'V01',label:'积压增多',backlog:9,alarm:1,deadline:7},
 {id:'V02',label:'低语高且交付阈值收紧',backlog:4,alarm:4.4,deadline:6,deliveryAlarm:2},
 {id:'V03',label:'林墨疲惫，疲劳增长和恢复加快',backlog:6,alarm:1,linFatigue:3,tire:0.55,recovery:1.2,deadline:7},
 {id:'V04',label:'交接观察属于乔',backlog:5.5,alarm:1,linClue:0,qiaoClue:1,deadline:6},
 {id:'V05',label:'只有乔可交付',backlog:5,alarm:1.4,deliveryActor:'qiao',deadline:5},
 {id:'V06',label:'签章时也须安静',backlog:6.8,alarm:2,certificationAlarm:1.1,deadline:7},
 {id:'V07',label:'副章许可撤销',backlog:2.5,alarm:0.7,clerkOnly:true,deadline:5},
].map(v=>({linFatigue:0,qiaoFatigue:0,linClue:1,qiaoClue:0,tire:0.4,recovery:0.8,deliveryAlarm:3,certificationAlarm:null,deliveryActor:null,clerkOnly:false,...v}));
const tasks=['rest','process','quiet','certify','deliver'];
const labels={rest:'rest',process:'process files',quiet:'calm whispers',certify:'certify manifest',deliver:'deliver manifest'};
const short={rest:'R',process:'P',quiet:'Q',certify:'C',deliver:'D'};
const entities={backlog:'queue',alarm:'whispers',fatigue_lin:'lin',fatigue_qiao:'qiao',sealed:'manifest',delivered:'manifest',clerk:'clerk',lin_clue:'lin',qiao_clue:'qiao'};
const iri=(v,id)=>`urn:archive:${v.id}:${id}`;
const graph=v=>iri(v,'source');
const cmp=(stock,operator,value)=>({kind:'compare',stock,operator,value:{value,unit:'1'}});
function modelFor(v){
 const m=structuredClone(baseline);m.payload.model_id='archive-variant-'+v.id;
 m.payload.stocks.qiao_clue={initial:{value:v.qiaoClue,unit:'1'},minimum:0,maximum:1000};m.visible.push('qiao_clue');
 for(const [k,value]of Object.entries({backlog:v.backlog,alarm:v.alarm,fatigue_lin:v.linFatigue,fatigue_qiao:v.qiaoFatigue,lin_clue:v.linClue}))m.payload.stocks[k].initial.value=value;
 for(const actor of ['lin','qiao']){
  m.payload.flows['tire_'+actor].equation=`feedback*${v.tire}*(1-${actor}_rest)/minute`;
  m.payload.flows['recover_'+actor].equation=`feedback*${v.recovery}*${actor}_rest*fatigue_${actor}/minute`;
 }
 for(const c of m.candidates){
  const [,lin,qiao]=c.id.split('-'),a={lin,qiao};
  for(const occurrence of c.input.occurrences)for(const key of ['actor','target','source','mechanism'])occurrence[key]=occurrence[key].replace('urn:archive:feedback:',`urn:archive:${v.id}:`);
  for(const occurrence of c.input.occurrences)occurrence.exclusive_resources=occurrence.exclusive_resources.map(x=>x.replace('urn:archive:feedback:',`urn:archive:${v.id}:`));
  c.input.description=`Lin ${labels[lin]}; Qiao ${labels[qiao]}`;
  for(const check of c.input.checks){
   if(check.id==='before_deadline')check.condition.tick=v.deadline;
   if(check.id.endsWith('_certification_authority')){
    const actor=check.id.startsWith('lin')?'lin':'qiao';
    check.condition={kind:'any',items:[cmp('clerk','equal',1),...(v.clerkOnly?[]:[cmp(actor+'_clue','equal',1)])]};
   }
   if(check.id.endsWith('_delivery_alarm'))check.condition.value.value=v.deliveryAlarm+1e-9;
  }
  for(const actor of ['lin','qiao']){
   if(a[actor]==='certify'&&v.certificationAlarm!==null)c.input.checks.push({id:actor+'_certification_alarm',condition:cmp('alarm','less_or_equal',v.certificationAlarm+1e-9)});
   if(a[actor]==='deliver'&&v.deliveryActor&&actor!==v.deliveryActor)c.input.checks.push({id:actor+'_not_designated_receiver',condition:cmp('clerk','equal',1)});
  }
 }
 return m;
}
function rulesFor(v){return {
 title:'The Midnight Archive',actors:['lin','qiao'],verbs:tasks,
 premise:'The clerk is absent. Lin and Qiao cooperate on ONE SHARED manifest. ONE authorized actor certifies it ONCE; either eligible actor may subsequently deliver that same manifest. The certifier and deliverer need not be the same person. Each person can do one primitive action per minute. There is one seal and one submission slot; simultaneous use of either is forbidden.',
 stateSemantics:{sealed:'Certification of the ONE shared manifest is complete when sealed>=0.999999999. There is no additional sealing operation. Either actor can use the resulting certified manifest.',lin_clue:'Lin already observed the handover if 1; no new observation action is required',qiao_clue:'Qiao already observed the handover if 1',delivered:'The ONE shared manifest was delivered when delivered>=0.999999999'},
 actionEffects:{certify:'If authorized, increments shared sealed by 1 over this minute, enabling either eligible actor to deliver in a LATER interval. Only one certification is needed in total.',deliver:'If interval-start delivery guards pass, increments shared delivered by 1 over this minute. Does not require the delivering actor to be the certifier.',process:'Reduces backlog through the processing flow defined below.',quiet:'Increases alarm decay by 0.7*alarm per calming actor per minute.',rest:'Reduces own fatigue through the recovery flow defined below.'},
 initial:{backlog:v.backlog,alarm:v.alarm,fatigue_lin:v.linFatigue,fatigue_qiao:v.qiaoFatigue,lin_clue:v.linClue,qiao_clue:v.qiaoClue,sealed:false,delivered:false},deadline:v.deadline,
 certification:v.clerkOnly?'The spare seal is revoked. Only a present clerk can certify. Handover observation grants no certification authority.':`An actor can certify only if that actor observed the handover. Lin observation=${v.linClue}; Qiao observation=${v.qiaoClue}. Certification takes one minute.`,
 certificationAlarm:v.certificationAlarm,
 delivery:`At the START of the delivery interval: already certified, backlog<=3, alarm<=${v.deliveryAlarm}. ${v.deliveryActor?'Only '+v.deliveryActor+' may deliver.':'Either actor may deliver.'} Completion at minute ${v.deadline} is allowed. Preconditions do not retroactively revoke a delivery admitted at its interval start.`,
 dynamics:`Each minute new backlog rate=0.8+0.2*alarm. Each processor removes at rate=3*backlog/(backlog+1)/(1+0.2*alarm)/(1+0.3*own fatigue). Alarm growth=0.22*backlog+0.25*number processing+0.4*number certifying; alarm decay=(0.4+0.7*number calming)*alarm. Non-rest work adds fatigue at ${v.tire}/min; rest reduces own fatigue at ${v.recovery}*fatigue/min. Euler dt0.1min; all shared-before actions advance one minute.`,
 goals:['deliver before deadline','among successful plans minimize completion minutes','then minimize sum of fatigue','then minimize final alarm'],
 limits:'No new actions, hidden tools, unauthorized certification, or invented outcomes. A stop for missing mechanism is valid. Actor permissions are checked by the server.'};}
const cases=variants.map(v=>({variant:v,model:modelFor(v),rules:rulesFor(v)}));
const frozen={contract:'rena-archive-novel-variants/1',created:new Date().toISOString(),maxProposalRounds:4,maxPlansPerRound:3,maxRankedFeasiblePlans:3,minimumDistinctFeasibleBeforeRanking:2,primaryLayaOrder:'sha256-sorted stable opaque option ids',reverseOrderProbe:true,cases};
await save('frozen-cases.json',frozen);await save('freeze.json',{canonicalSha256:hash(frozen),fileSha256:sha(await readFile(path.join(evidence,'frozen-cases.json'))),definitionSha256:sha(await readFile(path.join(definition,'model.json'))),scriptSha256:sha(await readFile(new URL(import.meta.url))),serverSha256:sha(await readFile(binary)),claim:'newly specified local variants; not a claim about unknown training data'});
const token=randomBytes(32).toString('hex');const instances=variants.flatMap(v=>['sim','deepseek','laya','rank','reverse'].map(a=>v.id+'-'+a));
const rdf=cases.map(({variant:v,model:m})=>Object.entries(m.payload.stocks).map(([k,s])=>`<${iri(v,entities[k])}> <${iri(v,k)}> "${s.initial.value}"^^<http://www.w3.org/2001/XMLSchema#double> <${graph(v)}> .\n`).join('')).join('');
const artifact=path.join(evidence,'variants.nq');await writeFile(artifact,rdf);
const config={bind:'127.0.0.1:0',control_root:path.join(evidence,'control'),credentials:[{token_digest:hash(token),scope:{tenant:1,principal:'variant-research',authorization_epoch:1},role:'host',instances}],sources:[{source_ref:'urn:archive:variant-source',tenant:1,artifact_path:artifact,artifact_sha256:sha(rdf),access:[{credential_digest:hash(token),named_graphs:variants.map(graph)}]}],laya_providers:JSON.parse(await readFile(layaConfig,'utf8'))};
await writeFile(path.join(evidence,'server.json'),JSON.stringify(config),{mode:0o600});
const wire=[],runs=[],calls=[];let serial=0;
async function llm(input,phase){
 const n=++serial;
 const system=phase==='propose'?'You plan actions for The Midnight Archive. Propose up to 3 DIFFERENT complete plans using only allowed primitives. Use the Rena trial results to revise failed plans. Aim to find at least two different feasible plans to compare. You have no prior solution. Return JSON {"plans":[{"id":"unique id","steps":[{"lin":"verb","qiao":"verb"}],"reason":"why"}],"analysis":"comparison"}, at most 7 steps per plan. Or {"stop":"explicit reason / missing mechanism"}. Do not claim success without trial evidence.':'Choose ONE option from the supplied exact visible Offer. Use its declared objectives and actual Rena trial consequences. Return only JSON {"candidate":"option id","reason":"evidence-based comparison"}. Do not generate a new option.';
 const request={model:'deepseek-v4.1-flash',stream:false,temperature:0,max_tokens:phase==='propose'?5000:1200,thinking:{type:'disabled'},messages:[{role:'system',content:system},{role:'user',content:JSON.stringify(input)}]};
 await save(`llm-${n}-request.json`,request);
 const response=await fetch('https://st8tp3ajl0df3n8b8l8qu.apigateway-cn-beijing.volceapi.com/v1/chat/completions',{method:'POST',headers:{authorization:'Bearer '+process.env.RENA_LLM_AUTH_TOKEN,'content-type':'application/json'},body:JSON.stringify(request),redirect:'error',signal:AbortSignal.timeout(120000)});
 const raw=await response.text();await writeFile(path.join(evidence,`llm-${n}-response.json`),raw,{flag:'wx'});const data=JSON.parse(raw);
 calls.push({id:n,phase,status:response.status,model:data.model,usage:data.usage,sha256:sha(raw)});
 assert(response.ok&&data.choices?.[0]?.finish_reason!=='length','MODEL_HTTP_OR_TRUNCATION');
 return {call:n,value:JSON.parse(data.choices[0].message.content.replace(/^```(?:json)?\s*/,'').replace(/\s*```$/,''))};
}
const state=cp=>Object.fromEntries(Object.entries(cp.stocks).map(([k,v])=>[k,v.value]));
const planId=step=>'allocation-'+step.lin+'-'+step.qiao;
const route=id=>'/v2/instances/'+id;
const child=spawn(binary,[path.join(evidence,'server.json')],{stdio:['ignore','pipe','pipe']});const close=once(child,'close');const logs=[];child.stderr.on('data',x=>logs.push(x));
let result;
try{
 const lines=createInterface({input:child.stdout});const [line]=await Promise.race([once(lines,'line',{signal:AbortSignal.timeout(90000)}),close.then(()=>{throw Error('SERVER_EXIT');})]);const base=new URL(JSON.parse(line).listening);assert.equal(base.hostname,'127.0.0.1');assert.notEqual(base.port,'3030');
 const http=async(p,body)=>{const response=await fetch(base.origin+p,{method:body===undefined?'GET':'POST',headers:{authorization:'Bearer '+token,'content-type':'application/json'},body:body===undefined?undefined:JSON.stringify(body),signal:AbortSignal.timeout(60000)});const reply=await response.json();wire.push({route:p,request:body,status:response.status,reply});assert(response.ok&&reply.ok,p+': '+JSON.stringify(reply));return reply.result;};
 const solvers=await http('/v2/solvers');const guarded=solvers.find(s=>s.reference.id==='native-volume-guarded-actions');const finite=solvers.find(s=>s.reference.id==='native-finite-external-action');assert(guarded&&finite);
 const providers=(await http('/v2/providers')).entries.map(e=>e.descriptor??e).filter(d=>d.kind==='native_laya');assert.equal(providers.length,1);const provider=providers[0];await save('laya-provider.json',provider);
 async function install(item,id){
  const {variant:v,model:m}=item;
  const capture=await http('/v1/scopes/preview',await profileScopeQuery({sourceRef:'urn:archive:variant-source',graph:graph(v),profile:m.profile,query:`SELECT ?entity WHERE { GRAPH <${graph(v)}> { ?entity ?p ?v } }`}));
  await http(`/v1/scopes/${capture.capture_id}/confirm`,{reviewed_digest:capture.draft.draft_digest});
  await http(`/v2/scopes/${capture.capture_id}/install`,{instance_id:id,solver_ref:guarded.reference,package:{contract:'rena-rdf-profile-binding/1',schema_revision:'archive-variants/1',binding_revision:'archive-variants/1',mechanism_revision:'archive-variants/1',template:m,slots:Object.keys(m.payload.stocks).map(k=>({target_pointer:`/stocks/${k}/initial/value`,path:{subject:{kind:'iri',iri:iri(v,entities[k])},steps:[{graph:graph(v),predicate:iri(v,k)}]},codec:{kind:'typed_double',datatype:'http://www.w3.org/2001/XMLSchema#double',target_unit_pointer:`/stocks/${k}/initial/unit`,unit:{source_unit:'1',target_unit:'1',source_dimension:'dimensionless',target_dimension:'dimensionless',scale:'ratio',numerator:1,denominator:1,source_unit_path:null}}}))}});
  return http(route(id));
 }
 async function trial(id,initial,plans){return http(route(id)+'/trials',{contract:'rena-causal-profile-trial/1',expected_head:initial.head,expected_epoch:initial.epoch,plans:plans.map(p=>({id:p.id,candidates:p.steps.map(planId)})),budget:{max_wall_ms:30000,max_microsteps:1000}});}
 function comparisonModel(options,v){
  const action=description=>({description,argument_domains:{},admission:{kind:'constant',value:true},outcome:{kind:'constant',value:true},success_effects:[],failure_effects:null,is_wait:false,public_cost:{}});
  return {contract:'rena-causal-profile-model/1',schema:'rena-causal/finite-model/1',profile:'rena-causal-finite-epistemic/1',version:'1',visible:['ranking_only'],candidates:options.map(o=>({id:o.id,input:{action_id:o.id,arguments:{}}})),payload:{schema:'rena-causal/finite-model/1',profile:'rena-causal-finite-epistemic/1',model_id:'plan-comparison-'+v.id,version:'1',fields:{ranking_only:{domain:{kind:'bool'},description:'comparison only'}},initial:{ranking_only:{kind:'bool',value:true}},facts:{},initial_cognition:[],actions:Object.fromEntries(options.map(o=>[o.id,action(o.description)])),schedules:{},cognition_policy:{version:'1',holders:['planner'],sources:['trial'],knowledge_sources:['trial'],max_records:16},disclosure:{version:'1',holder:'planner',public_facts:[],cognition_facts:[],cognition_kinds:['observation'],question:`Choose a plan: first deliver within ${v.deadline} min; then fewer minutes; then less total fatigue; then lower final alarm. Abort does not deliver.`,context:['Steps are Lin/Qiao pairs. C=certify,P=process,Q=calm whispers,R=rest,D=deliver. B/A lists actual Rena backlog/alarm at each minute end. All listed non-abort plans passed server preconditions.'],goals:[{id:'delivery',description:'Deliver before deadline',priority:1}],context_max_bytes:14000},wait_limit:8}};
 }
 async function layaDecision(id,label){const offer=await http(route(id)+'/offers',{});const record=await http(route(id)+'/provider-calls',{contract:'rena-decision-provider-call/1',call_id:label,expected_head:offer.head,expected_epoch:offer.epoch,provider:provider.identity,run_owner:null,cache:'bypass',budget:provider.limits});assert(record.backend_invoked===true&&record.cache_origin===null);assert.deepEqual(record.binding.input,offer.input);assert.deepEqual((await http(route(id))).steps,[]);return {offer,record};}
 async function execute(item,id,option){
  const initial=await install(item,id);const trace={initial:state(initial.checkpoint),steps:[]};
  if(option.abort){trace.status='abstained';trace.final=trace.initial;return trace;}
  for(const [i,step]of option.plan.steps.entries()){
   const before=await http(route(id)),offer=await http(route(id)+'/offers',{}),operation='choice-'+i+'-'+hash(step);
   const draft=await http(route(id)+'/drafts',{operation_id:operation,offer,candidate:planId(step),budget:{max_wall_ms:10000,max_microsteps:100},expires_at_unix_ms:Date.now()+60000});assert.equal((await http(route(id))).head,before.head);
   const receipt=await http(route(id)+'/operations/'+operation+'/commit',{expected_draft_digest:draft.draft_digest});assert.deepEqual(await http(route(id)+'/receipts/'+operation),receipt);
   const actual=state(receipt.output.checkpoint);assert.deepEqual(actual,state(option.trial.steps[i].output.checkpoint));
   const sparql=await http(route(id)+'/simulation/sparql',{query:'SELECT ?s ?p ?v WHERE { GRAPH <urn:rena:simulation:current> { ?s ?p ?v } }'});
   for(const [k,value]of Object.entries(actual)){const row=sparql.results.bindings.find(r=>r.p.value===iri(item.variant,k));assert(row);assert.equal(Number(row.v.value),value);}
   const events=await http(route(id)+'/simulation/sparql',{query:'SELECT ?e ?actor ?head WHERE { GRAPH <urn:rena:simulation:events> { ?e a <urn:rena:simulation:GuardedNumericalAction>; <urn:rena:simulation:actor> ?actor; <urn:rena:simulation:head> ?head } }'});assert.equal(events.results.bindings.length,2*(i+1));
   trace.steps.push({step,receipt,receiptSha256:hash(receipt),state:actual,sparql,events});
  }
  trace.final=trace.steps.at(-1).state;trace.status=trace.final.delivered>=1-1e-9?'delivered':'not-delivered';return trace;
 }
 for(const item of cases){
  const v=item.variant,run={variant:v,attempts:[],status:'running'};runs.push(run);
  try{
   const id=v.id+'-sim',initial=await install(item,id);run.initial=state(initial.checkpoint);const pool=new Map(),history=[];
   if(mode==='preflight'){
    const t=await trial(id,initial,[{id:'smoke',steps:[{lin:'rest',qiao:'rest'}]}]);assert.equal(t.committed,false);assert.deepEqual(await http(route(id)),initial);run.status='installed';continue;
   }
   for(let round=0;round<4;round++){
    const answer=await llm({rules:item.rules,initial:run.initial,history,remainingRounds:4-round},'propose');run.attempts.push(answer);
    if(answer.value.stop){run.stop=answer.value.stop;break;}
    const proposed=answer.value.plans;assert(Array.isArray(proposed)&&proposed.length>0&&proposed.length<=3,'PLAN_FORMAT');
    for(const p of proposed){assert(Array.isArray(p.steps)&&p.steps.length>0&&p.steps.length<=7);for(const s of p.steps)assert(tasks.includes(s.lin)&&tasks.includes(s.qiao));p.id=`round${round}-${p.id}`;}
    const tried=await trial(id,initial,proposed);run.attempts.at(-1).trials=tried;assert.deepEqual(await http(route(id)),initial,'trials advanced real state');
    const feedback=tried.plans.map(t=>({id:t.id,steps:t.steps.map(s=>({candidate:s.candidate,tick:s.tick,state:state(s.output.checkpoint)})),rejection:t.rejection,final:state(t.final_checkpoint)}));history.push({plans:proposed,results:feedback});
    for(const p of proposed){const t=tried.plans.find(t=>t.id===p.id);if(!t.rejection&&t.final_checkpoint.stocks.delivered.value>=1-1e-9)pool.set(hash(p.steps),{plan:p,trial:t});}
    console.log(JSON.stringify({variant:v.id,round,feasible:pool.size,rejections:feedback.map(t=>t.rejection?.checks??null)}));
    if(pool.size>=2)break;
   }
   run.feasibleCount=pool.size;
   if(pool.size===0){run.status='no-feasible-model-plan';run.laya={status:'not-run-no-feasible-options'};run.deepseek={status:'no-executable-plan'};continue;}
   const options=[...pool.values()].slice(0,3).map((p,index)=>{
    const final=state(p.trial.final_checkpoint),steps=p.plan.steps.map(s=>short[s.lin]+'/'+short[s.qiao]).join(' '),trace=p.trial.steps.map(s=>{const f=state(s.output.checkpoint);return f.backlog.toFixed(3)+'/'+f.alarm.toFixed(3);}).join(' ');
    return {...p,id:'P'+index,description:`Deliver=true at minute ${p.plan.steps.length}. Steps ${steps}. B/A ${trace}. Final fatigue Lin=${final.fatigue_lin.toFixed(3)},Qiao=${final.fatigue_qiao.toFixed(3)}.`,score:[0,p.plan.steps.length,final.fatigue_lin+final.fatigue_qiao,final.alarm]};
   });
   options.sort((a,b)=>sha(v.id+a.id).localeCompare(sha(v.id+b.id)));run.options=options;
   if(options.length===1){run.deepseek={status:'sole-feasible-plan',execution:await execute(item,v.id+'-deepseek',options[0])};run.laya={status:'not-run-sole-feasible-plan'};run.status='completed-singleton';continue;}
   const ranked=v.id+'-rank';await http('/v2/instances',{id:ranked,model:comparisonModel(options,v),solver_ref:finite.reference});
   const offer=await http(route(ranked)+'/offers',{});
   const deep=await llm({input:offer.input},'select');const deepOption=options.find(o=>o.id===deep.value.candidate);assert(deepOption,'INVALID_DEEPSEEK_CHOICE');run.deepseek={decision:deep,offer,execution:await execute(item,v.id+'-deepseek',deepOption)};
   const laya=await layaDecision(ranked,'rank-plans');run.laya=laya;
   if(laya.record.status==='succeeded'&&laya.record.reply.outcome.kind==='prediction'){
    const distribution=laya.record.reply.outcome.prediction.distribution;
    const chosen=[...distribution].sort((a,b)=>b.probability-a.probability)[0].candidate;const option=options.find(o=>o.id===chosen);assert(option);run.laya.choice=chosen;run.laya.execution=await execute(item,v.id+'-laya',option);
    const reverse=v.id+'-reverse';await http('/v2/instances',{id:reverse,model:comparisonModel([...options].reverse(),v),solver_ref:finite.reference});run.laya.reverse=await layaDecision(reverse,'rank-reversed');
    if(run.laya.reverse.record.reply?.outcome.kind==='prediction')run.laya.reverseChoice=[...run.laya.reverse.record.reply.outcome.prediction.distribution].sort((a,b)=>b.probability-a.probability)[0].candidate;
   }else run.laya.failure='Native inference did not return a usable prediction; no substitute ranking executed.';
   run.status='completed';
   console.log(JSON.stringify({variant:v.id,deepseek:run.deepseek.execution.status,laya:run.laya.choice??run.laya.failure,reverse:run.laya.reverseChoice}));
  }catch(error){run.status='error';run.error=String(error);console.error(v.id,error);}
  finally{await save(v.id+'-result.json',run);}
 }
 result={mode,cases:runs.map(r=>({id:r.variant.id,status:r.status,feasible:r.feasibleCount,deepseek:r.deepseek?.execution?.status,laya:r.laya?.execution?.status,error:r.error}))};
}catch(error){result={status:'error',error:String(error)};console.error(error);process.exitCode=1;}
finally{child.kill('SIGTERM');await Promise.race([close,new Promise(r=>setTimeout(r,5000))]);await writeFile(path.join(evidence,'server.log'),Buffer.concat(logs));await save('http.json',wire);await save('runs.json',runs);await save('model-calls.json',calls);await save('result.json',result);console.log('FINAL='+JSON.stringify(result));}
