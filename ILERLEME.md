# İlerleme

## Durum
- **Aşama 0 ve 1: Windows'ta ve macOS'ta geçti (30.12.2026).** Üç soğuk açılışta aynı EEPROM ve MAC okundu. macOS `sudo` istemiyor.
- **Aşama 2: macOS'ta geçti (30.12.2026).** `ar9271 scan` telsizi açıyor, 1-13. kanalları dinleyip ağları listeliyor.
- **Aşama 3: macOS'ta geçti (30.12.2026).** `ar9271 connect` 10 dakika bağlı kaldı: 29 çerçevenin 29'u onaylandı, beacon'ların %99,6'sı duyuldu, grup anahtarı yenilendi. 23 DHCP isteğinden 2'si cevapsız kaldı, nedeni bilinmiyor. Parola terminalde soruluyor, ekrana ve günlüğe yazılmıyor.
- **Aşama 4: macOS'ta geçti (31.12.2026).** İlk deneme (30.12): modeme 100 pingde %0 kayıp (4,3 ms), internete 50 pingde %0 kayıp, HTTP indirme çalıştı ama 0,6 Mbps (hedef 5).
  - Gönderme temiz: 911/911 onaylı, çoğu 54 Mbps. USB akışında kopma yok.
  - İlk tahmin (alma tarafında paket kaybı) yanlıştı: CCMP paket numaralarında hiç boşluk yok, firmware'de taşma yok.
  - Asıl neden: modem bize yalnızca 1 Mbps ile yolluyor (543 sağlam, 1 bozuk; daha hızlısını denemiyor bile).
  - Alıcı sağlam: ağdaki başka karelerden 24 Mbps ile gelen 67'nin 67'si temiz (IQ kalibrasyonu yapılmadan).
  - IQ kalibrasyonu eklendi (hesap OpenBSD'nin C fonksiyonuyla aynı), hızı düzeltmedi. Sonrasında 24 Mbps'de 61 karenin 14'ü bozuktu; kalibrasyondan mı, bilinmiyor. Şimdilik kapalı.
  - **Neden bulundu (31.12.2026):** aynı adaptör aynı modemde Linux'la 57 Mbps veriyor. `tools/kayit.sh` ile Linux'un USB trafiği kaydedildi: modem tekil çerçeveleri 1 ya da 6 Mbps ile yolluyor, hızlı olanların hepsi toplu gönderim (A-MPDU). Bu sürücü toplu gönderim teklifini (ADDBA) reddediyordu.
  - Toplu gönderim artık kabul ediliyor, sırası karışan çerçeveler `reorder.rs` ile diziliyor. **Aynı modemde 0,7 yerine 40,0 Mbps**, 34426 çerçevede ve 100 pingde sıfır kayıp (31.12.2026).
  - Başka bir erişim noktasında (tekil çerçeveleri de hızlı yollayan) eski haliyle 9,1-13,0 Mbps, %0 ping kaybı.
- **Aşama 6: sürüyor.** 40 MHz (iki yanındaki kanal da kullanılıyorsa), 802.11n ile gönderme, gönderirken paket demetleri. Bir Linux kaydıyla karşılaştırıldı: 40 MHz radyo, frekans ve güç registerları aynı; 20 MHz yazmaları değişmedi. Donanımda (31.12.2026): 73-74 Mbps indirme, 50-51 Mbps yükleme, 10 dakika kesintisiz; önce 31 / 18 idi. 40 MHz ile bağlantı bir dakikadan önce koparsa 20 MHz'e dönülüyor.
  - `ar9271` tek başına menüyü açıyor (`menu.rs`). Güncelleme (`update.rs`): menü açılınca GitHub sürümlerine bakılıyor, indirme ve kurma yalnızca istenince. `rollback` önceki sürüme internetsiz dönüyor. Sürüm yayınlamak: `Cargo.toml`'daki numarayı artırıp ana dala göndermek.
  - Menü çubuğu simgesi (`icon.rs`): oturum açan kullanıcıyla çalışıyor, komutlarla aynı soketi kullanıyor. `tools/icon.sh` her derlemede menünün ekran görüntüsünü günlüğe yazıyor.
  - Gecikme ölçüldü (31.12.2026): boşta modem 2-8 ms, 50 Mbps yüklerken de 3-8 ms, 72 Mbps indirirken 740 ms'ye kadar. İndirmede sıra modemde birikiyor, sürücünün USB tamponu yalnızca 0,13 MB.
  - Açık: Mac uykudan uyanınca sorun çıktığı bildirildi (31.12.2026), ayrıntısı henüz bilinmiyor. Uyku ve uyanma henüz ele alınmadı.
  - Kapı öncesi temizlik (31.12.2026): anahtarlar, parolalar ve anahtar taşıyan tamponlar kullanıldıktan sonra bellekten siliniyor (`zeroize`); rpassword, AppKit, HMAC ve AES-KW'nin kendi iç kopyaları kapsam dışı. smoltcp 0.14 ile `heapless` uyarıları bitti, `cargo audit` her derlemede çalışıyor ve sürüm yayınlamayı durdurabiliyor. GitHub Actions commit numarasına sabitlendi.
  - Yetkili kısmın incelemesi, 1. tur (31.12.2026). Düzeltilenler:
    - Dosyalar diske yazılmadan eskisinin yerine geçebiliyordu; elektrik kesilirse program ya da kayıtlı ağlar bozulabilirdi (`sync_all`).
    - Sürücü `nobody` ile çalışıyordu ama herkesin okuyabildiği dosyaları görebiliyor, ağ açabiliyor, program başlatabiliyordu. Artık kum havuzunda (`confine.rs`), CI'da deneniyor.
    - Simge, Terminal'de `/usr/local/bin` bağlantısını açıyordu; o klasörü Homebrew'lu Mac'lerde kullanıcı da değiştirebiliyor. Artık root'a ait programı açıyor.
    - Kurulum, `/Library/PrivilegedHelperTools` klasörünün gerçekten yalnızca root'a ait olduğunu denetliyor.
    - Cevap okumayan bir istemci hizmeti birkaç saniye bekletebiliyordu; günlük sınırsız büyüyebiliyordu.
  - Şifresiz ağlar (0.4.0, sahte erişim noktasıyla denendi, donanımda henüz denenmedi):
    - Bağlanmadan önce uyarı ve onay isteniyor. Diske kaydedilmiyor, yani yeniden başlatınca kendiliğinden bağlanılmıyor. Program çalıştığı sürece aynı adlı şifresiz ağa yeniden bağlanabilir.
    - Kayıtlı şifreli bir ağın adını kullanan şifresiz ağa bağlanılmıyor, elle seçilse bile; gerçek ağın kaydı ve listedeki satırı da etkilenmiyor.
  - Tarama (0.4.1): bağlıyken kanal başına 120 yerine 230 ms dinleniyor, çünkü tek beacon kolayca kaçıyordu. Kanal başına sağlam ve bozuk çerçeve sayısı ile en güçlü sinyal günlüğe yazılıyor. "802.11n zorunlu" işareti (0xff) artık desteklenmeyen hız sayılmıyor.
    - 2,4 GHz'e ayarlı bir Android erişim noktası hiç duyulmadı (31.12.2026). Başka bir telefonun taraması kanal 48'i gösterdi: ayarına rağmen 5 GHz'te yayın yapıyor, sürücüde hata yok.
  - WPA3-Personal (0.5.0, sahte erişim noktasıyla denendi, donanımda henüz denenmedi):
    - SAE, 19. grup, iki yöntemle: "hash to element" ve eskisi "hunting and pecking" (`sae.rs`). Hesap IEEE 802.11-2020 J.10 örnek değerleriyle birebir tutuyor. Erişim noktası meşgulken istediği jeton destekleniyor.
    - 4'lü el sıkışma AES-CMAC ile. Anahtar türetme, korumalı yönetim çerçevesi ve BIP değerleri Python ile ayrıca hesaplandı.
    - Yönetim çerçeveleri korumalı: sahte "bağlantıyı kes" yok sayılıyor. "Sizi tanımıyorum" gelirse erişim noktasına korumalı soru soruluyor (SA Query), cevap yoksa yeniden bağlanılıyor.
    - WPA3 ile kaydedilen ağa WPA2 ya da şifresiz bağlanılmıyor, ağ ikisini birden sunsa bile. WPA2 ile kaydedilmiş karma ağlar yeniden eklenene kadar WPA2 kalıyor.
    - WPA3 parolanın kendisini gerektiriyor; yalnızca root'un okuyabildiği ayrı bir dosyada duruyor (`ar9271.passwords`), önceki sürümler ağ dosyasını okumaya devam edebiliyor.
  - IPv6 (0.6.0, gerçek macOS'ta sahte modemle geçti: adres, varsayılan yol, 60 MB indirme; donanımda henüz denenmedi):
    - IPv4 hazır olduktan sonra `AUTOMATIC-V6` ile açılıyor; olmazsa IPv4 etkilenmiyor. Yalnızca IPv6 veren ağlar desteklenmiyor.
    - IPv6'da NAT yok: modem süzmüyorsa Mac'e dışarıdan doğrudan ulaşılabilir. Port taraması IPv6 adresini de kapsamalı.
  - Yetkili kısmın incelemesi, 2. tur (0.6.1, WPA3 ve IPv6 eklendikten sonra). Root yetkisi kaptıracak bir açık bulunmadı. Düzeltilenler:
    - Günlük olduğu gibi terminale basılıyordu. Ele geçirilmiş bir sürücü oraya terminali yönlendiren gizli karakterler yazabilirdi; artık ayıklanıyor.
    - Günlüğün boyu yalnızca açılışta denetleniyordu, çalışırken diski doldurabilirdi. Artık dakikada bir.
    - Yazma sırasında elektrik kesilirse `.new` uzantılı bir kopya, içinde anahtarla, kaldırmadan sonra da kalabilirdi.
    - Sürücü artık aynı kullanıcıyla çalışan başka süreçlere sinyal yollayamıyor.
    - IPv6 vermeyen ağlarda 5 saniyede bir yapılan arama seyrekleştirildi.
  - Günlükte artık tarih ve saat var, Mac'in uyuduğu da yazılıyor. IPv6 donanımda çalıştı; hız 81,3 / 50,5 Mbps (01.01.2027). Bir kez "neden 6" ile kopma görüldü, 2 saniyede geri geldi, nedeni henüz bilinmiyor.
  - Saldırı benzetimi (0.6.2). Havadan deneme için ikinci bir Wi-Fi cihazı yok, bu yüzden saldırılar sahte erişim noktasıyla doğrudan sürücünün koduna yapılıyor (`station.rs` testleri): KRACK (el sıkışma ve veri tekrarı), FragAttacks (parça, birleşik çerçeve, şifresiz çerçeve), sahte ilk mesaj, sahte "bağlantıyı kes", sahte sıra numaraları, bozulmuş 240.000 çerçeve ve bozulmuş el sıkışmalar.
    - Bulunan: WPA2'de tek bir sahte çerçeve sıra numarasını ileri sarabiliyordu, ardından gelen gerçek çerçeveler eski sayılıp atılıyordu. Veri sızdırmıyordu ama bağlantıyı bir süre donduruyordu. Artık önce çerçevenin gerçekliği denetleniyor, sıraya sonra giriyor. Şifresiz ağda bu mümkün değil.
    - Kalan: WPA2'de sahte "bağlantıyı kes" işe yarar (standardın eksiği), sürücü yeniden bağlanır. Gerçek havada deneme yapılmadı.
  - Port taraması (01.01.2027, aynı ağdaki başka bir bilgisayardan): 65.535 TCP kapısının hepsi süzülüyor, sürücünün açtığı bir kapı yok.
  - Bağımsız inceleme (0.6.2 üzerinde, başka bir şirketin modeli, yalnızca kod okuyarak). Kanıtlanmış bir sızma yolu bulmadı, beş iyileştirme önerdi. 0.7.0'da yapılanlar:
    - Sürücü artık bütün kayıtlı ağların anahtarını almıyor. Önce yalnızca ad ve şifreleme türünü görüyor, bulduğu tek ağın anahtarını servis ondan sonra veriyor.
    - Havadan geleni işleyen hiçbir kod artık macOS'ta sandbox dışında çalışmıyor. İlk kurulum da ağ seçimini servise bırakıyor; kurulumsuz `connect` ve macOS'taki `test` kaldırıldı.
    - Ağ kaydedilemezse ya da silinemezse artık açıkça söyleniyor, kaldırma da geride kalan dosyaları bildiriyor.
    - Yapılmayan: parolaları sistem anahtar zincirine taşımak. Onun anahtarı da aynı diskte, root'un okuyabildiği bir dosyada duruyor; şu anki dosyadan daha fazla korumaz.
    - Açık: güncellemelerin GitHub'dan bağımsız bir anahtarla imzalanması.
  - Parola ve karekod (0.8.0): `ar9271 share` ya da menüden. Yalnızca bağlı olunan ağı gösterir ve bu Mac'in parolasını ister; servisin soketi bunun için yeterli değil, çünkü onu yöneticinin her programı açabilir. Ayrı bir ekranda gösterilir, pencerede iz bırakmaz.
    - Bunun için WPA2 parolası da artık saklanıyor (önceden yalnızca ondan türetilen anahtar), yalnızca root'un okuyabildiği dosyada. Sürücüye verilmiyor. Eski sürümle eklenen ağların parolası bir kez soruluyor.
  - Bilinen kalan riskler: güncellemenin güvenliği GitHub hesabına bağlı (HTTPS ve SHA-256 var, ayrı bir imza yok). Kullanıcı hesabında çalışan kötü bir program `sudo` parolasını her programda olduğu gibi burada da kandırarak alabilir. Sürücü, bağlanacağı ağı seçebilmek için kayıtlı ağların anahtarlarının hepsini alıyor.
- **Aşama 7: geçti (31.12.2026).** Mac yeniden başlayınca kendiliğinden bağlanıyor. `ar9271 install` ve `ar9271 uninstall`.
  - Komutlar: `scan`, `connect`, `disconnect`, `status`, `forget`. Hizmetle yalnızca yöneticilerin açabildiği bir soket üzerinden konuşuyorlar. Birden çok ağ kaydedilebiliyor. Bağlıyken tarama bağlantıyı koparmadan yapılıyor (donanımda henüz denenmedi).
  - macOS açılış sırasında `ipconfig set` ile kurulan servisi siliyor ve arabirimi kapatıyor (`flags=8802`). Program bunu izliyor, 10-15 saniyede yeniden açıp ayarlıyor. Yeniden başlatmayla doğrulandı.
  - launchd `daemon`u root olarak başlatıyor; sürücü `nobody` kullanıcısıyla çalışıyor. Adaptör ya da ağ yoksa bekliyor, 4 başarısız denemeden sonra Mac'e kendi kartını geri veriyor.
  - Wi-Fi anahtarı yalnızca root'un okuyabildiği bir dosyada. System Anahtar Zinciri denendi: `security` programına güvenmesi gerektiği için her kullanıcı okuyabiliyordu.
- Aşama 4 yığını Linux'un ağ yığınına karşı sanal ağ kartıyla denendi: DHCP, ping, DNS, HTTP; %0, %1 ve %5 paket kaybıyla.
- **Aşama 5: yazıldı, gerçek macOS'ta sahte modemle geçti, adaptörle çalışıyor (31.12.2026).** `ar9271 connect` artık ağı macOS'a veriyor (Aşama 3'ün 10 dakikalık denemesinin yerine).
  - `feth` çifti: birini macOS kullanıyor, diğeri BPF ile okunup yazılıyor. Adresi macOS'un kendi DHCP istemcisi alıyor (`ipconfig set`). Varsayılan yol için servise geçici `PrimaryRank First` veriliyor.
  - Yetki ayrımı: sürücü normal kullanıcıyla çalışıyor. Yalnızca `helper.rs` root; arabirimi kuruyor, çerçeve taşıyor, sürücü kapanınca ya da çökünce her şeyi geri alıyor.
  - `cli/tests/bridge.rs` bunu GitHub'ın macOS 15 makinesinde deniyor: adres, DNS, varsayılan yol, 60 MB indirme (yaklaşık 100 Mbps), ping, temizlik, Control+C, sürücünün öldürülmesi.
  - Safari'de speedtest: 35 Mbps indirme, 15 Mbps yükleme; 5 dakika video ve gezinmede 2 kopma (31.12.2026).
  - Dahili Wi-Fi kartı açıkken alıcı birkaç saniye sağır kalıyordu (8800 pakette 129 cevapsız), kapalıyken görülmedi (285 bin pakette 3). Bağlıyken artık kapatılıyor, sonra geri açılıyor. Mac çökerse kapalı kalabilir, menüden açılır.
  - "WLAN TX: transfer was cancelled" kopması: uzunluğu 512'nin katı olan aktarımı bitiren boş USB paketi adaptörü kilitliyordu. 4 bayt dolgudan sonra görülmedi.
  - Gecikme: modem 4 ms, 1.1.1.1 66 ms.
  - 1 saniye sessizlikte telsiz, ağdan ayrılmadan yeniden başlatılıyor. Sorun anında sayaçlar ve registerlar günlüğe yazılıyor.
  - Bağlantı koparsa kendisi yeniden bağlanıyor.
  - `ipconfig set` Apple'ın yalnızca deneme için önerdiği bir komut.
- `-v` günlüğü artık ekrana değil, bulunulan klasördeki `ar9271.log` dosyasına yazıyor.

## Aşama 3 nasıl doğrulandı
- Gönderme gücü: OpenBSD'nin C kodu ile aynı sahte çipte karşılaştırıldı, 14 kanalın hepsinde register değerleri aynı. OpenBSD'nin üst ölçüm noktası yerine alttakini okuyan hatası karşılaştırmada düzeltildi (Linux doğrusunu yapıyor).
- Güç 16 dBm ile sınırlı: 4 dBi antenle 20 dBm EIRP. Kazanç tablosu Linux'un yeni sürümü.
- CCMP: IEEE 802.11 test vektörü. WPA2 anahtarları: Python ile ayrıca hesaplandı. Bağlanma, kayıp çerçeve, tekrar saldırısı, yanlış cevaplar: sahte erişim noktasıyla test ediliyor.
- Desteklenmeyenler: gizli ağ, WEP, TKIP, kurumsal giriş.

## Aşama 2 nasıl doğrulandı
- OpenBSD'nin C kodu ile bu kod aynı sahte çipte çalıştırıldı, register yazmaları karşılaştırıldı: açılış ve kanal değiştirmede 914 yazmadan 3'ü farklı.
  - `0x985c` ve `0x9924`: OpenBSD burada 5 GHz değerlerini yazıyor, burada Linux'un 2.4 GHz değerleri var.
  - `0x8344`: OpenBSD okuduğu değeri aynen geri yazıyor, gereksiz.
- Dinleme tabloları OpenBSD ve Linux'ta birebir aynı.
- Eksik: EEPROM'da parazit frekansı yazan adaptörler için önlem (uyarı veriyor).

## Donanımda görülenler
- Açılış ROM'unda `bcdDevice = 0x0108`, 1.4.0 firmware çalışırken `0xffff`.
- REG uçları (0x83, 0x04) Interrupt, 64 bayt. WLAN uçları (0x01, 0x82) Bulk, 512 bayt.
- macOS sürücüsüz aygıtı kendiliğinden yapılandırmıyor; `claim_interface` "interface not found" veriyor. Aygıt yine de bir yapılandırma bildirebiliyor, o cevaba güvenilmez. Kod artık arabirim yoksa yapılandırmayı kendisi seçiyor (macOS'ta doğrulandı).

## Kaynaklardan doğrulananlar
- Yükleme `0x30`, 4096 bayt, `0x501000`; bitirme `0x31`, `0x903000`; uç noktalar 1/2/3/4 (Linux `hif_usb.h`, OpenBSD `if_athn_usb.c`).
- Firmware: `htc_9271-1.4.0.fw`, 51008 bayt, SHA-256 `78f7d592a95b419a02fde7440f30c606fc31a871cf0ce150ced40d4857173eb0`.
- Firmware çalışırken canlı aygıt tanımlayıcısında `bcdDevice = 0xffff` (firmware kaynağı `bGet_descriptor_patch`). Eski firmware böyle tanınıyor.
- Sıfırlama: WMI register yazma SoC adreslerini de kabul ediyor (`ath_hal_reg_write_filter`). `RST_STATUS=0`, sonra watchdog ateşleniyor; ROM soğuk açılış yapıyor. Donanımda doğrulandı: cihaz USB'den ayrılıyor, yaklaşık 1 saniyede dönüyor.
- REG OUT'ta 64 baytın tam katı olan komut bitmiş sayılmıyor (`usb_reg_out_patch`). Kod bu boyda komut göndermiyor.
- OpenBSD'de `ar9271reg.h` yok; AR9271 değerleri `ar9285*`, `athnreg.h` ve `ar5008*` içinde aranacak.

## Denenip işe yaramayanlar
- Zadig'den önce `probe`: cihaz bulunamadı. Windows sürücüsüz cihazı programlara göstermiyor.
- `0xffffffff` ile sıfırlama (Linux'un yolu): ROM geri geliyor ve EP0 çalışıyor, ama cihaz USB'den ayrılmıyor. Sonraki firmware'de REG IN/OUT "stalled" veriyor, READY gelmiyor. Kaynağa göre firmware USB tamponlarını siliyor, ROM da uçları ancak SET_CONFIGURATION/SET_INTERFACE gelince kuruyor.
