'use strict';

const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const { spawn, fork } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const { performance } = require('node:perf_hooks');
const readline = require('node:readline');
const { setTimeout: delay } = require('node:timers/promises');
const { buildFormatIdMsg, buildClientInfoMsg, buildAbrRequestBytes, demuxUmp, pbParseMessage } = require('../src/protobuf');
const { buildSeekableWebmFile, buildStreamingWebmInit, isAudioInitSegment, WebmClusterAssembler } = require('../src/webm');
const fixture = require('./loopback.cjs');
const {count,step,firstDelay,chunkBytes,chunkDelay} = fixture;
const digest = x => createHash('sha256').update(x).digest('hex');

function validFixtureUrl(url, pathname) {
  const parsed = new URL(url);
  assert.equal(parsed.protocol, 'http:');
  assert.equal(parsed.hostname, '127.0.0.1');
  assert.equal(parsed.pathname, pathname);
  assert(parsed.port && !parsed.username && !parsed.password);
  return parsed;
}

const makeConfig = () => ({
  ustreamerBytes:Buffer.alloc(24,0),
  fmtMsg:buildFormatIdMsg(251,0),
  clientInfoMsg:buildClientInfoMsg('local-fixture','vi','VN',7),
  hasInit:false,
});

async function serverFor(packets) {
  let state;
  const primed = new WeakSet();
  const expectedFirstDigest = digest(buildAbrRequestBytes(makeConfig(), 0));
  const server = http.createServer({keepAliveTimeout:30000}, async (req,res) => {
    if (req.method === 'GET' && req.url === '/fixture-ready') {
      primed.add(req.socket);
      res.writeHead(200, {'Content-Length':5}).end('ready');
      return;
    }
    if (req.method !== 'POST' || !state || new URL(req.url,'http://127.0.0.1').pathname !== '/fixture-ump') {
      res.writeHead(404).end();
      return;
    }
    const run = state, start = performance.now();
    run.inflight++;
    run.max = Math.max(run.max,run.inflight);
    try {
      let size = 0;
      const parts = [];
      for await (const b of req) {
        size += b.length;
        assert(size <= 4096);
        parts.push(b);
      }
      const request = Buffer.concat(parts);
      const fields = pbParseMessage(request);
      const field = fields.get(1)?.[0];
      assert.equal(field?.wireType,2);
      const target = Number(pbParseMessage(request,field.valueOff,field.valueOff+field.valueLen).get(28)?.[0]?.value);
      assert(Number.isSafeInteger(target) && target >= 0 && target % step === 0 && target < count*step);
      const bytes = packets[target/step];
      let timing;
      if (target === 0) {
        assert(!run.timing);
        assert.equal(size, buildAbrRequestBytes(makeConfig(),0).length);
        assert.equal(digest(request),expectedFirstDigest);
        timing = {request_ms:performance.now()-start, pooled:primed.has(req.socket)};
        assert.equal(timing.pooled, run.mode !== 'cold');
        run.timing = timing;
      }
      run.requests.push(target);
      if (run.paced) await delay(firstDelay);
      if (timing) timing.first_write_ms = performance.now() - start;
      res.writeHead(200, {'Content-Type':'application/octet-stream','Content-Length':bytes.length});
      for (let offset = 0; offset < bytes.length; offset += chunkBytes) {
        if (offset && run.paced) await delay(chunkDelay);
        if (offset+chunkBytes >= bytes.length) {
          if (timing) timing.last_write_ms = performance.now()-start;
          res.end(bytes.subarray(offset));
        } else if (!res.write(bytes.subarray(offset, offset+chunkBytes))) {
          await once(res,'drain');
        }
      }
    } catch (e) {
      run.errors.push(String(e));
      res.destroy();
    } finally {
      run.inflight--;
    }
  });
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  return {
    url:'http://127.0.0.1:'+server.address().port+'/fixture-ump',
    begin(mode,paced) {state={mode,paced,inflight:0,max:0,errors:[],requests:[]};},
    end(mode) {
      assert(state.timing);
      assert.deepEqual(state.errors,[]);
      const full = mode === 'full';
      assert.equal(state.inflight,0);
      assert.deepEqual(state.requests.slice().sort((a,b)=>a-b), Array.from({length:full?count:1},(_,i)=>i*step));
      const row = {...state.timing, inflight_peak:state.max};
      state = null;
      return row;
    },
    close() {server.closeAllConnections();return new Promise(r=>server.close(r));},
  };
}

