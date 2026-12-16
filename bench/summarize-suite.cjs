'use strict';
const fs=require('node:fs');
const os=require('node:os');
const path=require('node:path');
const assert=require('node:assert/strict');
const folder=path.resolve(process.argv[2]||'target/performance-suite-20261216');
const read=name=>JSON.parse(fs.readFileSync(path.join(folder,name+'.json'),'utf8'));
const data={
  machine:{os:os.version(),arch:os.arch(),cpu:os.cpus()[0].model.trim(),logical_processors:os.cpus().length,ram_total_bytes:os.totalmem(),node:process.version,toolchain:'rustc 1.100.1, Windows GNU, Zig 0.17.1'},
  startup:read('startup'),kernels:read('kernels'),init:read('init-latency'),loopback:read('loopback'),
  gateway:read('gateway-routes'),resources:read('process-resources'),
  spool:[read('spool-72'),read('spool-288')],
  release_tests:Number(fs.readFileSync(path.join(folder,'release-test.log'),'utf8').match(/test result: ok\. (\d+) passed/g)
   ?.map(x=>Number(x.match(/(\d+) passed/)[1])).reduce((a,b)=>a+b,0)||0),
};
assert.equal(data.release_tests,145);
const f=(v,n=3)=>v.toFixed(n).replace('.',',');
const mib=1024**2;
function stats(values){
  assert(values.length && values.every(Number.isFinite));
  const s=values.slice().sort((a,b)=>a-b);
  return {n:s.length,p50:(s[(s.length-1)>>1]+s[s.length>>1])/2,p95:s[Math.ceil(s.length*.95)-1],max:s.at(-1),min:s[0]};
}
function three(x,scale=1,n=3,largerIsBetter=false){
  if(!x)return '—';
  const vals=[x.p50,largerIsBetter?x.min:x.p95,largerIsBetter?x.max:x.max];
  return vals.map(a=>f(a/scale,n)).join(' / ');
}
const fmt=(values,scale=1,n=3)=>three(stats(values),scale,n);
function gain(a,b){return f(a/b,2)+'×';}
const en=['js','before','rust'];
const line=(parts)=>'| '+parts.join(' | ')+' |';
let m=[];
const p=(...lines)=>m.push(...lines,'');
const table=(heads,rows)=>p(line(heads),line(heads.map(()=> '---')),...rows.map(line));
const hk={stream:'UMP + WebM akış işleme',fragmented:'4 KiB parçalardan WebM',seekable:'Bellekte tam seekable WebM',cues:'2.048 WebM CuePoint',unknown:'Belirsiz boyutlu kümeler, 4 KiB parçalar',file:'Disk spool’undan WebM sonlandırma'};
const ic={diagnostic_unpaced:'Beklemesiz, sıcak TCP',paced_cold:'Gecikmeli, yeni TCP',paced_warm:'Gecikmeli, sıcak TCP',paced_full:'Tam akış koşusunun ilk başlığı'};
const gw={health:'Health, tekrar',cors:'CORS preflight',missing_search:'Arama: sorgu eksik',missing_info:'Info: hedef eksik',missing_stream:'Stream GET: hedef eksik',missing_stream_head:'Stream HEAD: hedef eksik',missing_route:'Olmayan rota'};
const fullSize=data.loopback.fixture.size;
const clusterSize=data.loopback.fixture.cluster_bytes;
const sha=data.loopback.fixture.sha256;
assert.equal(data.init.file_sha256,sha);
assert.equal(data.init.file_size,fullSize);

p('# ytdlm-rust | Ayrıntılı performans kıyası',
  '16 Aralık 2026 · Yerel Windows koşusu · Codex çalışma alanındaki gerçek JavaScript 1.1.1 ve Rust 2.0.0',
  '**Sınır:** Bu rapor, canlı YouTube/CDN indirme hızı veya arama yanıt süresi değildir. Dosyalar yerelde üretilen sentetik WebM/UMP girişleriyle ölçüldü.');
