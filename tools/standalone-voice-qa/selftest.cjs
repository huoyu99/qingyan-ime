"use strict";
const assert=require("node:assert/strict");
const {verifyRun}=require("./verify-run.cjs");
// Synthetic structural cases only; no real product or physical device evidence.
let i=0,nextMs=1000;const trials=[],clockId="fixture-clock",sha="a".repeat(40);
function ev(g,clock,items){return items.map(([type,ms,more])=>({type,ms,generation:g,clockId:clock,...(more||{})}))}
function ord(host,trigger,extra={},times={}){
 const g=++i,windowId=extra.windowId||host+"-win",target=extra.target||host+"-editor";
 const base=times.press??nextMs;
 const t={focus:base-1,press:base,start:base+10,sample:base+20,release:base+30,stop:base+40,final:base+50,commit:base+60,ready:base+70,...times};
 nextMs=Math.max(nextMs,t.ready+100);
 return {id:String(g),generation:g,host,trigger,target,windowId,kind:"ordinary",...extra,events:ev(g,clockId,[
 ["focus_verified",t.focus,{windowId,target}],["press",t.press,{stimulus:"physical"}],["recorder_started",t.start],
 ["sample_observed",t.sample,{sampleCount:160}],["release",t.release,{stimulus:"physical"}],
 ["recorder_stopped",t.stop,{deviceReleased:true}],["final",t.final],["commit",t.commit,{target,windowId,expectedMatch:true,otherFieldsUnchanged:true}],["ready",t.ready]])};
}
const tm=(trial,type)=>trial.events.find(e=>e.type===type).ms;
trials.push(ord("electron","keyboard",{sequenceId:"cross"}),ord("notepad","keyboard",{sequenceId:"cross"}),ord("electron","keyboard",{sequenceId:"cross",sequence:"aba-cross-return"}));
trials.push(ord("edge","keyboard",{sequenceId:"field",target:"edge-field-a"}),ord("edge","keyboard",{sequenceId:"field",target:"edge-field-b"}),ord("edge","keyboard",{sequenceId:"field",sequence:"aba-field-return",target:"edge-field-a"}));
const readyA=ord("edge","keyboard",{sequenceId:"ready"});trials.push(readyA);
trials.push(ord("edge","keyboard",{sequenceId:"ready",sequence:"rapid-retrigger"},{press:tm(readyA,"ready")+90}));
const heldA=ord("notepad","keyboard",{sequenceId:"held"});trials.push(heldA);
const ready=tm(heldA,"ready");
trials.push(ord("notepad","keyboard",{sequenceId:"held",sequence:"finishing-retrigger-held"},{press:tm(heldA,"release")+5,start:ready+2,sample:ready+10,release:ready+20,stop:ready+30,final:ready+40,commit:ready+50,ready:ready+60}));
const droppedA=ord("edge","mouse",{sequenceId:"released"});trials.push(droppedA);const gd=++i,da=tm(droppedA,"release"),dr=tm(droppedA,"ready");
trials.push({id:String(gd),generation:gd,host:"edge",trigger:"mouse",target:droppedA.target,windowId:droppedA.windowId,kind:"queued-released",sequenceId:"released",sequence:"finishing-retrigger-released",events:ev(gd,clockId,[["focus_verified",da,{target:droppedA.target,windowId:droppedA.windowId}],["press",da+1,{stimulus:"physical"}],["release",da+2,{stimulus:"physical"}],["queue_dropped",da+3],["ready",dr+1]])});
for(let j=0;j<9;j++)trials.push(ord(["notepad","edge","electron"][j%3],j%2?"mouse":"keyboard"));
for(const field of ["password","inprivate","guest","unknown"])for(const trigger of ["keyboard","mouse"]){
 const g=++i,t=nextMs;nextMs+=100; const target="fixture-"+field,windowId="edge-negative";
 trials.push({id:String(g),generation:g,host:"edge",trigger,kind:"blocked",field,target,windowId,events:ev(g,clockId,[["focus_verified",t,{target,windowId}],["press",t+1,{stimulus:"physical"}],["gate_rejected",t+2],["release",t+3,{stimulus:"physical"}]])});
}
for(let j=0;j<2;j++){const g=++i,t=nextMs;nextMs+=100;trials.push({id:String(g),generation:g,host:"edge",trigger:j?"keyboard":"mouse",kind:"focus-cancel",target:"edge-editor",windowId:"edge-win",events:ev(g,clockId,[["focus_verified",t,{target:"edge-editor",windowId:"edge-win"}],["press",t+1,{stimulus:"physical"}],["recorder_started",t+2],["focus_lost",t+3,{target:"other-field",windowId:"edge-win"}],["cancelled",t+4],["recorder_stopped",t+5,{deviceReleased:true}],["ready",t+6]])})}
const ctl="adapter-clock",oldG=100,newG=101;
const controlledLateOutcome={stimulus:"controlled-adapter",candidateSha:sha,clockId:ctl,oldGeneration:oldG,newGeneration:newG,oldTarget:"fixture-a",newTarget:"fixture-b",oldCommitCount:0,events:[
 {type:"old_started",generation:oldG,ms:1},{type:"old_cancelled",generation:oldG,ms:2},{type:"new_started",generation:newG,ms:3},{type:"old_final_arrived",generation:oldG,ms:4},{type:"old_final_dropped",generation:oldG,ms:5},{type:"new_final_arrived",generation:newG,ms:6},{type:"new_commit",generation:newG,ms:7,target:"fixture-b",expectedMatch:true,otherFieldsUnchanged:true},{type:"new_ready",generation:newG,ms:8}].map(e=>({...e,clockId:ctl}))};