function receive(url,agent,body) {
  const target = new URL(url);
  validFixtureUrl(url, body ? '/fixture-ump' : '/fixture-ready');
  return new Promise((resolve,reject)=>{
    const req=http.request(target,{
      method:body?'POST':'GET', agent,
      headers:body?{'content-length':body.length,'content-type':'application/vnd.youtube.ump'}:{},
    },res=>{
      const parts=[];
      res.on('error',reject);
      res.on('data',b=>parts.push(b));
      res.on('end',()=>resolve(Buffer.concat(parts)));
      if(res.statusCode!==200) req.destroy(Error('local fixture HTTP error'));
    });
    req.setTimeout(5000,()=>req.destroy(Error('local fixture timeout')));
    req.on('error',reject);
    req.end(body);
  });
}

async function jsSample(url,mode) {
  const agent = new http.Agent({keepAlive:true, maxSockets:1});
  try {
    if(mode!=='cold') {
      assert.equal((await receive(new URL('/fixture-ready',url).href, agent)).toString(),'ready');
    }
    let init, firstCluster, first_ms, first_cluster_ms;
    const start=performance.now();
    const state = makeConfig();
    const full = mode==='full';
    const asm=new WebmClusterAssembler({
      retainClusters:full,
      onInit(bytes) { init=buildStreamingWebmInit(bytes); },
      onCluster(_tc,bytes) { firstCluster ??= bytes; },
    });
    for(let i=0;i<(full?count:1);i++) {
      const addr = new URL(url);
      addr.searchParams.set('alr','yes');
      addr.searchParams.set('rn',String(i+1));
      const response = await receive(addr.href,agent,buildAbrRequestBytes(state,i*step));
      for(const segment of demuxUmp(response,251).segments) {
        state.hasInit ||= segment.isInit;
        asm.feed(segment.data,segment);
      }
      const now=performance.now()-start;
      if(init) first_ms ??= now;
      if(firstCluster) first_cluster_ms ??= now;
    }
    asm.flush();
    const complete=performance.now()-start;
    assert(init && firstCluster && isAudioInitSegment(init));
    return {
      first_ms,first_cluster_ms,init_bytes:init.length,init_digest:digest(init),
      complete_ms:full?complete:null,
      first_cluster_digest:full?null:digest(firstCluster),
      file_digest:full?digest(buildSeekableWebmFile(asm.initSegment,asm.clusters,asm.clusterDurations).buffer):null,
    };
  } finally {
    agent.destroy();
  }
}

function childWorker(name, url, depth, bin) {
  const env=Object.fromEntries(Object.entries(process.env).filter(([k])=>!k.toUpperCase().startsWith('YTDLM_')));
  const launchArgs=['sabr::session::init_latency_bench::paired_first_useful_init','--ignored','--exact','--nocapture'];
  const c = name==='js'
    ? fork(__filename,['--js-worker',url],{env,windowsHide:true,silent:true})
    : spawn(bin,launchArgs,{env:{...env,YTDLM_BENCH_LOCAL_URL:url,YTDLM_SABR_PIPELINE_DEPTH:String(depth)},windowsHide:true,stdio:['pipe','pipe','pipe']});
  let resolve, reject, stderr='', exited=false;
  const ready = new Promise((yes,no)=>{resolve=yes;reject=no;});
  const got = row => { if (row.error) reject(Error(row.error)); else resolve(row); };
  c.stderr.on('data', s=>{stderr+=s;});
  c.on('error',e=>reject(e));
  c.on('exit',code=>{exited=true;if(code!==0) reject(Error(name+' worker exited '+code+': '+stderr));});
  // Termination breaks any pending call, independently of process exit.
  const timeout = setTimeout(()=>{c.kill();reject(Error(name+' worker timeout'));},240000);
  const stopped = once(c,'close').then(()=>clearTimeout(timeout));
  if(name==='js') {
    c.on('message',got);
  } else {
    readline.createInterface({input:c.stdout}).on('line', l=>{
      if(l.startsWith('LOOPBACK_RESULT ')) got(JSON.parse(l.slice(16)));
    });
  }
  return {
    ready,
    run(mode) {
      return new Promise((yes,no)=>{
        resolve=yes;reject=no;
        if(name==='js') c.send(mode);
        else c.stdin.write(mode+'\n');
      });
    },
    async stop() {
      if(!exited) {
        if(name==='js' && c.connected) c.send('exit');
        else if(name!=='js' && c.stdin.writable) c.stdin.end('exit\n');
      }
      await stopped;
    }
  };
}

