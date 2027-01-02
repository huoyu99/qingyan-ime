"use strict";
// Independent structural QA oracle. No mic, global keys or input text; evidence
// authenticity must be established by an independent tester, not these fields.
function verifyRun(run) {
  const errors=[], fail=m=>errors.push(m);
  const nonempty=s=>typeof s==="string" && s.trim().length>0;
  const hex=(s,n)=>typeof s==="string"&&new RegExp("^[0-9a-f]{"+n+"}$","i").test(s);
  if(!run||!hex(run.candidateSha,40)||!hex(run.modelSha256,64)) fail("candidate/model identities missing");
  if(!run||run.evidenceSource!=="real-windows-physical-device") fail("real Windows physical evidence missing");
  const clock=run?.clockId;
  if(!nonempty(clock)) fail("common monotonic clock missing");
  const trials=Array.isArray(run?.trials)?run.trials:[];
  const ids=new Set(), positive=[], blocked=new Set();
  const hosts=["notepad","edge","electron"], modes=["keyboard","mouse"];
  let cancelled=0;
  const eventOf=(t,type)=>t?.events?.find(e=>e.type===type);
  const time=(t,type)=>eventOf(t,type)?.ms;
  const sameTarget=(a,b)=>a&&b&&a.host===b.host&&a.windowId===b.windowId&&a.target===b.target;
  const sameSequence=(a,b)=>a&&b&&nonempty(b.sequenceId)&&a.sequenceId===b.sequenceId&&a.trigger===b.trigger;
  const physical=(e)=>e&&e.stimulus==="physical";
  function checkEvents(events,g,bad){
    let last=-1;
    const allowed=new Set(["focus_verified","press","gate_rejected","recorder_started","sample_observed","release","focus_lost","cancelled","recorder_stopped","final","commit","error","ready","queue_dropped"]);
    if(!Array.isArray(events)){bad("events missing");return []}
    const valid=[];
    for(const e of events){
      if(!e||!allowed.has(e.type)||e.generation!==g||e.clockId!==clock||!Number.isFinite(e.ms)||e.ms<0||e.ms<last){bad("event type/time/common-clock/generation mismatch");continue}
      last=e.ms;valid.push(e);
    }
    return valid;
  }
  for(const trial of trials){
    if(!trial||typeof trial!=="object"){fail("invalid trial");continue}
    const id=trial.id,bad=m=>fail(String(id)+": "+m);
    if(!nonempty(id)||ids.has(id)) bad("missing/duplicate trial identity");
    ids.add(id);
    if(!hosts.includes(trial.host)||!modes.includes(trial.trigger)) bad("host/trigger not identified");
    if(!Number.isSafeInteger(trial.generation)||trial.generation<=0) bad("missing generation");
    if(!nonempty(trial.windowId)||!nonempty(trial.target)) bad("opaque window/field identity missing");
    const events=checkEvents(trial.events,trial.generation,bad);
    const of=type=>events.filter(e=>e.type===type);
    const one=type=>{const a=of(type);if(a.length!==1){bad("expected 1 "+type+", got "+a.length);return null}return a[0]};
    const ordered=(...es)=>{if(es.every(Boolean)&&es.some((e,i)=>i>0&&events.indexOf(e)<=events.indexOf(es[i-1])))bad("out-of-order phase")};
    const absent=(...ts)=>{for(const t of ts)if(of(t).length)bad("must not have "+t)};
    const focus=one("focus_verified"),press=one("press");
    ordered(focus,press);
    if(focus&&(focus.target!==trial.target||focus.windowId!==trial.windowId))bad("focused field/window mismatch");
    if(!physical(press)) bad("physical trigger observation missing");
    if(trial.kind==="ordinary"){
      const start=one("recorder_started"),sample=one("sample_observed"),release=one("release"),
        stop=one("recorder_stopped"),final=one("final"),commit=one("commit"),ready=one("ready");
      ordered(press,start,sample,release,stop,final,commit,ready);
      if(!physical(release))bad("physical release missing");
      absent("gate_rejected","cancelled","focus_lost","error","queue_dropped");
      if(stop&&stop.deviceReleased!==true)bad("physical capture release not proven");
      if(sample&&!(Number.isInteger(sample.sampleCount)&&sample.sampleCount>0))bad("real captured samples not proven");
      if(commit&&(commit.target!==trial.target||commit.windowId!==trial.windowId||commit.expectedMatch!==true||commit.otherFieldsUnchanged!==true))bad("exact intended target/result or untouched other fields not proven");
      positive.push(trial);
    }else if(trial.kind==="blocked"){
      const reject=one("gate_rejected"),release=one("release");
      ordered(press,reject,release);
      if(!physical(release))bad("physical release missing");
      absent("recorder_started","sample_observed","final","commit");
      if(!["password","inprivate","guest","unknown"].includes(trial.field))bad("blocked field not identified");
      else blocked.add(trial.field+"|"+trial.trigger);
    }else if(trial.kind==="focus-cancel"){
      const start=one("recorder_started"),loss=one("focus_lost"),cancel=one("cancelled"),stop=one("recorder_stopped"),ready=one("ready");
      ordered(press,start,loss,cancel,stop,ready);
      absent("commit");
      if(stop&&stop.deviceReleased!==true)bad("physical capture release not proven");
      if(!loss||!nonempty(loss.target)||!nonempty(loss.windowId)||(trial.target===loss.target&&trial.windowId===loss.windowId))bad("focus change not proven");
      cancelled++;
    }else if(trial.kind==="queued-released"){
      const release=one("release"),drop=one("queue_dropped"),ready=one("ready");
      ordered(press,release,drop,ready);
      if(!physical(release))bad("physical release missing");
      absent("recorder_started","sample_observed","final","commit");
    }else bad("unrecognized trial kind");
  }
  if(positive.length<20)fail("fewer than 20 ordinary successful trials");
  for(const host of hosts)for(const trigger of modes)if(!positive.some(t=>t.host===host&&t.trigger===trigger))fail("missing ordinary "+host+" "+trigger);
  for(const field of ["password","inprivate","guest","unknown"])for(const trigger of modes)if(!blocked.has(field+"|"+trigger))fail("missing negative "+field+" "+trigger);
  if(cancelled<2)fail("missing focus-cancellation trials");
  // A/B/A uses contiguous controller trials, exact opaque identity and one clock.
  const aba=(kind,predicate)=>trials.some((c,i,a)=>{
    if(i<2||c.kind!=="ordinary"||c.sequence!==kind)return false;
    const x=a[i-2],b=a[i-1];
    return x.kind==="ordinary"&&b.kind==="ordinary"&&sameSequence(x,c)&&sameSequence(b,c)
      &&sameTarget(x,c)&&!sameTarget(x,b)&&predicate(x,b,c)
      &&time(x,"ready")<=time(b,"focus_verified")&&time(b,"ready")<=time(c,"focus_verified");
  });
  if(!aba("aba-cross-return",(a,b)=>a.host==="electron"&&b.host==="notepad"))fail("missing exact cross-host Electron/Notepad/Electron A/B/A");
  if(!aba("aba-field-return",(a,b)=>a.host===b.host&&a.windowId===b.windowId&&a.target!==b.target))fail("missing exact same-window field A/B/A");
  // Relative timing derives from one observed monotonic clock, never a claimed gap.
  const pairs=trials.slice(1).map((b,i)=>[trials[i],b]);
  const repeat=pairs.some(([a,b])=>a.kind==="ordinary"&&b.kind==="ordinary"&&b.sequence==="rapid-retrigger"&&sameSequence(a,b)&&sameTarget(a,b)
    &&time(b,"press")>=time(a,"ready")&&time(b,"press")-time(a,"ready")<=250);
  if(!repeat)fail("missing measured rapid repeat after ready");
  const held=pairs.some(([a,b])=>a.kind==="ordinary"&&b.kind==="ordinary"&&b.sequence==="finishing-retrigger-held"&&sameSequence(a,b)&&sameTarget(a,b)
    &&time(a,"release")<time(b,"press")&&time(b,"press")<time(a,"ready")
    &&time(b,"recorder_started")>=time(a,"ready")&&time(b,"recorder_started")>=time(a,"recorder_stopped")
    &&time(b,"release")>time(b,"recorder_started"));
  if(!held)fail("missing actual press during finishing held until next start");
  const dropped=pairs.some(([a,b])=>a.kind==="ordinary"&&b.kind==="queued-released"&&b.sequence==="finishing-retrigger-released"&&sameSequence(a,b)&&sameTarget(a,b)
    &&time(a,"release")<time(b,"press")&&time(b,"release")<time(a,"ready")
    &&time(b,"queue_dropped")>=time(b,"release")&&time(b,"ready")>=time(a,"ready"));
  if(!dropped)fail("missing press released during finishing with no capture");
  // Deterministic late-outcome stimulus is a separate integration-test evidence class.
  // It must not count towards physical capture or privacy evidence.
  const late=run?.controlledLateOutcome;
  if(!late||late.stimulus!=="controlled-adapter"||late.candidateSha!==run?.candidateSha||!nonempty(late.clockId)||!Array.isArray(late.events)){
    fail("missing controlled late-outcome integration evidence");
  }else{
    const g1=late.oldGeneration,g2=late.newGeneration,expected=[
      ["old_started",g1],["old_cancelled",g1],["new_started",g2],
      ["old_final_arrived",g1],["old_final_dropped",g1],
      ["new_final_arrived",g2],["new_commit",g2],["new_ready",g2]];
    let last=-1;
    if(!Number.isSafeInteger(g1)||!Number.isSafeInteger(g2)||g1<=0||g2===g1||g2<=0)fail("late outcome generation identities invalid");
    if(late.events.length!==expected.length)fail("late outcome event count invalid");
    for(let i=0;i<expected.length;i++){
      const e=late.events[i],[type,g]=expected[i];
      if(!e||e.type!==type||e.generation!==g||e.clockId!==late.clockId||!Number.isFinite(e.ms)||e.ms<last||e.ms<0){fail("late outcome phase/order/generation mismatch");break}
      last=e.ms;
    }
    const commit=late.events.find(e=>e.type==="new_commit");
    if(!nonempty(late.oldTarget)||!nonempty(late.newTarget)||late.oldTarget===late.newTarget||!commit||commit.target!==late.newTarget||commit.expectedMatch!==true||commit.otherFieldsUnchanged!==true||late.oldCommitCount!==0)fail("late outcome wrong-target or missing new result evidence");
  }
  return {pass:errors.length===0,ordinary:positive.length,blocked:blocked.size,focusCancelled:cancelled,errors};
}
if(typeof module!=="undefined")module.exports={verifyRun};
if(typeof require!=="undefined"&&require.main===module){
 const fs=require("node:fs");
 try{const result=verifyRun(JSON.parse(fs.readFileSync(process.argv[2],"utf8")));console.log(JSON.stringify(result,null,2));process.exitCode=result.pass?0:1}
 catch(e){console.error("Invalid run input:",e.message);process.exitCode=2}
}
