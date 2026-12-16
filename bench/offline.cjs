'use strict';
// No network or credentials. Compare the checked-in JS code with one or two Rust release builds.
const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { demuxUmp, pbEncodeVarint } = require('../src/protobuf.js');
const { WebmClusterAssembler, encodeEbmlVint, buildWebmCues, buildSeekableWebmFile } = require('../src/webm.js');

const rust = process.argv[2] || path.resolve('target/release/examples/offline_perf');
const baseline = process.argv[3];
const count = 21;
const be = n => { const b = Buffer.alloc(4); b.writeUInt32BE(n); return b; };

function packet(data, index) {
  const field = (key, value) => [key << 3, ...pbEncodeVarint(value)];
  const header = Buffer.from([
    ...field(1, 1), ...field(3, 251), ...field(8, Number(index === 0)),
    ...field(9, index), ...field(11, Math.max(0, index - 1) * 5000), ...field(12, index ? 5000 : 0),
  ]);
  const n = data.length + 1;
  // The synthetic init fits a one-byte UMP length. Each audio packet uses three.
  assert(n < 128 || (n >= 16384 && n < 2097152));
  const size = n < 128 ? [n] : [0xc0 | (n & 31), n >> 5, n >> 13];
  return Buffer.concat([Buffer.from([20, header.length]), header, Buffer.from([21, ...size, 1]), data]);
}

function fixture(clusterCount = 72) {
  // Minimal Opus track metadata; opaque synthetic frame bytes, not a decodable recording.
  const init = Buffer.from('1a45dfa3801853806701ffffffffffffff1549a966872ad7b1830f42401654ae6b90ae8ed781018381028686415f4f505553', 'hex');
  const packets = [packet(init, 0)];
  for (let i = 0; i < clusterCount; ++i) {
    const blocks = [Buffer.from([0xe7, 0x84]), be(i * 5000)];
    for (let b = 0; b < 250; ++b) {
      const frame = Buffer.alloc(300, (b + i) % 251);
      blocks.push(Buffer.from([0xa3, ...encodeEbmlVint(304), 0x81, (b * 20) >> 8, b * 20, 0x80]), frame);
    }
    const body = Buffer.concat(blocks);
    packets.push(packet(Buffer.concat([Buffer.from([0x1f,0x43,0xb6,0x75]), encodeEbmlVint(body.length), body]), i + 1));
  }
  return packets;
}

function measure(iterations, run) {
  const times = [];
  let result;
  for (let i = 0; i < count + 3; ++i) {
    const start = process.hrtime.bigint();
    for (let j = 0; j < iterations; ++j) result = run();
    const elapsed = Number(process.hrtime.bigint() - start);
    if (i >= 3) times.push(elapsed / 1e6 / iterations);
  }
  assert(result.length > 0);
  return times;
}

function javascript(packets) {
  const fragments = [];
  for (const packet of packets) {
    for (const segment of demuxUmp(packet, 251).segments) {
      for (let i = 0; i < segment.data.length; i += 4096) {
        fragments.push({ ...segment, data: segment.data.subarray(i, i + 4096) });
      }
    }
  }
  function run(fragmented, hash) {
    const asm = new WebmClusterAssembler({
      retainClusters: false,
      onCluster(time, bytes, duration) {
        if (!hash) return;
        const header = Buffer.alloc(24);
        header.writeBigUInt64BE(BigInt(time));
        header.writeBigUInt64BE(BigInt(duration), 8);
        header.writeBigUInt64BE(BigInt(bytes.length), 16);
        hash.update(header).update(bytes);
      },
    });
    if (fragmented) {
      for (const segment of fragments) asm.feed(segment.data, segment);
    } else {
      for (const packet of packets) {
        for (const segment of demuxUmp(packet, 251).segments) asm.feed(segment.data, segment);
      }
    }
    asm.flush();
    return [asm.clustersCount, asm.totalBytes, asm.totalClusterDurationMs];
  }
  const results = {};
  for (const name of ['stream', 'fragmented']) {
    const hash = createHash('sha256');
    const totals = run(name === 'fragmented', hash);
    assert.deepEqual(totals, [72, 72 * 76763, 360000]);
    results[name] = { totals, hash: hash.digest('hex'), times: measure(8, () => run(name === 'fragmented')) };
  }
  assert.equal(results.stream.hash, results.fragmented.hash);
  const cues = Array.from({ length: 2048 }, (_, i) => ({ timeMs: i * 5000, clusterOffset: 4096 + i * 76813 }));
  const hash = createHash('sha256').update(buildWebmCues(cues, 1)).digest('hex');
  results.cues = { hash, times: measure(16, () => buildWebmCues(cues, 1)) };
  function seekable() {
    const asm = new WebmClusterAssembler();
    for (const packet of packets) {
      for (const segment of demuxUmp(packet, 251).segments) asm.feed(segment.data, segment);
    }
    asm.flush();
    return buildSeekableWebmFile(asm.initSegment, asm.clusters, asm.clusterDurations).buffer;
  }
  results.seekable = { hash: createHash('sha256').update(seekable()).digest('hex'), times: measure(3, seekable) };
  return results;
}

if (require.main === module) main();
module.exports = {fixture, be};

function main() {
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ytdlm-offline-'));
const file = path.join(dir, 'packets.bin');
try {
  const packets = fixture();
  const input = Buffer.concat(packets.flatMap(packet => [be(packet.length), packet]));
  fs.writeFileSync(file, input);
  const run = executable => JSON.parse(execFileSync(executable, [file, String(count)], { encoding: 'utf8' }));
  const engines = { js: javascript(packets) };
  if (baseline) engines.before = run(baseline);
  engines.rust = run(rust);
  for (const [engine, cases] of Object.entries(engines)) {
    for (const name of ['stream', 'fragmented', 'cues', 'seekable']) {
      assert(cases[name], engine + ' missing ' + name);
    }
    for (const [name, result] of Object.entries(cases)) {
      const expected = engines.rust[name];
      assert.equal(result.hash, expected.hash, engine + ' ' + name + ' hash mismatch');
      assert.deepEqual(result.totals, expected.totals);
      const sorted = result.times.slice().sort((a, b) => a - b);
      assert.equal(sorted.length, count);
      result.p50 = sorted[Math.ceil(count * 0.5) - 1];
      result.p95 = sorted[Math.ceil(count * 0.95) - 1];
      console.error(engine.padEnd(8), name.padEnd(12), 'p50 / p95 (ms)', result.p50.toFixed(4), result.p95.toFixed(4));
    }
  }
  console.log(JSON.stringify({ node: process.version, fixture: createHash('sha256').update(input).digest('hex'), engines }, null, 2));
} finally {
  if (fs.existsSync(file)) fs.unlinkSync(file);
  fs.rmdirSync(dir);
}
}
