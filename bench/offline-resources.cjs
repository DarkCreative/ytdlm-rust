'use strict';
const assert=require('node:assert/strict');
const fs=require('node:fs');
const { performance }=require('node:perf_hooks');
const { createHash }=require('node:crypto');
const readline=require('node:readline');
const {fixture, be}=require('./offline.cjs');
const {demuxUmp}=require('../src/protobuf');
const {WebmClusterAssembler,buildSeekableWebmFile}=require('../src/webm');

function stream(packets, hash) {
  const asm=new WebmClusterAssembler({
    retainClusters:false,
    onCluster(tc,bytes,duration) {
      if (!hash) return;
      const header=Buffer.alloc(24);
      header.writeBigUInt64BE(BigInt(tc));
      header.writeBigUInt64BE(BigInt(duration),8);
      header.writeBigUInt64BE(BigInt(bytes.length),16);
      hash.update(header).update(bytes);
    },
  });
  for(const packet of packets)
    for(const segment of demuxUmp(packet,251).segments)
      asm.feed(segment.data,segment);
  asm.flush();
  return asm.totalBytes;
}
function seekable(packets){
  const asm=new WebmClusterAssembler();
  for(const packet of packets)
    for(const segment of demuxUmp(packet,251).segments)
      asm.feed(segment.data,segment);
  asm.flush();
  return buildSeekableWebmFile(asm.initSegment,asm.clusters,asm.clusterDurations).buffer;
}

async function worker() {
  const [file,kind,raw]=process.argv.slice(2);
  const iterations=Number(raw);
  assert(Number.isSafeInteger(iterations)&&iterations>0);
  assert(['stream','seekable'].includes(kind));
  const source=fs.readFileSync(file),packets=[];
  for(let i=0;i<source.length;){
    const n=source.readUInt32BE(i); i+=4;
    packets.push(source.subarray(i,i+n)); i+=n;
  }
  const hash=createHash('sha256');
  if(kind==='stream') stream(packets,hash);
  else hash.update(seekable(packets));
  const check=hash.digest('hex');
  const run=kind==='stream'?()=>stream(packets):()=>seekable(packets).length;
  for(let i=0;i<16;i++) assert(run()>0);
  const input=readline.createInterface({input:process.stdin});
  const lines=input[Symbol.asyncIterator]();
  console.log('READY '+JSON.stringify({hash:check,iterations,case:kind}));
  assert.equal((await lines.next()).value,'go');
  const start=performance.now();
  let last;
  for(let i=0;i<iterations;i++) last=run();
  const wall_ms=performance.now()-start;
  assert(last>0);
  console.log('DONE '+JSON.stringify({wall_ms}));
  assert.equal((await lines.next()).value,'exit');
  input.close();
}
if(process.argv[2]==='--fixture'){
  const count=Number(process.argv[4]);
  assert([18,72,288].includes(count));
  const packets=fixture(count);
  fs.writeFileSync(process.argv[3],Buffer.concat(packets.flatMap(p=>[be(p.length),p])),{flag:'wx'});
} else worker().catch(e=>{console.error(e.stack);process.exitCode=1;});
