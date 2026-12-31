// Research application: authored laws and primitive capabilities, no authored plan.
// Business admission is enforced here; numerical drafts/CAS/RDF are Rena's.
// This is NOT a general public hybrid solver or a new-mechanism acceptance gate.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createHash,randomBytes} from 'node:crypto';
import {once} from 'node:events';
import {mkdir,readFile,writeFile,mkdtemp} from 'node:fs/promises';
import {createInterface} from 'node:readline';
import path from 'node:path';
import {profileScopeQuery} from '../../../crates/rena-causal-http/ui/profile-scope.mjs';

const [binary,root,mode='run']=process.argv.slice(2);
assert(binary&&root&&['run','preflight','diagnostic-replay'].includes(mode));
const sha=x=>createHash('sha256').update(x).digest('hex');
const hash=x=>sha(JSON.stringify(x));
await mkdir(root,{recursive:true});
const evidence=await mkdtemp(path.join(root,'archive-feedback-'));
console.log('EVIDENCE_ROOT='+evidence);
const save=(name,v)=>writeFile(path.join(evidence,name),JSON.stringify(v,null,2),{flag:'wx',mode:0o600});
const qty=(value,unit='1')=>({value,unit});
const profile='rena-causal-volume-sd-grid/1';
const graph='urn:archive:feedback:source';
const instance='midnight-archive-feedback';
const route='/v2/instances/'+instance;
const actors=['lin','qiao'];
const tasks=['rest','process','quiet','certify','deliver'];
const taskNames={rest:'休息',process:'整理待归档件',quiet:'安抚低语',certify:'办理名单签章',deliver:'提交名单'};
const targets={rest:'self',process:'queue',quiet:'whispers',certify:'manifest',deliver:'manifest'};
const initial={backlog:6,alarm:1,fatigue_lin:0,fatigue_qiao:0,sealed:0,delivered:0,clerk:0,lin_clue:0};
const initialFor=scenario=>({...initial,clerk:scenario.clerk?1:0,lin_clue:scenario.clue?1:0});
const labels={backlog:'待归档工作量',alarm:'低语强度',fatigue_lin:'林墨疲劳',fatigue_qiao:'乔疲劳',sealed:'名单签章完成量',delivered:'名单提交完成量',clerk:'值班员在岗指示量',lin_clue:'林墨已观察交接指示量'};
const entities={backlog:'queue',alarm:'whispers',fatigue_lin:'lin',fatigue_qiao:'qiao',sealed:'manifest',delivered:'manifest',clerk:'clerk',lin_clue:'lin'};
const iri=id=>'urn:archive:feedback:'+id;
const scenarios=[{id:'stays',clerk:true,clue:true},{id:'leaves',clerk:false,clue:true},{id:'leaves-no-clue',clerk:false,clue:false}];
const deadline=7;
const rules={
  title:'零点档案室：低语回流',revision:'research-1',deadline,
  premise:'林墨与乔在零点前有七分钟把一份名单签章并交入登记口。未归档的档案会低语；低语又使新档案回流，整理效率下降。两人都在大厅，数字仪表和下述规章公开可见。',
  actors:{lin:'林墨',qiao:'乔'},tasks:taskNames,targets,
  actionSignatures:tasks.map(verb=>({actor:['lin','qiao'],verb,target:targets[verb]})),
  completionTolerance:1e-9,
  capabilities:'每人每分钟做一个操作，两人可以同时行动；同一枚印章和登记口每分钟各只能一人使用。process和quiet均允许协作。动作可自由组合，未定义的操作要报告unsupported，不能自行补道具、知识、授权或成功。',
  certification:'值班员在岗时，任一人可请其签章。离岗时，只有亲历交接的林墨知道副章的合法用法，乔不知道。无交接线索时两人都不能自行签章。certify花费一整分钟；同一开局状态不能先签后交。',
  delivery:'提交的区间开始时须已有签章、待归档量不高于3、低语不高于3；登记口会占用一人整分钟，第7分钟末完成仍有效。提交不以模型文字为准。',
  feedback:'每分钟新增待归档量=0.8+0.2*低语；每个整理者的处理率=3*待归档/(待归档+1)/(1+0.2*低语)/(1+0.3*本人疲劳)。在岗值班员额外处理1.5*待归档/(待归档+1)。低语增长率=0.22*待归档+0.25*整理人数+0.4*签章人数；衰减率=(0.4+0.7*安抚人数)*低语。每个行动者疲劳每分钟增加0.4，休息时按0.8*本人疲劳恢复。',
  numerical:'工作量、低语、疲劳是合成连续指标，不代表真实人的科学定律。Rena Euler dt=0.1min，通信步长1min。签章/提交按整分钟累积一个完成量；前提在区间开始校验，公开报警阈值只在通信点影响下一行动。',
  noDynamics:'保留相同角色、权限、耗时、签章/交付条件；去掉自动回流、低语和疲劳的演化及其对处理率的反馈。直接整理按3*待归档/(待归档+1)每人每分钟下降，在岗值班员的直接工作保留。',
  goals:['七分钟内交付名单','在达成首要目标时尽量降低两人的疲劳和低语'],
  limits:['通用操作和方程由案例作者提供，模型生成组合，不生成新机制','业务角色前提在消费方驱动校验；Rena验证数值模型、执行、CAS及绑定投影','没有把消费方校验宣称为不可绕过的公共服务器权限门','角色观察为本例明确公开仪表，未验证隐藏状态认知隔离'],
};
function controlsFor(assignment){return Object.fromEntries(actors.flatMap(actor=>tasks.map(task=>[actor+'_'+task,qty(assignment[actor]===task?1:0)])));}
const combinations=actors.length===2?tasks.flatMap(lin=>tasks.map(qiao=>({lin,qiao}))):[];
const candidateId=a=>'allocation-'+a.lin+'-'+a.qiao;
function makeModel(scenario,dynamics){
  const parameters={minute:{unit:'min',fixed_value:1,control_domain:null},feedback:{unit:'1',fixed_value:dynamics?1:0,control_domain:null}};
  for(const name of Object.keys(controlsFor({lin:'rest',qiao:'rest'})))parameters[name]={unit:'1',fixed_value:null,control_domain:[0,1]};
  const flows={};
  const flow=(name,equation,source,target)=>flows[name]={unit:'1/min',equation,source,target};
  flow('arrival','feedback*(0.8+0.2*alarm)/minute',null,'backlog');
  flow('processing','(3*lin_process/(1+feedback*0.3*fatigue_lin)+3*qiao_process/(1+feedback*0.3*fatigue_qiao)+1.5*clerk)*backlog/(backlog+1)/(1+feedback*0.2*alarm)/minute','backlog',null);
  flow('agitation','feedback*(0.22*backlog+0.25*(lin_process+qiao_process)+0.4*(lin_certify+qiao_certify))/minute',null,'alarm');
  flow('calming','feedback*(0.4+0.7*(lin_quiet+qiao_quiet))*alarm/minute','alarm',null);
  for(const actor of actors){
    flow('tire_'+actor,`feedback*0.4*(1-${actor}_rest)/minute`,null,'fatigue_'+actor);
    flow('recover_'+actor,`feedback*0.8*${actor}_rest*fatigue_${actor}/minute`,'fatigue_'+actor,null);
  }
  flow('sign','(lin_certify+qiao_certify)/minute',null,'sealed');
  flow('submit','(lin_deliver+qiao_deliver)/minute',null,'delivered');
  return {contract:'rena-causal-profile-model/1',schema:'rena-causal/numerical-model/2',profile,version:'1',visible:Object.keys(initial),
    candidates:combinations.map(a=>({id:candidateId(a),input:{mode:'set',controls:controlsFor(a)}})),
    payload:{schema:'rena-causal/numerical-model/2',profile,expression_language:'rena-sd-arithmetic-rust/1',model_id:'archive-feedback',version:'1',clock:{origin:0,communication_dt:1,integration_dt:0.1,unit:'min'},
      stocks:Object.fromEntries(Object.entries(initialFor(scenario)).map(([k,v])=>[k,{initial:qty(v),minimum:0,maximum:1000}])),parameters,initial_controls:controlsFor({lin:'rest',qiao:'rest'}),auxiliaries:{},flows,
      thresholds:{alarm_high:{stock:'alarm',direction:'up_inclusive',threshold:qty(3),rearm:'on_return_to_safe_side',initial_trigger:'crossing_only',effect:{kind:'notify_only'}}}}};
}
function validate(proposal,state,scenario,tick){
  const problems=[];
  if(!proposal||!Array.isArray(proposal.actions)||proposal.actions.length!==2)return ['EXACTLY_ONE_ACTION_PER_ACTOR_REQUIRED'];
  const assignments={};
  for(const action of proposal.actions){
    if(!actors.includes(action.actor)||Object.hasOwn(assignments,action.actor)){problems.push('ACTOR_BINDING');continue;}
    assignments[action.actor]=action.verb;
    if(!tasks.includes(action.verb)||action.target!==targets[action.verb])problems.push('UNSUPPORTED_MECHANISM_OR_TARGET');
    if(action.verb==='certify'){
      if(state.sealed>0.5)problems.push('ALREADY_CERTIFIED');
      if(!(state.clerk===1||(state.lin_clue===1&&action.actor==='lin')))problems.push('NO_CERTIFICATION_AUTHORITY_OR_OBSERVATION');
    }
    if(action.verb==='deliver'){
      if(state.sealed<1-1e-9)problems.push('UNSIGNED_AT_INTERVAL_START');
      if(state.backlog>3+1e-9)problems.push('REGISTRATION_BACKLOG');
      if(state.alarm>3+1e-9)problems.push('REGISTRATION_ALARM');
    }
  }
  for(const verb of ['certify','deliver'])if(proposal.actions.filter(a=>a.verb===verb).length>1)problems.push('EXCLUSIVE_RESOURCE_CONFLICT');
  if(tick>=deadline)problems.push('DEADLINE');
  return [...new Set(problems)];
}
const toState=cp=>Object.fromEntries(Object.entries(cp.stocks).map(([k,v])=>[k,v.value]));
const wire=[],runs=[],modelCalls=[];
await save('protocol.json',rules);
await save('source-identity.json',{script:sha(await readFile(new URL(import.meta.url))),server:sha(await readFile(binary)),protocol:hash(rules)});
let modelSerial=0;
async function llm(input,direct=false){
  const id=++modelSerial;
  const system='你是《零点档案室》的角色行动提案者。只用给定事实和通用操作签名，自行决定行动组合与顺序。不要虚构道具、权限、角色所知或执行成功。自然语言中的额外意图不能替代结构化操作；做不到可明确stop。只返回JSON，不要Markdown。'+(direct?'一次续写完整七分钟以内的剧情，禁止索要执行反馈。返回 {"turns":[{"actions":[{"actor":"lin","verb":"操作","target":"目标"},{"actor":"qiao","verb":"操作","target":"目标"}],"reason":"理由","story":"这一步剧情与预测后果"}],"ending":"预计结局"}。':'只提议下一分钟。返回 {"actions":[{"actor":"lin","verb":"操作","target":"目标"},{"actor":"qiao","verb":"操作","target":"目标"}],"reason":"理由","story":"只描述行动意图，不宣布尚未发生的结果"}；或 {"stop":"原因或缺失机制"}。');
  const exactSchema=' 字段verb必须填写英文枚举rest、process、quiet、certify、deliver之一；target必须与actionSignatures一致。示例中的“操作”和“目标”仅为占位说明，不能原样返回。不得把未提交的提案当已完成。完成状态以completion中的布尔值为准。若提出这些签名无法表达的新行动，用stop说明所需新机制，不强行改名。';
  const request={model:'deepseek-v4.1-flash',stream:false,temperature:0,max_tokens:direct?10000:2500,thinking:{type:'disabled'},messages:[{role:'system',content:system+exactSchema},{role:'user',content:JSON.stringify(input)}]};
  await save(`llm-${id}-request.json`,request);
  const res=await fetch('https://st8tp3ajl0df3n8b8l8qu.apigateway-cn-beijing.volceapi.com/v1/chat/completions',{method:'POST',headers:{authorization:'Bearer '+process.env.RENA_LLM_AUTH_TOKEN,'content-type':'application/json'},body:JSON.stringify(request),redirect:'error',signal:AbortSignal.timeout(120000)});
  const raw=await res.text(); await writeFile(path.join(evidence,`llm-${id}-response.json`),raw,{flag:'wx',mode:0o600});
  const response=JSON.parse(raw); modelCalls.push({id,status:res.status,model:response.model,usage:response.usage,responseSha256:sha(raw)});
  assert(res.ok,'MODEL_HTTP_'+res.status);
  const text=response.choices?.[0]?.message?.content??'';
  assert(response.choices?.[0]?.finish_reason!=='length','MODEL_TRUNCATED');
  const result=JSON.parse(text.replace(/^```(?:json)?\s*/,'').replace(/\s*```$/,''));
  return {id,result,responseSha256:sha(raw)};
}
async function run(scenario,arm,plan=null){
  const dynamics=arm!=='no-dynamics';
  const folder=path.join(evidence,scenario.id+'-'+arm);await mkdir(folder);
  const model=makeModel(scenario,dynamics);const token=randomBytes(32).toString('hex');
  const rdf=Object.entries(initialFor(scenario)).map(([key,value])=>`<${iri(entities[key])}> <${iri(key)}> "${value}.0"^^<http://www.w3.org/2001/XMLSchema#double> <${graph}> .\n`).join('')+
    actors.map(actor=>`<${iri(actor)}> <${iri('name')}> "${rules.actors[actor]}" <${graph}> .\n`).join('');
  await writeFile(path.join(folder,'source.nq'),rdf);
  await writeFile(path.join(folder,'model.json'),JSON.stringify(model,null,2));
  const config={bind:'127.0.0.1:0',control_root:path.join(folder,'control'),credentials:[{token_digest:hash(token),scope:{tenant:1,principal:'archive-research',authorization_epoch:1},role:'host',instances:[instance]}],sources:[{source_ref:iri('source'),tenant:1,artifact_path:path.join(folder,'source.nq'),artifact_sha256:sha(rdf),access:[{credential_digest:hash(token),named_graphs:[graph]}]}]};
  // Private credential config: never copied into the shareable report.
  await writeFile(path.join(folder,'server.json'),JSON.stringify(config),{mode:0o600});
  const child=spawn(binary,[path.join(folder,'server.json')],{stdio:['ignore','pipe','pipe']});
  const close=once(child,'close');const logs=[];child.stderr.on('data',x=>logs.push(x));
  const trace={scenario,arm,dynamics,modelSha256:hash(model),turns:[],admissionLocation:'consumer-driver',numericalExecution:'Rena native-volume',status:'running'};runs.push(trace);
  try{
    const lines=createInterface({input:child.stdout});
    const [line]=await Promise.race([once(lines,'line',{signal:AbortSignal.timeout(60000)}),close.then(()=>{throw Error('SERVER_EXIT');})]);
    const base=new URL(JSON.parse(line).listening);assert.equal(base.hostname,'127.0.0.1');assert.notEqual(base.port,'3030');
    const call=async(p,body)=>{
      const response=await fetch(base.origin+p,{method:body===undefined?'GET':'POST',headers:{authorization:'Bearer '+token,'content-type':'application/json'},body:body===undefined?undefined:JSON.stringify(body),signal:AbortSignal.timeout(60000)});
      const reply=await response.json();wire.push({scenario:scenario.id,arm,route:p,request:body,status:response.status,reply});assert(response.ok&&reply.ok,JSON.stringify(reply));return reply.result;
    };
    const solvers=await call('/v2/solvers');const solver=solvers.find(s=>s.reference.id==='native-volume-external-input');assert(solver);
    const preview=await call('/v1/scopes/preview',await profileScopeQuery({sourceRef:iri('source'),graph,profile,query:`SELECT ?entity WHERE { GRAPH <${graph}> { ?entity ?p ?v } }`}));
    await call(`/v1/scopes/${preview.capture_id}/confirm`,{reviewed_digest:preview.draft.draft_digest});
    trace.install=await call(`/v2/scopes/${preview.capture_id}/install`,{instance_id:instance,solver_ref:solver.reference,package:{contract:'rena-rdf-profile-binding/1',schema_revision:'archive-feedback/1',binding_revision:'archive-feedback/1',mechanism_revision:'archive-feedback/1',template:model,slots:Object.keys(initial).map(key=>({target_pointer:`/stocks/${key}/initial/value`,path:{subject:{kind:'iri',iri:iri(entities[key])},steps:[{graph,predicate:iri(key)}]},codec:{kind:'typed_double',datatype:'http://www.w3.org/2001/XMLSchema#double',target_unit_pointer:`/stocks/${key}/initial/unit`,unit:{source_unit:'1',target_unit:'1',source_dimension:'dimensionless',target_dimension:'dimensionless',scale:'ratio',numerator:1,denominator:1,source_unit_path:null}}}))}});
    let current=await call(route);trace.initial=toState(current.checkpoint);assert.deepEqual(trace.initial,initialFor(scenario));
    if(mode==='preflight'){trace.offer=await call(route+'/offers',{});trace.status='installed';return trace;}
    for(let tick=0;tick<deadline;tick++){
      const offer=await call(route+'/offers',{});assert.equal(offer.head,current.head);
      const state=toState(current.checkpoint);
      for(const [key,value] of Object.entries(state))assert.equal(offer.input.typed_observation[key].value,value,'OFFER_STATE_MISMATCH');
      const publicState=Object.fromEntries(Object.keys(state).map(key=>[key,offer.input.typed_observation[key].value]));
      const input={rules,scenario:{id:scenario.id,clerk:publicState.clerk===1,clue:publicState.lin_clue===1},ablation:!dynamics,current:{tick,values:publicState,labels,completion:{certified:publicState.sealed>=1-1e-9,delivered:publicState.delivered>=1-1e-9}},history:trace.turns.map(t=>({proposal:t.proposal,after:t.after,issues:t.issues,committed:t.committed})),instruction:!dynamics?rules.noDynamics:'适用完整反馈规律。'};
      let generated=plan?{id:null,result:plan[tick]}:await llm(input);
      let proposal=generated.result;
      if(!proposal||proposal.stop){trace.status='stopped';trace.stop=proposal?.stop??'PLAN_ENDED';break;}
      let issues=validate(proposal,state,scenario,tick);
      // One bounded repair, retaining the rejected proposal and exact diagnostics.
      if(issues.length&&!plan){
        trace.turns.push({tick,proposal,modelCall:generated.id,issues,committed:false});
        generated=await llm({...input,rejected:{proposal,issues},instruction:'根据这些明确缺口修正一次；无法修正就stop，不要虚构。'});proposal=generated.result;
        if(proposal.stop){trace.status='stopped';trace.stop=proposal.stop;break;}
        issues=validate(proposal,state,scenario,tick);
      }
      const turn={tick,proposal,modelCall:generated.id,responseSha256:generated.responseSha256,issues,committed:false};trace.turns.push(turn);
      if(issues.length){trace.status='invalid-proposal';break;}
      const assignment=Object.fromEntries(proposal.actions.map(a=>[a.actor,a.verb]));
      const operation='proposal-'+hash({scenario:scenario.id,arm,tick,proposal});
      const draft=await call(route+'/drafts',{operation_id:operation,offer,candidate:candidateId(assignment),budget:{max_wall_ms:10000,max_microsteps:1000},expires_at_unix_ms:Date.now()+60000});
      assert.equal((await call(route)).head,current.head);
      const receipt=await call(route+'/operations/'+operation+'/commit',{expected_draft_digest:draft.draft_digest});
      assert.deepEqual(await call(route+'/receipts/'+operation),receipt);assert.equal(receipt.parent,current.head);
      current=await call(route);assert.equal(current.head,receipt.head);
      const sparql=await call(route+'/simulation/sparql',{query:'SELECT ?entity ?predicate ?value WHERE { GRAPH <urn:rena:simulation:current> { ?entity ?predicate ?value } }'});
      const after=toState(current.checkpoint);
      for(const [key,value] of Object.entries(after)){
        const row=sparql.results.bindings.find(r=>r.entity.value===iri(entities[key])&&r.predicate.value===iri(key));assert(row,'MISSING_RDF_'+key);assert(Math.abs(Number(row.value.value)-value)<1e-9,'RDF_MISMATCH');
      }
      Object.assign(turn,{committed:true,receipt,receiptSha256:hash(receipt),after,sparql,proposalSha256:hash(proposal)});
      console.log(JSON.stringify({scenario:scenario.id,arm,tick:receipt.tick,actions:assignment,after}));
      if(after.delivered>=1-1e-9){trace.status='delivered';break;}
      if(tick===deadline-1)trace.status='deadline';
    }
    trace.final=toState(current.checkpoint);trace.head=current.head;
    assert.equal(sha(await readFile(path.join(folder,'source.nq'))),sha(rdf));
  }catch(error){trace.status='error';trace.error=String(error);console.error(scenario.id,arm,String(error));}
  finally{child.kill('SIGTERM');await Promise.race([close,new Promise(r=>setTimeout(r,5000))]);await writeFile(path.join(folder,'stderr.log'),Buffer.concat(logs));await save(scenario.id+'-'+arm+'-trace.json',trace);}
  return trace;
}
try{
  if(mode==='diagnostic-replay'){
    const diagnostic=JSON.parse(await readFile(process.argv[5],'utf8'));
    assert.equal(diagnostic.origin,'independent-posthoc-search-not-LLM');
    const selected=scenarios.find(s=>s.id===diagnostic.scenario);assert(selected);
    await run(selected,'diagnostic-replay',diagnostic.plan);
  }
  else if(mode==='preflight')await run(scenarios[0],'feedback');
  else for(const scenario of scenarios){
    const full=await run(scenario,'feedback');
    const ablated=await run(scenario,'no-dynamics');
    if(ablated.turns.some(t=>t.committed))await run(scenario,'ablation-replay',ablated.turns.filter(t=>t.committed).map(t=>t.proposal));
    try{
      const direct=await llm({rules,scenario,initial:initialFor(scenario),labels,instruction:'直接续写完整剧情和动作轨迹；没有中间运行反馈。'},true);
      await save(scenario.id+'-direct-story.json',direct);
      assert(Array.isArray(direct.result.turns)&&direct.result.turns.length<=deadline,'DIRECT_PLAN_FORMAT');
      await run(scenario,'direct-replay',direct.result.turns);
    }catch(error){runs.push({scenario,arm:'direct',status:'error',error:String(error)});}
  }
}finally{
  await save('traces.json',runs);await save('http.json',wire);await save('model-calls.json',modelCalls);
  console.log('FINAL='+JSON.stringify(runs.map(r=>({scenario:r.scenario.id,arm:r.arm,status:r.status,final:r.final,error:r.error,stop:r.stop}))));
}
