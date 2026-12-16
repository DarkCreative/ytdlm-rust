'use strict';
const assert=require('node:assert/strict');
const {fork,spawn}=require('node:child_process');
const {once}=require('node:events');
const fs=require('node:fs');
const http=require('node:http');
const path=require('node:path');
const readline=require('node:readline');
const {performance}=require('node:perf_hooks');
const {startServer}=require('../src/server');

const cases=[
  ['health','GET','/health',200],
  ['cors','OPTIONS','/stream',204],
  ['missing_search','GET','/search?q=',400],
  ['missing_info','GET','/info?v=',400],
  ['missing_stream','GET','/stream?v=',400],
  ['missing_stream_head','HEAD','/stream?v=',400],
  ['missing_route','GET','/__benchmark_not_found__',404],
];
const checkUrl=url=>{
  const u=new URL(url);
  assert.equal(u.protocol,'http:');
  assert.equal(u.hostname,'127.0.0.1');
  assert(u.port && !u.username && !u.password);
  return u;
};
const agentSockets=new WeakMap();
function request(base,spec,agent){
  const [name,method,route,status]=spec;
  const url=checkUrl(new URL(route,base));
  const start=performance.now();
  let seen=agentSockets.get(agent);
  if(!seen){seen=new WeakSet();agentSockets.set(agent,seen);}
  let reused=false;
  return new Promise((resolve,reject)=>{
    const req=http.request(url,{method,agent},res=>{
      const pieces=[];
      res.on('data',c=>pieces.push(c));
      res.on('error',reject);
      res.on('end',()=>{
        const ms=performance.now()-start;
        try{
          assert.equal(res.statusCode,status);
          assert.equal(res.headers['access-control-allow-origin'],'*');
          const bytes=Buffer.concat(pieces);
          if(name==='health'){
            const json=JSON.parse(bytes);
            assert.equal(json.ok,true);
            assert.equal(json.service,'ytdlm');
          } else if(method==='HEAD' || method==='OPTIONS'){
            assert.equal(bytes.length,0);
          } else {
            assert.equal(typeof JSON.parse(bytes).error,'string');
          }
          resolve({ms,status,body_bytes:bytes.length,reused_socket:reused});
        }catch(e){reject(e);}
      });
    });
    req.on('socket',socket=>{reused=seen.has(socket);seen.add(socket);});
    req.setTimeout(2000,()=>req.destroy(Error('loopback health timeout')));
    req.on('error',reject);
    req.end();
  });
}

async function daemon(bin,engine){
  const env=Object.fromEntries(Object.entries(process.env).filter(([key])=>!key.toUpperCase().startsWith('YTDLM_')));
  const args=['sabr::session::loopback_bench::loopback_gateway_health','--exact','--ignored','--nocapture'];
  const child=engine==='js'
    ? fork(__filename,['--worker'],{env,windowsHide:true,silent:true})
    : spawn(bin,args,{env,windowsHide:true,stdio:['pipe','pipe','pipe']});
  let stderr='';
  child.stderr.on('data',c=>stderr+=c);
  const closed=once(child,'close');
  const url=await new Promise((resolve,reject)=>{
    const timeout=setTimeout(()=>{child.kill();reject(Error('local gateway did not become ready'));},15000);
    const ready=u=>{clearTimeout(timeout);resolve(u);};
    if(engine==='js') child.on('message',msg=>ready(msg.url));
    else readline.createInterface({input:child.stdout}).on('line',line=>{
      if(line.startsWith('LOOPBACK_RESULT ')){
        ready(JSON.parse(line.slice(16)).health_url);
      }
    });
    child.on('error',e=>{clearTimeout(timeout);reject(e);});
    child.on('exit',code=>{clearTimeout(timeout);reject(Error('failed to launch local gateway '+code+': '+stderr));});
  });
  checkUrl(url);
  return {
    url,
    async stop(){
      if(engine==='js') child.send('stop');
      else child.stdin.end('\n');
      const timer=setTimeout(()=>child.kill(),5000);
      const [code]=await closed;
      clearTimeout(timer);
      assert.equal(code,0,stderr);
    },
  };
}

async function measure(bin,engine,trial) {
  const worker=await daemon(bin,engine);
  const agent=new http.Agent({maxSockets:1,keepAlive:true});
  try{
    const first=await request(worker.url,cases[0],agent);
    assert.equal(first.reused_socket,false);
    const warm={health:[],cors:[],missing_search:[],missing_info:[],missing_stream:[],missing_stream_head:[],missing_route:[]};
    for(let i=0;i<5;i++){
      for(let k=0;k<cases.length;k++){
        const spec=cases[(trial+i+k)%cases.length];
        // A HEAD/error route is allowed to close its connection. Prime a real
        // keep-alive connection before every measured validation request.
        await request(worker.url,cases[0],agent);
        const row=await request(worker.url,spec,agent);
        assert.equal(row.reused_socket,true,engine+' expected reused socket at '+spec[2]);
        warm[spec[0]].push(row);
      }
    }
    return {first,warm};
  } finally {
    agent.destroy();
    await worker.stop();
  }
}

async function main(){
  const bin=path.resolve(process.argv[2]||fs.readFileSync(
    'target/local-transport-bench/benchmark-binary.txt','utf8').trim());
  const samples=12;
  const results={js:[],rust:[]};
  for(let i=0;i<samples;i++){
    for(const engine of (i%2===0?['js','rust']:['rust','js'])){
      results[engine].push(await measure(bin,engine,i));
    }
  }
  console.log(JSON.stringify({cases,samples,results},null,2));
}

if(process.argv[2]==='--worker'){
  startServer({host:'127.0.0.1',port:0}).then(s=>{
    process.send({url:'http://127.0.0.1:'+s.server.address().port+'/health'});
    process.once('message',async message=>{
      assert.equal(message,'stop');
      await s.close();
      process.disconnect();
    });
  }).catch(e=>{console.error(e.stack);process.exitCode=1;});
} else main().catch(e=>{console.error(e.stack);process.exitCode=1;});
