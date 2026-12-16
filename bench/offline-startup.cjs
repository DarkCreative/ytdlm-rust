'use strict';
// Measure fresh processes, with an already warm OS page cache. No network or credentials.
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const path = require('node:path');
const bins = [
  ['js', process.execPath, [path.join(__dirname, '../bin/ytdlm.js'), '--version']],
  ['rust', process.argv[2] || path.resolve('target/release/ytdlm'), ['--version']],
];
if (process.argv[3]) bins.push(['before', process.argv[3], ['--version']]);
const results = {};
const samples = 21;
for (let i = 0; i < samples + 3; ++i) {
  // Rotate the starting engine so each implementation gets each position.
  for (let j = 0; j < bins.length; ++j) {
    const [name, command, args] = bins[(i + j) % bins.length];
    const start = process.hrtime.bigint();
    const version = execFileSync(command, args, { encoding: 'utf8', windowsHide: true }).trim();
    const ms = Number(process.hrtime.bigint() - start) / 1e6;
    assert.match(version, /^(?:v|ytdlm )\d+\.\d+\.\d+/);
    const result = results[name] ||= { version, times: [] };
    assert.equal(version, result.version);
    if (i >= 3) result.times.push(ms);
  }
}
if (results.before) assert.equal(results.before.version, results.rust.version);
for (const [name, result] of Object.entries(results)) {
  const sorted = result.times.slice().sort((a, b) => a - b);
  result.p50 = sorted[Math.ceil(samples * 0.5) - 1];
  result.p95 = sorted[Math.ceil(samples * 0.95) - 1];
  console.error(name, result.version, 'p50 / p95 (ms)', result.p50.toFixed(3), result.p95.toFixed(3));
}
console.log(JSON.stringify(results, null, 2));
