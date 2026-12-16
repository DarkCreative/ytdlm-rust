# ytdlm-rust | Ayrıntılı performans kıyası
16 Aralık 2026 · Yerel Windows koşusu · Codex çalışma alanındaki gerçek JavaScript 1.1.1 ve Rust 2.0.0
**Sınır:** Bu rapor, canlı YouTube/CDN indirme hızı veya arama yanıt süresi değildir. Dosyalar yerelde üretilen sentetik WebM/UMP girişleriyle ölçüldü.

## 1. Makine, sürümler ve yöntem
- Windows 11 Pro · x64 · AMD Ryzen 5 5600 6-Core Processor · 12 mantıksal işlemci · 15,9 GiB işletim sisteminin gördüğü RAM.
- Node.js v24.18.0; Rust rustc 1.100.1, Windows GNU, Zig 0.17.1. Rust derlemesi release ve çalışma alanındaki tüm özelliklerle; önceki Rust aynı yerel projenin optimizasyon öncesi 2.0.0 anlık görüntüsüdür, Git HEAD değildir.
- Zamanlanan işler sırayla çalıştırıldı. Tablolarda aksi yazmıyorsa hücreler **medyan / p95 / en yavaş**. P95 yakın sıra yüzdeliğidir; n=5–8 iken en yavaş gözlemle aynı olabilir. Yüzde değil, ölçüm değerleri gösterilir.
- İlk WebM verisi, tüm ilk yanıtın doğrulanmasından sonra okunabilen 50 baytlık WebM başlığıdır. İlk tam küme ayrıca doğrulandı; bu girişte başlıkla birlikte hazır oldu. Oynatıcının ses üretmeye başlaması ölçülmedi.
- Boyutlar ondalık MB, bellek ikili MiB. Düşük süre/CPU/bellek ve yüksek MB/sn daha iyidir.

## 2. Gerçek CLI açılışı
Gerçek CLI’larda `--version`. Deneme başına yeni süreç, işletim sistemi dosya önbelleği sıcak; 3 ısınma, **21 ölçüm / motor**. Sürecin başlatılması ve çıkması dahil.

| İşlem (ms) | JavaScript | Rust önce | Rust şimdi | JS / yeni Rust (medyan) |
| --- | --- | --- | --- | --- |
| `--version` | 61,272 / 64,775 / 66,575 | 22,760 / 25,076 / 25,867 | 22,977 / 24,568 / 24,792 | 2,67× |

Önceki Rust da benzer hızda açılıyordu. CLI açılışında kısa süreç için karşılaştırılabilir CPU/tepe RSS kaydı alınmadı; aşağıdaki OS sayaçları uzun, izole iş yüklerine aittir.

## 3. Ağsız medya çekirdekleri
Aynı 72 adet beş saniyelik sentetik Cluster, yaklaşık 5,53 MB. 3 ısınma ve **21 zamanlanmış grup / motor**; çıktı hash’i süre dışında. Küme testi ses çözümleme ölçümü değildir.

| İşlem (ms) | JavaScript | Rust önce | Rust şimdi | JS / yeni Rust | Önce / şimdi |
| --- | --- | --- | --- | --- | --- |
| UMP + WebM akış işleme | 4,2295 / 5,0468 / 5,5892 | 0,5467 / 0,6062 / 0,7090 | 0,1165 / 0,1814 / 0,2053 | 36,30× | 4,69× |
| 4 KiB parçalardan WebM | 1,3318 / 1,7355 / 1,7415 | 0,5878 / 0,6720 / 0,8166 | 0,3618 / 0,4501 / 0,4571 | 3,68× | 1,62× |
| Bellekte tam seekable WebM | 8,7734 / 10,5104 / 10,9439 | 4,3738 / 5,2446 / 5,8471 | 3,5504 / 3,9055 / 3,9298 | 2,47× | 1,23× |
| 2.048 WebM CuePoint | 2,7836 / 3,0629 / 3,1474 | 1,9895 / 2,5938 / 2,9031 | 0,0457 / 0,0857 / 0,0941 | 60,94× | 43,55× |
| Belirsiz boyutlu kümeler, 4 KiB parçalar | — | 32,4842 / 35,9640 / 35,9989 | 0,6551 / 0,7362 / 0,7392 | — | 49,59× |
| Disk spool’undan WebM sonlandırma | — | 6,1280 / 6,9779 / 7,2300 | 2,5291 / 2,9578 / 3,0357 | — | 2,42× |