p('## 1. Makine, sürümler ve yöntem',
  '- '+data.machine.os+' · '+data.machine.arch+' · '+data.machine.cpu+' · '+data.machine.logical_processors+' mantıksal işlemci · '+f(data.machine.ram_total_bytes/1024**3,1)+' GiB işletim sisteminin gördüğü RAM.',
  '- Node.js '+data.machine.node+'; Rust '+data.machine.toolchain+'. Rust derlemesi release ve çalışma alanındaki tüm özelliklerle; önceki Rust aynı yerel projenin optimizasyon öncesi 2.0.0 anlık görüntüsüdür, Git HEAD değildir.',
  '- Zamanlanan işler sırayla çalıştırıldı. Tablolarda aksi yazmıyorsa hücreler **medyan / p95 / en yavaş**. P95 yakın sıra yüzdeliğidir; n=5–8 iken en yavaş gözlemle aynı olabilir. Yüzde değil, ölçüm değerleri gösterilir.',
  '- İlk WebM verisi, tüm ilk yanıtın doğrulanmasından sonra okunabilen 50 baytlık WebM başlığıdır. İlk tam küme ayrıca doğrulandı; bu girişte başlıkla birlikte hazır oldu. Oynatıcının ses üretmeye başlaması ölçülmedi.',
  '- Boyutlar ondalık MB, bellek ikili MiB. Düşük süre/CPU/bellek ve yüksek MB/sn daha iyidir.');

p('## 2. Gerçek CLI açılışı',
  'Gerçek CLI’larda `--version`. Deneme başına yeni süreç, işletim sistemi dosya önbelleği sıcak; 3 ısınma, **21 ölçüm / motor**. Sürecin başlatılması ve çıkması dahil.');
table(['İşlem (ms)','JavaScript','Rust önce','Rust şimdi','JS / yeni Rust (medyan)'],[
  ['`--version`',...en.map(e=>fmt(data.startup[e].times)),gain(data.startup.js.p50,data.startup.rust.p50)],
]);
p('Önceki Rust da benzer hızda açılıyordu. CLI açılışında kısa süreç için karşılaştırılabilir CPU/tepe RSS kaydı alınmadı; aşağıdaki OS sayaçları uzun, izole iş yüklerine aittir.');

p('## 3. Ağsız medya çekirdekleri',
  'Aynı 72 adet beş saniyelik sentetik Cluster, yaklaşık 5,53 MB. 3 ısınma ve **21 zamanlanmış grup / motor**; çıktı hash’i süre dışında. Küme testi ses çözümleme ölçümü değildir.');
table(['İşlem (ms)','JavaScript','Rust önce','Rust şimdi','JS / yeni Rust','Önce / şimdi'],
  Object.entries(hk).map(([k,label])=>{
    const j=data.kernels.engines.js[k],b=data.kernels.engines.before[k],r=data.kernels.engines.rust[k];
    assert.equal(r.times.length,21);
    if(j)assert.equal(j.hash,r.hash);
    assert.equal(b.hash,r.hash);
    return [label,...[j,b,r].map(x=>x?fmt(x.times,1,4):'—'),j?gain(j.p50,r.p50):'—',gain(b.p50,r.p50)];
  })
);
p('Dosya sonlandırma satırı hazır spool’undan kopyalar ve flush eder; disk senkronizasyonu ve son isim değiştirme dahil değildir. Belirsiz boyutlu kümede JS başlık boyutunu yeniden yazdığından karşı motorun baytları eşit sayılmaz.');

p('## 4. İlk geçerli WebM başlığı ve ilk tam küme',
  'Her koşulda **24 eşlenik AB/BA denemesi / derinlik**; tam aktarım grubunda 6 eşlenik deneme. Sunucu, JS ve Rust farklı süreçler. Her ikisinin ilk POST gövdesi aynı. Yeni TCP ile önceden bağlanılmış TCP ayrılır ve sunucuda doğrulanır. Beklemesiz kontrol aynı ilk yanıtın tamamını korur, yalnız 12 ms + 2 ms yapay beklemeyi kaldırır.');
