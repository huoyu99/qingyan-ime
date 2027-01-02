"use strict";
const assert=require("node:assert/strict");
const {verifyRun}=require("./verify-run.cjs");
// Only artificial samples. These tests exercise the verifier, not product/hardware.
let i=0, trials=[];
const ev=(g,types)=>types.map((e,j)=>({type:typeof e==="string"?e:e.type,ms:j*10,generation:g,...(typeof e==="object"?e:{})}));
function ord(host,trigger,extra={}){let id=++i;return {id:String(id),generation:id,host,trigger,target:host+"-editor",kind:"ordinary",...extra,events:ev(id,["press","recorder_started",{type:"sample_observed",sampleCount:160},"release",{type:"recorder_stopped",deviceReleased:true},"final",{type:"commit",target:host+"-editor",expectedMatch:true},"ready"])}}
trials.push(ord("edge","keyboard",{sequenceId:"aba"}),ord("notepad","keyboard",{sequenceId:"aba"}),ord("edge","keyboard",{sequenceId:"aba",sequence:"aba-return"}),ord("edge","keyboard",{sequenceId:"repeat"}),ord("edge","keyboard",{sequenceId:"repeat",sequence:"rapid-retrigger",gapAfterReadyMs:90}));
for(let j=0;j<15;j++) trials.push(ord(["notepad","edge","electron"][j%3],j%2?"mouse":"keyboard"));
for(const field of ["password","inprivate","guest","unknown"])for(const trigger of ["keyboard","mouse"]){let g=++i;trials.push({id:String(g),generation:g,host:"edge",trigger,kind:"blocked",field,events:ev(g,["press","gate_rejected"])})}
for(let j=0;j<2;j++){let g=++i;trials.push({id:String(g),generation:g,host:"edge",trigger:j?"keyboard":"mouse",kind:"focus-cancel",target:"edge-editor",events:ev(g,["press","recorder_started",{type:"focus_lost",target:"other-field"},"cancelled",{type:"recorder_stopped",deviceReleased:true},"ready"])})}
// A sample that declares real source is used solely to check the structural success branch.
// Never submit this as real evidence. Verifier does not authenticate evidence provenance.
const good={candidateSha:"a".repeat(40),modelSha256:"b".repeat(64),evidenceSource:"real-windows-physical-device",trials};
const cases=[["valid structure",x=>{},true],["synthetic source",x=>x.evidenceSource="synthetic",false],["recorder release missing",x=>x.trials[0].events.find(e=>e.type==="recorder_stopped").deviceReleased=false,false],["wrong target",x=>x.trials[0].events.find(e=>e.type==="commit").target="password",false],["stale generation",x=>x.trials[0].events[6].generation=999,false],["blocked recording",x=>x.trials[20].events.push({type:"recorder_started",ms:999,generation:x.trials[20].generation}),false],["missing A/B/A",x=>x.trials[2].sequence="ordinary",false],["missing rapid repeat",x=>x.trials[4].gapAfterReadyMs=1000,false],["fewer trials",x=>x.trials.splice(7,1),false],["cancelled late commit",x=>{let t=x.trials.at(-1);t.events.push({type:"commit",ms:999,generation:t.generation})},false]];
for(const [name,mutate,expected] of cases){const x=JSON.parse(JSON.stringify(good));mutate(x);assert.equal(verifyRun(x).pass,expected,name);console.log("PASS",name)}
console.log("Verifier self-tests:",cases.length,"passed; no real Windows/voice evidence.");