Dosya sonlandırma satırı hazır spool’undan kopyalar ve flush eder; disk senkronizasyonu ve son isim değiştirme dahil değildir. Belirsiz boyutlu kümede JS başlık boyutunu yeniden yazdığından karşı motorun baytları eşit sayılmaz.

## 4. İlk geçerli WebM başlığı ve ilk tam küme
Her koşulda **24 eşlenik AB/BA denemesi / derinlik**; tam aktarım grubunda 6 eşlenik deneme. Sunucu, JS ve Rust farklı süreçler. Her ikisinin ilk POST gövdesi aynı. Yeni TCP ile önceden bağlanılmış TCP ayrılır ve sunucuda doğrulanır. Beklemesiz kontrol aynı ilk yanıtın tamamını korur, yalnız 12 ms + 2 ms yapay beklemeyi kaldırır.

| Rust derinliği | Kurulum | Çift | JS: ilk başlık/küme (ms) | Rust (ms) | Eşli medyan farkı Rust−JS (ms) | Sunucu son yazmaya başlama medyanı JS / Rust (ms) |
| --- | --- | --- | --- | --- | --- | --- |
| 4 | Beklemesiz, sıcak TCP | 24 | 0,934 / 1,653 / 1,657 | 0,432 / 0,611 / 0,669 | -0,453 | 0,203 / 0,195 |
| 4 | Gecikmeli, yeni TCP | 24 | 22,280 / 38,759 / 43,983 | 24,248 / 32,394 / 32,532 | -0,247 | 20,964 / 23,416 |
| 4 | Gecikmeli, sıcak TCP | 24 | 21,482 / 32,226 / 33,062 | 21,525 / 27,243 / 32,757 | -0,029 | 20,731 / 21,259 |
| 4 | Tam akış koşusunun ilk başlığı | 6 | 23,562 / 33,377 / 33,377 | 23,536 / 36,592 / 36,592 | -0,868 | 22,972 / 23,264 |
| 6 | Beklemesiz, sıcak TCP | 24 | 0,702 / 1,083 / 1,129 | 0,346 / 0,415 / 0,472 | -0,362 | 0,141 / 0,143 |
| 6 | Gecikmeli, yeni TCP | 24 | 29,315 / 38,437 / 38,600 | 30,872 / 34,226 / 38,350 | 0,318 | 28,115 / 30,190 |
| 6 | Gecikmeli, sıcak TCP | 24 | 26,848 / 32,603 / 32,648 | 26,097 / 38,220 / 41,507 | -0,586 | 26,121 / 25,854 |
| 6 | Tam akış koşusunun ilk başlığı | 6 | 35,233 / 50,094 / 50,094 | 29,330 / 35,200 / 35,200 | -7,347 | 34,517 / 29,084 |

Sunucu beklemesi varken medyanlar yakın; bazı p95’ler Rust lehine, bazıları aleyhine. Beklemesiz kontrol motorun taşıma ve ayrıştırma maliyetini daha görünür yapar. TCP aktarımı, tüm çerçeveler doğrulandıktan önce yarım başlık göndererek hızlandırılmadı.

## 5. Tam yerel akış ve dosyaya indirme
Tam akış: **6 eşlenik ölçüm / derinlik**, başlatmadan EOF ve küme işleme bitimine kadar. İlk tam küme hazır olduktan sonraki hız, toplam Cluster baytları ve o andan bitişe kadar süre ile hesaplanır. Hız sütunları **medyan / en düşük / en yüksek**.