const firstRows=[],transferRows=[];
for(const [dep,group] of Object.entries(data.init.results)){
  for(const [stage,detail] of Object.entries(group)){
    const j=detail.measurements.js,r=detail.measurements.rust;
    for(const x of [...j,...r]){
      assert.equal(x.first_ms,x.first_cluster_ms);
      assert.equal(x.init_digest,data.init.init_sha256);
      if(stage==='paced_full')assert.equal(x.file_digest,sha);
    }
    firstRows.push([dep,ic[stage],String(j.length),fmt(j.map(x=>x.first_ms)),fmt(r.map(x=>x.first_ms)),f(detail.rust_minus_js_ms.p50),f(detail.summary.js.last_write_ms.p50)+' / '+f(detail.summary.rust.last_write_ms.p50)]);
  }
  const rows=group.paced_full.measurements;
  const throughput=r=>clusterSize / (r.complete_ms-r.first_cluster_ms) / 1000;
  transferRows.push([dep,fmt(rows.js.map(r=>r.complete_ms),1000),fmt(rows.rust.map(r=>r.complete_ms),1000),
    three(stats(rows.js.map(throughput)),1,2,true),three(stats(rows.rust.map(throughput)),1,2,true)]);
}
table(['Rust derinliği','Kurulum','Çift','JS: ilk başlık/küme (ms)','Rust (ms)','Eşli medyan farkı Rust−JS (ms)','Sunucu son yazmaya başlama medyanı JS / Rust (ms)'],firstRows);
p('Sunucu beklemesi varken medyanlar yakın; bazı p95’ler Rust lehine, bazıları aleyhine. Beklemesiz kontrol motorun taşıma ve ayrıştırma maliyetini daha görünür yapar. TCP aktarımı, tüm çerçeveler doğrulandıktan önce yarım başlık göndererek hızlandırılmadı.');

p('## 5. Tam yerel akış ve dosyaya indirme',
  'Tam akış: **6 eşlenik ölçüm / derinlik**, başlatmadan EOF ve küme işleme bitimine kadar. İlk tam küme hazır olduktan sonraki hız, toplam Cluster baytları ve o andan bitişe kadar süre ile hesaplanır. Hız sütunları **medyan / en düşük / en yüksek**.');
table(['Rust derinliği','JS tam akış (sn)','Rust tam akış (sn)','JS MB/sn','Rust MB/sn'],transferRows);
p('Dayanıklı dosya çıktısı: **8 tam dosya / motor / derinlik**. Final dosyası diske senkronize edildi; ölçümde başlangıç çözümleme, CLI açılışı ve son yeniden adlandırma yok. Bu ayrı sürücüde JS gerçek ayrıştırma ve WebM oluşturmayı sıralı test adaptörü ile kullanır; Rust’ın mevcut taşıma kuyruğu çalışır.');
table(['Derinlik','JS dosya (sn)','Rust dosya (sn)','Eşzamanlı istek tepe JS / Rust'],
  Object.entries(data.loopback.results).map(([dep,g])=>{
    for(const r of [...g.js.downloads,...g.rust.downloads]){assert.equal(r.size,fullSize);assert.equal(r.sha256,sha);}
    return [dep,fmt(g.js.downloads.map(x=>x.file_ms),1000),fmt(g.rust.downloads.map(x=>x.file_ms),1000),g.js.transport.peak+' / '+g.rust.transport.peak];
  })
);
p('Derinlik 8 güncel ayarda desteklenmez ve test edilmedi. Varsayılan 6. JS etiketleri yalnızca karşılaştırıldığı Rust grubunu belirtir; JS istekleri iki grupta da sıralıdır. İş yükü başına önceki Rust’ın aynı taşıma deneyine uygun ölçümü yoktur.',
  '**Çıktı doğrulaması:** 32 dayanıklı dosya ve 24 tam akıştan üretilen seekable WebM '+fullSize.toLocaleString('tr-TR')+' bayt ve aynı SHA-256: `'+sha+'`. 312 ölçülen init başlığının SHA-256’sı: `'+data.init.init_sha256+'`.');

p('## 6. Windows CPU süresi, tepe bellek ve boyuta göre ölçekleme',
  'Her satır **5 taze süreç / motor**. Motorlar döndürülmüş sırada; aynı sayıda işlem ve aynı girdi. Hazırlık, 16 ısınma ve SHA kontrolü `READY` öncesi. [Windows süreç sayaçları](https://learn.microsoft.com/en-us/dotnet/api/system.diagnostics.process) kullanıldı. CPU, başlangıç ve bitiş arasında kullanıcı + çekirdek CPU süresinin farkı; disk/HTTP sunucusu dahil değil. Tepe RSS, işlem başlatıldığından beri işletim sisteminin kaydettiği en yüksek fiziksel çalışma kümesi; Node heap’i veya tahsis miktarı değildir. Noktasal RSS/özel bellek ham dosyada.');
