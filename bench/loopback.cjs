'use strict';
// Controlled loopback transport; does not contact or impersonate a live provider.
const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const { performance } = require('node:perf_hooks');
const readline = require('node:readline');
const { setTimeout: delay } = require('node:timers/promises');
const { demuxUmp, pbEncodeVarint, pbParseMessage } = require('../src/protobuf');
const { buildSeekableWebmFile, buildStreamingWebmInit, encodeEbmlVint, WebmClusterAssembler } = require('../src/webm');
const { startServer } = require('../src/server');
const testBin = path.resolve(process.argv[2] || fs.readFileSync(
  path.join('target', 'local-transport-bench', 'benchmark-binary.txt'), 'utf8'
).trim());
const count = 96, step = 5000, totalMs = count * step;
const blockBytes = 420, firstDelay = 12, chunkBytes = 65536, chunkDelay = 2;
const init = Buffer.from('1a45dfa3801853806701ffffffffffffff1549a966872ad7b1830f42401654ae6b90ae8ed781018381028686415f4f505553', 'hex');

function umpVarint(n) {
  if (n < 128) return [n];
  if (n < 16384) return [0x80 | (n & 63), n >> 6];
  assert(n < 2 ** 21);
  return [0xc0 | (n & 31), (n >> 5) & 255, n >> 13];
}

function mediaPacket(data, id, start, initialization) {
  const field = (key, v) => [key << 3, ...pbEncodeVarint(v)];
  const header = Buffer.from([
    ...field(1, id), ...field(3, 251), ...field(8, Number(initialization)),
    ...field(9, start / step), ...field(11, start), ...field(12, initialization ? 0 : step),
  ]);
  return Buffer.concat([
    Buffer.from([20, ...umpVarint(header.length)]), header,
    Buffer.from([21, ...umpVarint(data.length + 1), id]), data,
  ]);
}

function makeFixture() {
  const packets = [];
  const clusters = [];
  for (let i = 0; i < count; i++) {
    const e7 = Buffer.alloc(6);
    e7[0] = 0xe7;
    e7[1] = 0x84;
    e7.writeUInt32BE(i * step, 2);
    const blocks = [e7];
    for (let b = 0; b < 250; b++) {
      blocks.push(
        Buffer.from([0xa3, ...encodeEbmlVint(blockBytes + 4), 0x81, (b * 20) >> 8, b * 20, 0x80]),
        Buffer.alloc(blockBytes, (i + b) % 251)
      );
    }
    const body = Buffer.concat(blocks);
    const cluster = Buffer.concat([Buffer.from([0x1f, 0x43, 0xb6, 0x75]), encodeEbmlVint(body.length), body]);
    clusters.push(cluster);
    const packet = mediaPacket(cluster, 2, i * step, false);
    packets.push(i ? packet : Buffer.concat([mediaPacket(init, 1, 0, true), packet]));
  }
  const sha = createHash('sha256');
  for (const [i, b] of clusters.entries()) hashCluster(sha, i * step, step, b);
  const file = buildSeekableWebmFile(
    init, new Map(clusters.map((c, i) => [i * step, c])),
    new Map(clusters.map((_, i) => [i * step, step]))
  ).buffer;
  return {
    packets, expected: {
      size: file.length, sha256: createHash('sha256').update(file).digest('hex'),
      clusters_sha256: sha.digest('hex'), cluster_bytes: clusters.reduce((a, b) => a + b.length, 0),
    }
  };
}

function hashCluster(sha, time, duration, bytes) {
  const head = Buffer.alloc(24);
  head.writeBigUInt64BE(BigInt(time));
  head.writeBigUInt64BE(BigInt(duration), 8);
  head.writeBigUInt64BE(BigInt(bytes.length), 16);
  sha.update(head).update(bytes);
}