function summarize(rows,key) {
  const values = rows.map(r=>r[key]).sort((a,b)=>a-b);
  assert(values.length && values.every(Number.isFinite));
  return {
    n:values.length,
    p50:(values[(values.length-1)>>1]+values[values.length>>1])/2,
    p95:values[Math.ceil(values.length*0.95)-1],
    min:values[0],
    max:values.at(-1)
  };
}

async function bench() {
  const bin=path.resolve(process.argv[2]||fs.readFileSync(
    'target/local-transport-bench/benchmark-binary.txt','utf8').trim());
  const {packets,expected} = fixture.makeFixture();
  const firstHash=digest(demuxUmp(packets[0],251).segments[1].data);
  const initRef=buildStreamingWebmInit(fixture.init);
  const trialCount = process.argv[3] === '--smoke' ? 2 : 24;
  const fullCount = process.argv[3] === '--smoke' ? 1 : 6;
  const server=await serverFor(packets);
  const results={};
  try {
    for(const depth of [4,6]) {
      const js=childWorker('js',server.url,depth,bin);
      const rust=childWorker('rust',server.url,depth,bin);
      const workers={js,rust};
      try {
        await Promise.all([js.ready,rust.ready]);
        const group={};
        for(const [label,mode,paced,n] of [
          ['diagnostic_unpaced','warm',false,trialCount],
          ['paced_cold','cold',true,trialCount],
          ['paced_warm','warm',true,trialCount],
          ['paced_full','full',true,fullCount],
        ]) {
          console.error('depth',depth,label,n,'pairs');
          const raw={js:[],rust:[]};
          for(let pair=-2;pair<n;pair++) {
            for(const name of (pair%2===0?['js','rust']:['rust','js'])) {
              server.begin(mode,paced);
              const row=await workers[name].run(mode);
              const s=server.end(mode);
              assert.equal(row.init_bytes,initRef.length);
              assert.equal(row.init_digest,digest(initRef));
              if(mode==='full') {
                assert.equal(row.file_digest,expected.sha256);
                assert(s.inflight_peak===(name==='js'?1:depth));
              } else {
                assert.equal(row.first_cluster_digest,firstHash);
              }
              if(pair>=0) raw[name].push({...row,...s,pair,outside_fixture_ms:row.first_ms-s.last_write_ms});
            }
          }
          const metrics=['first_ms','first_cluster_ms','request_ms','first_write_ms','last_write_ms','outside_fixture_ms'];
          if(mode==='full') metrics.push('complete_ms');
          group[label]={
            measurements:raw,
            rust_minus_js_ms:summarize(raw.rust.map((r,i)=>({difference:r.first_ms-raw.js[i].first_ms})),'difference'),
            summary:Object.fromEntries(Object.entries(raw).map(([name,rows])=>[
              name,Object.fromEntries(metrics.map(key=>[key,summarize(rows,key)]))
            ])),
          };
        }
        results[depth]=group;
      } finally {
        await Promise.all([js.stop(),rust.stop()]);
      }
    }
    console.log(JSON.stringify({
      scenario:'Both engines await the complete identical first fixture response, containing WebM init and first Cluster',
      first_response_bytes:packets[0].length,
      target:'loopback only',
      node:process.version,
      init_bytes:initRef.length,init_sha256:digest(initRef),
      file_size:expected.size,file_sha256:expected.sha256,
      results
    },null,2));
  } finally {
    await server.close();
  }
}

if(process.argv[2]==='--js-worker') {
  const url=process.argv[3];
  validFixtureUrl(url,'/fixture-ump');
  process.send({ready:true});
  process.on('message',async mode=>{
    if(mode==='exit') process.disconnect();
    else {
      try { process.send(await jsSample(url,mode)); }
      catch(e) { process.send({error:String(e.stack)}); }
    }
  });
} else {
  bench().catch(e=>{console.error(e.stack);process.exitCode=1;});
}