const groups=new Map();
for(const row of data.resources.runs){
  const name=row.workload+':'+row.clusters;
  if(!groups.has(name))groups.set(name,[]);
  groups.get(name).push(row);
}
const cpu=[],rss=[];
for(const items of groups.values()){
  const sample=items[0];
  assert.equal(items.length,15);
  assert(items.every(x=>x.hash===sample.hash));
  const group=(field,scale,n)=>en.map(e=>fmt(items.filter(x=>x.engine===e).map(x=>x[field]),scale,n));
  const workload=sample.workload==='stream'?'UMP + WebM':'Seekable WebM';
  const label=workload+' · '+sample.clusters+' küme · '+f(sample.fixture_bytes/1e6,2)+' MB';
  cpu.push([label,String(sample.iterations),...group('cpu_ms',1,1)]);
  rss.push([label,...group('peak_working_set_bytes',mib,1)]);
}
table(['İş yükü','Tekrar / süreç','JS CPU (ms)','Rust önce CPU (ms)','Rust şimdi CPU (ms)'],cpu);
table(['İş yükü','JS tepe RSS (MiB)','Rust önce tepe RSS (MiB)','Rust şimdi tepe RSS (MiB)'],rss);
p('18 / 72 / 288 kümelik gruplarda sayılar aynı grup içinde kıyaslanmalı: her süreç aynı miktarda işi yapar; boyut büyürken grup başına tekrar sayısı azaltılır. Bu koşuda CPU sayacı yaklaşık 15,6 ms adımlarla değişti; tek geçiş yerine sabit iş kümeleri ölçüldü.');

p('## 7. Rust bellek tamponu: 8 MiB eşiği',
  '**21 eşli ölçüm / girdi.** Aynı WebM olaylarından `DownloadBuffer` için kullanılan spool ve bellek sonlandırıcısı karşılaştırıldı. Adaptif yol 8 MiB’a kadar bellek, daha sonra geçici disk kullanır. Zorunlu disk yolu bir kontrol; eski Rust sürümü veya ağdan indirme değildir.');
table(['Girdi','Adaptif yol','Adaptif (ms)','Zorunlu disk (ms)','Çıktı'],
  data.spool.map(g=>{
    const a=g.rows.filter(x=>!x.file_forced),b=g.rows.filter(x=>x.file_forced);
    assert.equal(a.length,21);assert.equal(b.length,21);assert(g.rows.every(x=>x.hash===a[0].hash && x.size===a[0].size));
    return [f(g.fixture_bytes/1e6,2)+' MB',a[0].used_disk?'Eşiği aştı, diske geçti':'Bellekte kaldı',fmt(a.map(x=>x.ms)),fmt(b.map(x=>x.ms)),a[0].size.toLocaleString('tr-TR')+' B · SHA eşit'];
  })
);
p('Bu satır, ağ aktarımı olmadan staging ve seekable çıktı oluşturma süresini ölçer. Buffer API sonucu zaten tüm dosyayı tuttuğundan 8 MiB sınırı çıktı boyutunu değil, geçici bellek staging’ini sınırlar.');

p('## 8. Gerçek yerel Gateway rotaları',
  'Her motorda **12 yeni Gateway süreci**. İlk /health: yeni TCP. Sonraki her rota için **60 bağlantı-sıcak ölçüm**. İstemci ve her Gateway farklı süreçlerde; bağlantının gerçekten tekrar kullanıldığı kontrol edildi. Aşağıdaki 400/404/204 satırları doğrulama ve yönlendirme maliyetidir, canlı arama/medya değildir.');