// Claimed physical source here solely exercises structural success; never real evidence.
const good={candidateSha:sha,modelSha256:"b".repeat(64),clockId,evidenceSource:"real-windows-physical-device",trials,controlledLateOutcome};
const find=(x,key)=>x.trials.find(t=>t.sequence===key);
const e=(t,k)=>t.events.find(q=>q.type===k);
const rename=(t,target)=>{t.target=target;e(t,"focus_verified").target=target;e(t,"commit").target=target};
const cases=[
 ["valid structural evidence shape",x=>{},true],
 ["synthetic source",x=>x.evidenceSource="synthetic",false],
 ["unsupported injected positive",x=>e(x.trials[0],"press").stimulus="injected",false],
 ["injected negative is not privacy proof",x=>e(x.trials.find(t=>t.kind==="blocked"),"press").stimulus="injected",false],
 ["unreleased recorder",x=>e(x.trials[0],"recorder_stopped").deviceReleased=false,false],
 ["wrong target",x=>e(x.trials[0],"commit").target="password",false],
 ["unverified other fields",x=>e(x.trials[0],"commit").otherFieldsUnchanged=false,false],
 ["stale generation",x=>x.trials[0].events[6].generation=999,false],
 ["different clock",x=>e(find(x,"rapid-retrigger"),"press").clockId="different",false],
 ["cross A/B/A different returned editor",x=>rename(find(x,"aba-cross-return"),"electron-second-editor"),false],
 ["same window A/B/A different returned editor",x=>rename(find(x,"aba-field-return"),"edge-field-d"),false],
 ["same window A/B/A different window",x=>{const t=find(x,"aba-field-return");t.windowId="other-edge-window";e(t,"focus_verified").windowId=t.windowId;e(t,"commit").windowId=t.windowId},false],
 ["ready repeat gap fabricated",x=>{const t=find(x,"rapid-retrigger");for(const ev of t.events)ev.ms+=1000;t.gapAfterReadyMs=90},false],
 ["during-finish press only after ready",x=>{const t=find(x,"finishing-retrigger-held");for(const ev of t.events)ev.ms+=1000},false],
 ["during-finish overlap capture",x=>{const t=find(x,"finishing-retrigger-held");e(t,"recorder_started").ms=e(t,"press").ms+1},false],
 ["released queued request records",x=>{const t=find(x,"finishing-retrigger-released");t.events.push({type:"recorder_started",ms:999999,generation:t.generation,clockId})},false],
 ["blocked recording",x=>{const t=x.trials.find(t=>t.kind==="blocked");t.events.push({type:"recorder_started",ms:999999,generation:t.generation,clockId})},false],
 ["missing late final stimulus",x=>x.controlledLateOutcome.events.splice(3,1),false],
 ["late old result commits",x=>x.controlledLateOutcome.oldCommitCount=1,false],
 ["new result lost after late final",x=>x.controlledLateOutcome.events.splice(6,1),false],
 ["controlled adapter mislabeled physical",x=>x.controlledLateOutcome.stimulus="physical",false],
 ["wrong candidate controlled test",x=>x.controlledLateOutcome.candidateSha="d".repeat(40),false],
 ["fewer trials",x=>x.trials.splice(14,1),false],
 ["cancelled late commit",x=>{const t=x.trials.at(-1);t.events.push({type:"commit",ms:999999,generation:t.generation,clockId})},false]
];
for(const [name,mutate,expected] of cases){const x=JSON.parse(JSON.stringify(good));mutate(x);const result=verifyRun(x);assert.equal(result.pass,expected,name+": "+result.errors.join("; "));console.log("PASS",name)}
console.log("Verifier self-tests:",cases.length,"passed; no real Windows/voice evidence.");