| Rust derinliği | JS tam akış (sn) | Rust tam akış (sn) | JS MB/sn | Rust MB/sn |
| --- | --- | --- | --- | --- |
| 4 | 2,463 / 3,175 / 3,175 | 0,630 / 0,739 / 0,739 | 4,21 / 3,25 / 4,36 | 16,76 / 14,41 / 19,63 |
| 6 | 2,751 / 2,872 / 2,872 | 0,472 / 0,548 / 0,548 | 3,76 / 3,62 / 4,18 | 22,93 / 19,82 / 24,93 |

Dayanıklı dosya çıktısı: **8 tam dosya / motor / derinlik**. Final dosyası diske senkronize edildi; ölçümde başlangıç çözümleme, CLI açılışı ve son yeniden adlandırma yok. Bu ayrı sürücüde JS gerçek ayrıştırma ve WebM oluşturmayı sıralı test adaptörü ile kullanır; Rust’ın mevcut taşıma kuyruğu çalışır.

| Derinlik | JS dosya (sn) | Rust dosya (sn) | Eşzamanlı istek tepe JS / Rust |
| --- | --- | --- | --- |
| 4 | 2,731 / 2,924 / 2,924 | 0,902 / 0,953 / 0,953 | 1 / 4 |
| 6 | 3,205 / 3,330 / 3,330 | 0,640 / 0,769 / 0,769 | 1 / 6 |

Derinlik 8 güncel ayarda desteklenmez ve test edilmedi. Varsayılan 6. JS etiketleri yalnızca karşılaştırıldığı Rust grubunu belirtir; JS istekleri iki grupta da sıralıdır. İş yükü başına önceki Rust’ın aynı taşıma deneyine uygun ölçümü yoktur.
**Çıktı doğrulaması:** 32 dayanıklı dosya ve 24 tam akıştan üretilen seekable WebM 10.250.987 bayt ve aynı SHA-256: `1e27fe77bbd11f273072081a36188c815f3204cf0099ebc6c030060fa4d42bf0`. 312 ölçülen init başlığının SHA-256’sı: `842d51fe97d9a66fd29f7b4d643819b6da1dbd87d788cb1e6dc122c58af84baf`.

