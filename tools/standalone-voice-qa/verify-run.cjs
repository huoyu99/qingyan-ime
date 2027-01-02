"use strict";
// Independent QA oracle for the standalone voice spike. It does NOT drive the microphone,
// read global keys, or claim that synthetic/self-test events are real Windows evidence.
// Input: one JSON document with candidate SHA, fixed model SHA256, evidence source,
// and phase evidence exported by the independent acceptance harness. No dictated text.
function verifyRun(run) {
  const errors = [];
  const fail = m => errors.push(m);
  const hex = (s,n) => typeof s === "string" && new RegExp("^[0-9a-f]{"+n+"}$","i").test(s);
  if (!run || !hex(run.candidateSha,40) || !hex(run.modelSha256,64)) fail("candidate/model identities missing");
  if (!run || run.evidenceSource !== "real-windows-physical-device") fail("real Windows physical evidence missing");
  const trials = run && Array.isArray(run.trials) ? run.trials : [];
  const trialIds = new Set(), positive = [], blocked = new Set();
  const hosts = ["notepad","edge","electron"];
  const modes = ["keyboard","mouse"];
  let cancelled = 0;
  for (const trial of trials) {
    const id = trial && trial.id;
    const bad = m => fail(String(id)+": "+m);
    if (!id || trialIds.has(id)) bad("missing/duplicate trial identity");
    trialIds.add(id);
    if (!hosts.includes(trial.host) || !modes.includes(trial.trigger)) bad("host/trigger not identified");
    if (!Number.isSafeInteger(trial.generation) || trial.generation <= 0) bad("missing generation");
    const events = Array.isArray(trial.events) ? trial.events : [];
    const types = new Set(["press","gate_rejected","recorder_started","sample_observed","release","focus_lost","cancelled","recorder_stopped","final","commit","error","ready"]);
    let last = -1;
    for (const e of events) {
      if (!types.has(e.type) || !Number.isFinite(e.ms) || e.ms < 0 || e.ms < last || e.generation !== trial.generation)
        bad("event type/time/generation mismatch");
      last = e.ms;
    }
    const of = type => events.filter(e => e.type === type);
    const one = type => {
      const found=of(type);
      if(found.length!==1) { bad("expected 1 "+type+", got "+found.length); return null; }
      return found[0];
    };
    const ordered = (...es) => {
      if (es.every(Boolean) && es.some((e,i)=>i>0 && events.indexOf(e)<=events.indexOf(es[i-1])))
        bad("out-of-order phase");
    };
    const absent = (...ts) => { for (const t of ts) if(of(t).length) bad("must not have "+t); };
    const press = one("press");
    if (trial.kind==="ordinary") {
      const start=one("recorder_started"), sample=one("sample_observed"), release=one("release"),
            stop=one("recorder_stopped"), final=one("final"), commit=one("commit"), ready=one("ready");
      ordered(press,start,sample,release,stop,final,commit,ready);
      absent("gate_rejected","cancelled","focus_lost","error");
      if (stop && stop.deviceReleased!==true) bad("physical capture release not proven");
      if (sample && !(Number.isInteger(sample.sampleCount)&&sample.sampleCount>0)) bad("real captured samples not proven");
      if(commit && (!trial.target || commit.target!==trial.target || commit.expectedMatch!==true)) bad("exact intended target/result not proven");
      positive.push(trial);
    } else if(trial.kind==="blocked") {
      const reject=one("gate_rejected");
      ordered(press,reject);
      absent("recorder_started","sample_observed","final","commit");
      if(!["password","inprivate","guest","unknown"].includes(trial.field)) bad("blocked field not identified");
      else blocked.add(trial.field+"|"+trial.trigger);
    } else if(trial.kind==="focus-cancel") {
      const start=one("recorder_started"), loss=one("focus_lost"), cancel=one("cancelled"), stop=one("recorder_stopped"), ready=one("ready");
      ordered(press,start,loss,cancel,stop,ready);
      absent("commit");
      if(stop && stop.deviceReleased!==true) bad("physical capture release not proven");
      if(trial.target===loss?.target || !loss?.target) bad("focus change not proven");
      cancelled++;
    } else bad("unrecognized trial kind");
  }
  if (positive.length < 20) fail("fewer than 20 ordinary successful trials");
  for(const host of hosts) for(const trigger of modes)
    if(!positive.some(t=>t.host===host&&t.trigger===trigger)) fail("missing ordinary "+host+" "+trigger);
  for(const field of ["password","inprivate","guest","unknown"]) for(const trigger of modes)
    if(!blocked.has(field+"|"+trigger)) fail("missing negative "+field+" "+trigger);
  if(cancelled<2) fail("missing focus-cancellation trials");
  // Trial order is the test controller's chronology, not a set of unordered log snippets.
  const aba = positive.some((t,i,a)=>i>=2 && a[i-2].host===t.host && a[i-1].host!==t.host
    && a[i-2].trigger===t.trigger && a[i-1].trigger===t.trigger
    && t.sequence==="aba-return" && t.sequenceId && a[i-2].sequenceId===t.sequenceId && a[i-1].sequenceId===t.sequenceId);
  if(!aba) fail("missing same-sequence A/B/A return");
  const repeat=positive.some((t,i,a)=>i>0 && t.sequence==="rapid-retrigger" && t.sequenceId &&
    a[i-1].sequenceId===t.sequenceId && a[i-1].target===t.target && a[i-1].host===t.host &&
    a[i-1].trigger===t.trigger && Number.isFinite(t.gapAfterReadyMs) && t.gapAfterReadyMs>=0 && t.gapAfterReadyMs<=250);
  if(!repeat) fail("missing rapid repeat after ready");
  return {pass:errors.length===0, ordinary:positive.length, blocked:blocked.size, focusCancelled:cancelled, errors};
}
if(typeof module!=="undefined") module.exports={verifyRun};
if(typeof require!=="undefined" && require.main===module) {
  const fs=require("node:fs");
  try {
    const result=verifyRun(JSON.parse(fs.readFileSync(process.argv[2],"utf8")));
    console.log(JSON.stringify(result,null,2));
    process.exitCode=result.pass?0:1;
  } catch(e) { console.error("Invalid run input:", e.message); process.exitCode=2; }
}