async function fixtureServer(packets) {
  let state;
  const server = http.createServer(async (req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    if (req.method !== 'POST' || url.pathname !== '/fixture-ump' || !state) {
      res.writeHead(404).end();
      return;
    }
    const run = state;
    run.inflight++;
    run.peak = Math.max(run.inflight, run.peak);
    let done = false;
    res.on('close', () => { if (!done) { done = true; run.inflight--; } });
    try {
      const pieces = [];
      let size = 0;
      for await (const c of req) {
        size += c.length;
        assert(size <= 4096);
        pieces.push(c);
      }
      const whole = Buffer.concat(pieces);
      // JS sends a test-only timestamp in the URL. Rust sends its actual range in the request.
      // Read only the numeric timestamp; fixture has no tokens, cookies, or challenge data.
      const query = url.searchParams.get('fixture_ms');
      let time;
      if (query !== null) {
        time = Number(query);
      } else {
        const field = pbParseMessage(whole).get(1)?.[0];
        assert(field?.wireType === 2);
        time = Number(pbParseMessage(whole, field.valueOff, field.valueOff + field.valueLen)
          .get(28)?.[0]?.value ?? -1n);
      }
      assert(Number.isSafeInteger(time) && time >= 0 && time % step === 0 && time < totalMs);
      run.targets.push(time);
      const packet = packets[time / step];
      await delay(firstDelay);
      res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': packet.length });
      for (let i = 0; i < packet.length; i += chunkBytes) {
        if (i) await delay(chunkDelay);
        if (res.destroyed) throw Error('fixture connection closed during write');
        if (i + chunkBytes >= packet.length) {
          done = true;
          run.inflight--;
          res.end(packet.subarray(i));
        } else if (!res.write(packet.subarray(i, i + chunkBytes))) {
          await once(res, 'drain');
        }
      }
    } catch (e) {
      run.errors.push(String(e));
      res.destroy();
    }
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return {
    url: 'http://127.0.0.1:' + server.address().port + '/fixture-ump',
    begin() { state = {inflight: 0, peak: 0, targets: [], errors: []}; },
    end(trials) {
      const {peak, inflight, targets, errors} = state;
      assert.equal(inflight, 0);
      assert.deepEqual(errors, []);
      const counts = new Map();
      for (const t of targets) counts.set(t, (counts.get(t) || 0) + 1);
      assert.equal(counts.size, count);
      for (const c of counts.values()) assert.equal(c, trials);
      state = null;
      return {peak, request_count: targets.length};
    },
    close() { server.closeAllConnections(); return new Promise(r => server.close(r)); },
  };
}

function httpRequest(url, method, agent) {
  return new Promise((resolve, reject) => {
    const req = http.request(url, {method, agent}, res => {
      let first;
      const start = performance.now(), pieces = [];
      res.on('data', data => { first ??= performance.now() - start; pieces.push(data); });
      res.on('error', reject);
      res.on('end', () => resolve({status:res.statusCode, data:Buffer.concat(pieces), bodyReadMs:first}));
    });
    req.setTimeout(5000, () => req.destroy(new Error('local request timeout')));
    req.on('error', reject);
    req.end();
  });
}

async function jsReplay(server, shouldWrite, file, fd, agent) {
  let first, cluster, clusterBytes = 0;
  const check = [];
  const asm = new WebmClusterAssembler({
    retainClusters: shouldWrite,
    onInit: bytes => { if (!shouldWrite) buildStreamingWebmInit(bytes); first ??= performance.now(); },
    onCluster: (tc, bytes, dur) => {
      cluster ??= performance.now();
      clusterBytes += bytes.length;
      check.push([tc, dur, bytes]);
    },
  });
  const start = performance.now();
  for (let i = 0; i < count; i++) {
    const res = await httpRequest(server.url + '?fixture_ms=' + (i * step), 'POST', agent);
    assert.equal(res.status, 200);
    for (const item of demuxUmp(res.data, 251).segments) asm.feed(item.data, item);
  }
  asm.flush();
  const completed = performance.now();
  assert.equal(check.length, count);
  if (shouldWrite) {
    // Durable output on both sides. The JS builder is the actual checked-in one.
    const result = buildSeekableWebmFile(asm.initSegment, asm.clusters, asm.clusterDurations);
    fs.writeFileSync(fd, result.buffer);
    fs.fsyncSync(fd);
    const file_ms = performance.now() - start;
    fs.closeSync(fd);
    const read = fs.readFileSync(file);
    return {file_ms, size:read.length, sha256:createHash('sha256').update(read).digest('hex')};
  }
  const sha = createHash('sha256');
  for (const row of check) hashCluster(sha, ...row);
  return {
    first_ms: first - start, complete_ms: completed - start,
    post_cluster_MBps: clusterBytes / 1000 / (completed - cluster),
    clusters_sha256:sha.digest('hex'), cluster_bytes:clusterBytes,
  };
}

function rustSpawn(name, moreEnv, handleRow) {
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.toUpperCase().startsWith('YTDLM_')));
  const worker = spawn(testBin, [name, '--ignored', '--exact', '--nocapture'], {
    env: {...env, ...moreEnv}, stdio:['pipe','pipe','pipe'], windowsHide:true,
  });
  let stderr = '';
  worker.stderr.on('data', s => stderr += s);
  const rows = [];
  readline.createInterface({input:worker.stdout}).on('line', line => {
    const m = line.match(/LOOPBACK_RESULT (\{.+\})/);
    if (m) {
      const row = JSON.parse(m[1]);
      rows.push(row);
      if (handleRow) handleRow(row);
    }
  });
  const timeout = setTimeout(() => worker.kill(), 120000);
  const done = new Promise((resolve, reject) => {
    worker.on('error', reject);
    worker.on('close', code => {
      clearTimeout(timeout);
      if (code === 0 && rows.length > 0) resolve(rows);
      else reject(Error('Rust benchmark failed: ' + code + '; ' + stderr));
    });
  });
  worker.stdin.on('error', () => {}); // worker can exit before stdin closes.
  return {worker,done};
}

function stats(rows, field) {
  const s = rows.map(x => x[field]).sort((a,b)=>a-b);
  assert(s.length > 0 && s.every(Number.isFinite));
  return { n:s.length, p50:(s[(s.length-1)>>1]+s[s.length>>1])/2, max:s.at(-1) };
}