## 6. Windows CPU süresi, tepe bellek ve boyuta göre ölçekleme
Her satır **5 taze süreç / motor**. Motorlar döndürülmüş sırada; aynı sayıda işlem ve aynı girdi. Hazırlık, 16 ısınma ve SHA kontrolü `READY` öncesi. [Windows süreç sayaçları](https://learn.microsoft.com/en-us/dotnet/api/system.diagnostics.process) kullanıldı. CPU, başlangıç ve bitiş arasında kullanıcı + çekirdek CPU süresinin farkı; disk/HTTP sunucusu dahil değil. Tepe RSS, işlem başlatıldığından beri işletim sisteminin kaydettiği en yüksek fiziksel çalışma kümesi; Node heap’i veya tahsis miktarı değildir. Noktasal RSS/özel bellek ham dosyada.

| İş yükü | Tekrar / süreç | JS CPU (ms) | Rust önce CPU (ms) | Rust şimdi CPU (ms) |
| --- | --- | --- | --- | --- |
| UMP + WebM · 72 küme · 5,53 MB | 512 | 1921,9 / 1937,5 / 1937,5 | 250,0 / 281,3 / 281,3 | 78,1 / 78,1 / 78,1 |
| Seekable WebM · 18 küme · 1,38 MB | 384 | 843,8 / 890,6 / 890,6 | 406,3 / 437,5 / 437,5 | 343,8 / 343,8 / 343,8 |
| Seekable WebM · 72 küme · 5,53 MB | 96 | 796,9 / 843,8 / 843,8 | 406,3 / 453,1 / 453,1 | 296,9 / 343,8 / 343,8 |
| Seekable WebM · 288 küme · 22,12 MB | 24 | 812,5 / 984,4 / 984,4 | 468,8 / 484,4 / 484,4 | 359,4 / 390,6 / 390,6 |

| İş yükü | JS tepe RSS (MiB) | Rust önce tepe RSS (MiB) | Rust şimdi tepe RSS (MiB) |
| --- | --- | --- | --- |
| UMP + WebM · 72 küme · 5,53 MB | 72,6 / 74,9 / 74,9 | 12,9 / 13,6 / 13,6 | 12,7 / 13,5 / 13,5 |
| Seekable WebM · 18 küme · 1,38 MB | 62,4 / 62,5 / 62,5 | 12,2 / 12,2 / 12,2 | 11,4 / 11,4 / 11,4 |
| Seekable WebM · 72 küme · 5,53 MB | 125,8 / 131,0 / 131,0 | 26,5 / 26,9 / 26,9 | 23,3 / 23,4 / 23,4 |
| Seekable WebM · 288 küme · 22,12 MB | 171,2 / 174,1 / 174,1 | 81,3 / 83,9 / 83,9 | 71,0 / 71,0 / 71,0 |

18 / 72 / 288 kümelik gruplarda sayılar aynı grup içinde kıyaslanmalı: her süreç aynı miktarda işi yapar; boyut büyürken grup başına tekrar sayısı azaltılır. Bu koşuda CPU sayacı yaklaşık 15,6 ms adımlarla değişti; tek geçiş yerine sabit iş kümeleri ölçüldü.

## 7. Rust bellek tamponu: 8 MiB eşiği
**21 eşli ölçüm / girdi.** Aynı WebM olaylarından `DownloadBuffer` için kullanılan spool ve bellek sonlandırıcısı karşılaştırıldı. Adaptif yol 8 MiB’a kadar bellek, daha sonra geçici disk kullanır. Zorunlu disk yolu bir kontrol; eski Rust sürümü veya ağdan indirme değildir.

| Girdi | Adaptif yol | Adaptif (ms) | Zorunlu disk (ms) | Çıktı |
| --- | --- | --- | --- | --- |
| 5,53 MB | Bellekte kaldı | 4,089 / 6,430 / 6,595 | 4,992 / 6,236 / 6,718 | 5.528.267 B · SHA eşit |
| 22,12 MB | Eşiği aştı, diske geçti | 19,625 / 22,848 / 23,780 | 16,728 / 19,802 / 21,400 | 22.112.816 B · SHA eşit |

Bu satır, ağ aktarımı olmadan staging ve seekable çıktı oluşturma süresini ölçer. Buffer API sonucu zaten tüm dosyayı tuttuğundan 8 MiB sınırı çıktı boyutunu değil, geçici bellek staging’ini sınırlar.

## 8. Gerçek yerel Gateway rotaları
Her motorda **12 yeni Gateway süreci**. İlk /health: yeni TCP. Sonraki her rota için **60 bağlantı-sıcak ölçüm**. İstemci ve her Gateway farklı süreçlerde; bağlantının gerçekten tekrar kullanıldığı kontrol edildi. Aşağıdaki 400/404/204 satırları doğrulama ve yönlendirme maliyetidir, canlı arama/medya değildir.

| Rota | Durum | JS (ms) | Rust (ms) | Yanıt JS / Rust (bayt) |
| --- | --- | --- | --- | --- |
| Health, ilk | 200 | 4,318 / 8,714 / 8,714 | 0,738 / 0,897 / 0,897 | 137 / 151 |
| Health, tekrar | 200 | 0,192 / 0,369 / 0,512 | 0,132 / 0,260 / 0,338 | 137 / 151 |
| CORS preflight | 204 | 0,167 / 0,327 / 0,447 | 0,120 / 0,195 / 0,337 | 0 / 0 |
| Arama: sorgu eksik | 400 | 0,204 / 0,370 / 0,514 | 0,135 / 0,236 / 0,304 | 39 / 32 |
| Info: hedef eksik | 400 | 0,203 / 0,486 / 0,628 | 0,141 / 0,218 / 0,269 | 50 / 27 |
| Stream GET: hedef eksik | 400 | 0,230 / 0,427 / 0,622 | 0,130 / 0,219 / 0,426 | 50 / 32 |
| Stream HEAD: hedef eksik | 400 | 0,204 / 0,408 / 0,612 | 0,134 / 0,238 / 0,361 | 0 / 0 |
| Olmayan rota | 404 | 0,194 / 0,326 / 0,434 | 0,135 / 0,222 / 0,257 | 21 / 21 |

JSON biçimleri, mesajlar ve sürüm verileri farklı olabilir; durum ve rota sözleşmesi doğrulandı, Gateway JSON’u için bayt eşitliği iddiası yok. Canlı Info, Arama ve Gateway Stream ölçülmedi.

## 9. Tekrar çalıştırma ve kapsam
PowerShell ile proje kökünde çalıştır. MSVC kurulu değilse yerel GNU/Zig ayarları ve izole test derleme komutu için `bench/LOOPBACK.md`; dengeli ilk veri için `bench/INIT_LATENCY.md`; çekirdekler için `bench/OFFLINE.md`.
1. `cargo build --release --locked --offline --workspace --all-features`.
2. `cargo build --release --locked --offline -p ytdlm-rs --all-features --example offline_perf --example offline_resources`. Eski sürüm için aynı iki örneği ayrı, optimizasyon öncesi kaynak kopyasında ve ayrı hedef dizininde derle.
3. `pwsh -NoProfile -File bench/prepare-loopback.ps1 -RunDir target/local-transport-bench-new` (kurulu GNU aracı için ayrıca `-Toolchain stable-gnu`). Bu, üretim kaynaklarına test modülü yazmaz.
4. Aşağıdaki komutlarda `$cli`, `$core`, `$resource` yeni Rust release exe’leri, `$oldCli`, `$oldCore`, `$oldResource` bu üç motorlu raporu yeniden üretmek için ayrı eski exe’ler, `$fixture` yeni snapshot’ın `benchmark-binary.txt` içindeki exe. `$out` yeni ve boş çıktı klasörü.

```powershell
node bench/offline-startup.cjs $cli $oldCli > "$out/startup.json"
node bench/offline.cjs $core $oldCore > "$out/kernels.json"
node bench/init-latency.cjs $fixture > "$out/init-latency.json"
node bench/loopback.cjs $fixture > "$out/loopback.json"
node bench/gateway-local.cjs $fixture > "$out/gateway-routes.json"
pwsh -NoProfile -File bench/offline-resources.ps1 -OutputDirectory $out -RustWorker $resource -BaselineWorker $oldResource > "$out/process-resources.json"
foreach ($size in 72, 288) {
  $env:YTDLM_BENCH_FILE = "$out/fixture-$size.bin"
  $line = & $fixture sabr::download::buffer_spool_bench::adaptive_buffer_staging --exact --ignored --nocapture | Where-Object { $_.StartsWith("LOOPBACK_RESULT ") }
  $line.Substring(16) | Set-Content -Encoding utf8 "$out/spool-$size.json"
}
cargo test --release --locked --offline --workspace --all-features --quiet > "$out/release-test.log"
node bench/summarize-suite.cjs $out
```

Bu koşunun ham verileri: `target/performance-suite-20261216`. `145/145` Rust release testi geçti. Derleme, biçimlendirme ve boşluk kontrolü başarılı. Kodlama/kodek/FFmpeg, gerçek sağlayıcı, ağ üzerinden indirme, arama ve Gateway medya rotası için ölçüm yok. Üretim kodu ve yayın durumu değişmedi.