table(['Rota','Durum','JS (ms)','Rust (ms)','Yanıt JS / Rust (bayt)'],[
  ['Health, ilk','200',...['js','rust'].map(e=>fmt(data.gateway.results[e].map(x=>x.first.ms))),data.gateway.results.js[0].first.body_bytes+' / '+data.gateway.results.rust[0].first.body_bytes],
  ...data.gateway.cases.map(([name,_method,_url,status])=>{
    const engine=e=>data.gateway.results[e].flatMap(x=>x.warm[name]);
    const j=engine('js'),r=engine('rust');
    assert.equal(j.length,60);assert.equal(r.length,60);
    return [gw[name],String(status),fmt(j.map(x=>x.ms)),fmt(r.map(x=>x.ms)),j[0].body_bytes+' / '+r[0].body_bytes];
  })
]);
p('JSON biçimleri, mesajlar ve sürüm verileri farklı olabilir; durum ve rota sözleşmesi doğrulandı, Gateway JSON’u için bayt eşitliği iddiası yok. Canlı Info, Arama ve Gateway Stream ölçülmedi.');

p('## 9. Tekrar çalıştırma ve kapsam',
  'PowerShell ile proje kökünde çalıştır. MSVC kurulu değilse yerel GNU/Zig ayarları ve izole test derleme komutu için `bench/LOOPBACK.md`; dengeli ilk veri için `bench/INIT_LATENCY.md`; çekirdekler için `bench/OFFLINE.md`.',
  '1. `cargo build --release --locked --offline --workspace --all-features`.',
  '2. `cargo build --release --locked --offline -p ytdlm-rs --all-features --example offline_perf --example offline_resources`. Eski sürüm için aynı iki örneği ayrı, optimizasyon öncesi kaynak kopyasında ve ayrı hedef dizininde derle.',
  '3. `pwsh -NoProfile -File bench/prepare-loopback.ps1 -RunDir target/local-transport-bench-new` (kurulu GNU aracı için ayrıca `-Toolchain stable-gnu`). Bu, üretim kaynaklarına test modülü yazmaz.',
  '4. Aşağıdaki komutlarda `$cli`, `$core`, `$resource` yeni Rust release exe’leri, `$oldCli`, `$oldCore`, `$oldResource` bu üç motorlu raporu yeniden üretmek için ayrı eski exe’ler, `$fixture` yeni snapshot’ın `benchmark-binary.txt` içindeki exe. `$out` yeni ve boş çıktı klasörü.');
p('```powershell',
  'node bench/offline-startup.cjs $cli $oldCli > "$out/startup.json"',
  'node bench/offline.cjs $core $oldCore > "$out/kernels.json"',
  'node bench/init-latency.cjs $fixture > "$out/init-latency.json"',
  'node bench/loopback.cjs $fixture > "$out/loopback.json"',
  'node bench/gateway-local.cjs $fixture > "$out/gateway-routes.json"',
  'pwsh -NoProfile -File bench/offline-resources.ps1 -OutputDirectory $out -RustWorker $resource -BaselineWorker $oldResource > "$out/process-resources.json"',
  'foreach ($size in 72, 288) {',
  '  $env:YTDLM_BENCH_FILE = "$out/fixture-$size.bin"',
  '  $line = & $fixture sabr::download::buffer_spool_bench::adaptive_buffer_staging --exact --ignored --nocapture | Where-Object { $_.StartsWith("LOOPBACK_RESULT ") }',
  '  $line.Substring(16) | Set-Content -Encoding utf8 "$out/spool-$size.json"',
  '}',
  'cargo test --release --locked --offline --workspace --all-features --quiet > "$out/release-test.log"',
  'node bench/summarize-suite.cjs $out',
  '```');
p('Bu koşunun ham verileri: `target/performance-suite-20261216`. `'+data.release_tests+'/'+data.release_tests+'` Rust release testi geçti. Derleme, biçimlendirme ve boşluk kontrolü başarılı. Kodlama/kodek/FFmpeg, gerçek sağlayıcı, ağ üzerinden indirme, arama ve Gateway medya rotası için ölçüm yok. Üretim kodu ve yayın durumu değişmedi.');
fs.writeFileSync(path.join(folder,'ytdlm-performans-raporu.md'),m.join('\n')+'\n');
fs.writeFileSync(path.join(folder,'ytdlm-ham-benchmark.json'),JSON.stringify(data,null,2)+'\n');
