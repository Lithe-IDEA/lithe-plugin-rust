// Real rust-analyzer -> real backend -> real Cargo. Only generic host services
// are scripted; selectors and launch arguments come from upstream semantics.
import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {mkdirSync,mkdtempSync,readFileSync,writeFileSync} from 'node:fs';
import {rm} from 'node:fs/promises';
import {dirname,join,resolve} from 'node:path';
import {fileURLToPath,pathToFileURL} from 'node:url';
import {performance} from 'node:perf_hooks';
import {Client} from './client.mjs';

const repository=resolve(dirname(fileURLToPath(import.meta.url)),'../..');
const backend=resolve(process.argv[2]??join(repository,'backend/target/debug',process.platform==='win32'?'backend.exe':'backend'));
const stage=join(repository,'.artifacts/run');mkdirSync(stage,{recursive:true});
const root=mkdtempSync(join(stage,'project with spaces 中文 '));
const reference={contextID:'run-test',generation:1};
const context={...reference,authority:{kind:'local'},folders:[{rootID:'root',path:root}]};
const relative='src/main.rs';
const source='fn main() { println!("MAIN_OK"); }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn test_selected() { println!("SELECTED_OK"); }\n\n    #[test]\n    fn test_sibling() { panic!("SIBLING_MUST_NOT_RUN"); }\n}\n';
mkdirSync(join(root,'src'));writeFileSync(join(root,relative),source);writeFileSync(join(root,'Cargo.toml'),'[package]\nname = "run-actions-fixture"\nversion = "0.1.0"\nedition = "2021"\n[workspace]\n');
const uri=pathToFileURL(join(root,relative)).href;
const digest=createHash('sha256').update(readFileSync(backend)).digest('hex');
const launches=[],events=[],results=[];
let snapshot={document:{documentID:'document',version:1,path:relative},text:source},saveFailure=false,operation=0,registered,backendClient;
const registration=new Promise(resolve=>{registered=resolve;});
let semanticError;
const analyzer=new Client(process.env.RUSTUP??'rustup',['run','1.100.0','rust-analyzer'],{cwd:root,windowsHide:true,notifications:(method,params)=>{
 if(['textDocument/publishDiagnostics','$/progress'].includes(method)&&backendClient)backendClient.notify('lithe/host/languageServer/didReceiveNotification',{context:reference,serverID:'rust',generation:1,method,params});
}});
backendClient=new Client(backend,[],{cwd:repository,windowsHide:true,hostRequests:{
 'lithe/host/getCapabilities':()=>({services:{editor:{methods:['lithe/host/editor/registerActions']},run:{methods:['lithe/host/run/start']}}}),
 'lithe/host/workspace/listContexts':()=>({contexts:[context]}),
 'lithe/host/workspace/getContext':()=>context,
 'lithe/host/editor/registerActions':params=>{registered(params);return {subscriptionID:`actions-${++operation}`};},
 'lithe/host/subscriptions/dispose':()=>({}),
 'lithe/host/languageServer/request':async params=>{
  if(semanticError!==undefined)throw Object.assign(Error('Test semantic response'),{rpcError:{code:-32023,message:'Language server error',data:{code:'plugin.host.languageServerError',details:{code:semanticError,message:'Test upstream response'}}}});
  try{return {value:await analyzer.request(params.method,params.params,15000)};}catch(error){if(!error.rpcError)throw error;throw Object.assign(Error('Language server error'),{rpcError:{code:-32023,message:'Language server error',data:{code:'plugin.host.languageServerError',details:error.rpcError}}});}
 },
 'lithe/host/documents/getSnapshot':()=>snapshot,
 'lithe/host/documents/list':()=>({documents:[snapshot.document]}),
 'lithe/host/documents/save':()=>{events.push('save');if(saveFailure)throw Error('test save refused');writeFileSync(join(root,relative),snapshot.text);return {document:snapshot.document};},
 'lithe/host/run/start':params=>{events.push('start');launches.push(params);return {runID:`run-${launches.length}`};},
}});
function invoke(functionID,params){return backendClient.request('lithe/function/invoke',{context:reference,operationID:`run-${++operation}`,functionID,params},20000);}
function click(action,version=snapshot.document.version){return invoke('rust.runAction',{documentID:'document',expectedVersion:version,actionID:action.id,data:action.invoke.params});}
async function check(name,test){const start=performance.now();await test();results.push({name,milliseconds:Math.round(performance.now()-start)});console.log(`PASS ${name}`);}
function execute(plan){assert.deepEqual(plan.process.executable,{kind:'tool',tool:'cargo'});const run=spawnSync(process.env.CARGO??'cargo',plan.process.arguments,{cwd:join(root,plan.process.workingDirectory),env:{...process.env,...plan.process.environment},encoding:'utf8',timeout:60000,maxBuffer:4*1024*1024,windowsHide:true});assert.ifError(run.error);assert.equal(run.status,0,run.stdout+run.stderr);return run.stdout+run.stderr;}
try{
 await analyzer.request('initialize',{processId:null,rootUri:pathToFileURL(root).href,workspaceFolders:[{uri:pathToFileURL(root).href,name:'Run actions'}],capabilities:{window:{workDoneProgress:true},workspace:{configuration:true},textDocument:{publishDiagnostics:{}}},initializationOptions:{checkOnSave:false,cargo:{buildScripts:{enable:false}},procMacro:{enable:false}}},30000);analyzer.notify('initialized',{});analyzer.notify('textDocument/didOpen',{textDocument:{uri,languageId:'rust',version:1,text:source}});
 await backendClient.request('initialize',{capabilities:{experimental:{litheFunctions:{versions:[0]},litheLogging:{versions:[0]}}}},10000);backendClient.notify('initialized',{});
 let timer;try{await Promise.race([registration,new Promise((_,reject)=>{timer=setTimeout(()=>reject(Error('Action registration timed out')),10000);})]);}finally{clearTimeout(timer);}
 await check('only transient semantic cancellation is deferred',async()=>{
  try{for(const code of [-32801,-32802]){semanticError=code;assert.deepEqual((await invoke('rust.collectActions',snapshot)).actions,[]);}semanticError=-32603;await assert.rejects(invoke('rust.collectActions',snapshot));}finally{semanticError=undefined;}
 });
 // Cold Cargo metadata loads asynchronously. The whole readiness loop is
 // bounded and only used by this integration test, never during editor idle.
 const deadline=performance.now()+45000;let actions=[];
 while(performance.now()<deadline){actions=(await invoke('rust.collectActions',snapshot)).actions;if(actions.some(value=>value.title.includes('test_selected')))break;await new Promise(resolve=>setTimeout(resolve,100));}
 const main=actions.find(value=>value.icon==='run'),selected=actions.find(value=>value.title.includes('test_selected'));
 assert.ok(main,JSON.stringify(actions));assert.ok(selected,JSON.stringify(actions));
 await check('current file uses rust-analyzer main runnable',async()=>{events.length=0;await click(main);assert.deepEqual(events,['save','start']);assert.match(execute(launches.at(-1)),/MAIN_OK/);});
 await check('one exact Rust test excludes a failing sibling',async()=>{await click(selected);assert.ok(launches.at(-1).process.arguments.includes('--exact'));const output=execute(launches.at(-1));assert.match(output,/1 passed/);assert.doesNotMatch(output,/SIBLING_MUST_NOT_RUN/);});
 await check('stale version never saves or starts',async()=>{events.length=0;await assert.rejects(click(selected,0));assert.deepEqual(events,[]);});
 await check('save failure blocks execution',async()=>{events.length=0;saveFailure=true;try{await assert.rejects(click(selected));assert.deepEqual(events,['save']);}finally{saveFailure=false;}});
 await check('rerun revalidates the live document',async()=>{events.length=0;await invoke('rust.rerun',selected.invoke.params);assert.deepEqual(events,['save','start']);});
 await check('removed declaration never launches',async()=>{snapshot={...snapshot,document:{...snapshot.document,version:2},text:'fn main() {}\n'};analyzer.notify('textDocument/didChange',{textDocument:{uri,version:2},contentChanges:[{text:snapshot.text}]});events.length=0;await assert.rejects(click(selected));assert.deepEqual(events,[]);});
 await check('unsafe paths are rejected',async()=>{for(const path of ['../main.rs','C:/main.rs','a\\main.rs','/main.rs'])await assert.rejects(invoke('rust.collectActions',{document:{path},text:source}));});
 assert.equal(createHash('sha256').update(readFileSync(backend)).digest('hex'),digest);
 writeFileSync(join(stage,'evidence.json'),JSON.stringify({platform:process.platform,architecture:process.arch,results,fixtures:[{path:relative,text:source,actions}],commands:launches.map(value=>value.process)},null,2));
}finally{
 const cleanupErrors=[];
 for(const client of [backendClient,analyzer]){
  try{await client.request('shutdown',null,5000);client.notify('exit');}catch{}
  try{await client.close();}catch(error){cleanupErrors.push(error);}
 }
 // Windows may retain handles briefly after the analyzer and Cargo exit.
 // fs.rm retries only filesystem busy/permission failures, with a finite budget.
 try{await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});}catch(error){cleanupErrors.push(error);}
 if(cleanupErrors.length)throw new AggregateError(cleanupErrors,'Run integration cleanup failed');
}