async function rustReplay(server, depth) {
  server.begin();
  const {done} = rustSpawn('sabr::session::loopback_bench::loopback_transport_benchmark', {
    YTDLM_BENCH_LOCAL_URL:server.url, YTDLM_SABR_PIPELINE_DEPTH:String(depth),
  });
  const rows = await done;
  const files = rows.pop();
  assert.equal(rows.length, 6);
  const stream = rows;
  assert.equal(files.depth, depth);
  const transport = server.end(15);
  assert(transport.peak > 1 && transport.peak <= depth);
  return {stream, downloads: files.downloads, transport};
}

async function jsTrials(server, dir) {
  server.begin();
  const agent = new http.Agent({keepAlive:true,maxSockets:1});
  try {
    await jsReplay(server,false,null,null,agent);
    const stream = [];
    for (let i = 0; i < 6; i++) stream.push(await jsReplay(server,false,null,null,agent));
    const downloads = [];
    for (let i = 0; i < 8; i++) {
      const file = path.join(dir,'trial.webm');
      const fd = fs.openSync(file,'wx');
      try {
        downloads.push(await jsReplay(server,true,file,fd,agent));
      } finally {
        try { fs.closeSync(fd); } catch (e) { if (e.code !== 'EBADF') throw e; }
        fs.unlinkSync(file);
      }
    }
    const transport = server.end(15);
    assert.equal(transport.peak, 1);
    return {stream, downloads, transport};
  } finally {
    agent.destroy();
  }
}

async function health(url) {
  const target = new URL(url);
  assert.equal(target.hostname, '127.0.0.1');
  assert.equal(target.pathname, '/health');
  const agent = new http.Agent({keepAlive:true,maxSockets:1});
  try {
    const values = [];
    for (let i = 0; i < 6; i++) {
      const start = performance.now();
      const res = await httpRequest(url, 'GET', agent);
      values.push({ms:performance.now() - start});
      assert.equal(res.status,200);
      const data = JSON.parse(res.data);
      assert.equal(data.ok, true);
      assert.equal(data.service, 'ytdlm');
    }
    return {values, first:values[0].ms,warm:stats(values.slice(1),'ms')};
  } finally {
    agent.destroy();
  }
}

async function gatewayPair() {
  // Positive health only, no prewarm and no metadata or media requests.
  const oldApiKey = process.env.YTDLM_API_KEY;
  delete process.env.YTDLM_API_KEY;
  const js = await startServer({host:'127.0.0.1',port:0});
  let jsHealth;
  try {
    jsHealth = await health('http://127.0.0.1:' + js.server.address().port + '/health');
  } finally {
    await js.close();
    if (oldApiKey !== undefined) process.env.YTDLM_API_KEY = oldApiKey;
  }
  let visit, fail;
  const addr = new Promise((resolve,reject) => {visit=resolve;fail=reject;});
  const {worker, done} = rustSpawn('sabr::session::loopback_bench::loopback_gateway_health', {}, r=>visit(r.health_url));
  done.catch(fail);
  try {
    return {js:jsHealth,rust:await health(await addr)};
  } finally {
    worker.stdin.end('\n');
    await done;
  }
}

async function main() {
  const {packets,expected}=makeFixture();
  const dir = fs.mkdtempSync(path.join(os.tmpdir(),'ytdlm-loopback-'));
  const server = await fixtureServer(packets);
  try {
    const results = {};
    for (const depth of (process.argv[3] ? [Number(process.argv[3])] : [4,6])) {
      assert([4,6].includes(depth));
      const group = {};
      for (const engine of (depth === 4 ? ['js','rust'] : ['rust','js'])) {
        console.error('Benchmarking',engine,'at comparison depth',depth);
        const r = engine === 'rust' ? await rustReplay(server,depth) : await jsTrials(server,dir);
        assert.equal(r.stream.length, 6);
        for (const sample of r.stream) {
          assert.equal(sample.clusters_sha256, expected.clusters_sha256);
          assert.equal(sample.cluster_bytes, expected.cluster_bytes);
        }
        r.stream_stats = Object.fromEntries(['first_ms','complete_ms','post_cluster_MBps'].map(key=>[key,stats(r.stream,key)]));
        assert.equal(r.downloads.length, 8);
        for (const x of r.downloads) {
          assert.equal(x.size,expected.size);
          assert.equal(x.sha256,expected.sha256);
        }
        r.file = stats(r.downloads,'file_ms');
        group[engine] = r;
      }
      results[depth] = group;
    }
    const gateways = await gatewayPair();
    console.log(JSON.stringify({
      scope:'Loopback UMP fixture; models only local transport, not provider or CLI media routes',
      node:process.version, fixture:{count,step,blockBytes,firstDelay,chunkBytes,chunkDelay,...expected},
      results, gateways
    },null,2));
  } finally {
    await server.close();
    fs.rmdirSync(dir);
  }
}
if (require.main === module) main().catch(e => { console.error(e.stack); process.exitCode=1; });
module.exports = {makeFixture, init, count, step, firstDelay, chunkBytes, chunkDelay};

