# İlerleme

## Durum
- **Aşama 0 ve 1: Windows'ta ve macOS'ta geçti (30.12.2026).** Üç soğuk açılışta aynı EEPROM ve MAC okundu. macOS `sudo` istemiyor.
- **Aşama 2: macOS'ta geçti (30.12.2026).** `ar9271 scan` telsizi açıyor, 1-13. kanalları dinleyip ağları listeliyor.
- **Aşama 3: macOS'ta geçti (30.12.2026).** `ar9271 connect` 10 dakika bağlı kaldı: 29 çerçevenin 29'u onaylandı, beacon'ların %99,6'sı duyuldu, grup anahtarı yenilendi. 23 DHCP isteğinden 2'si cevapsız kaldı, nedeni bilinmiyor. Parola terminalde soruluyor, ekrana ve günlüğe yazılmıyor.
- **Aşama 4: macOS'ta denendi, hız dışında geçti (30.12.2026).** Modeme 100 pingde %0 kayıp (4,3 ms), internete 50 pingde %0 kayıp, HTTP indirme çalıştı ama 0,6 Mbps (hedef 5).
  - Gönderme temiz: 911/911 onaylı, çoğu 54 Mbps. USB akışında kopma yok.
  - İlk tahmin (alma tarafında paket kaybı) yanlıştı: CCMP paket numaralarında hiç boşluk yok, firmware'de taşma yok.
  - Asıl neden: modem bize yalnızca 1 Mbps ile yolluyor (543 sağlam, 1 bozuk; daha hızlısını denemiyor bile).
  - Alıcı sağlam: ağdaki başka karelerden 24 Mbps ile gelen 67'nin 67'si temiz (IQ kalibrasyonu yapılmadan).
  - IQ kalibrasyonu eklendi (hesap OpenBSD'nin C fonksiyonuyla aynı), hızı düzeltmedi. Sonrasında 24 Mbps'de 61 karenin 14'ü bozuktu; kalibrasyondan mı, bilinmiyor. Şimdilik kapalı.
  - **Neden bulundu (31.12.2026):** aynı adaptör aynı modemde Linux'la 57 Mbps veriyor. `tools/kayit.sh` ile Linux'un USB trafiği kaydedildi: modem tekil çerçeveleri 1 ya da 6 Mbps ile yolluyor, hızlı olanların hepsi toplu gönderim (A-MPDU). Bu sürücü toplu gönderim teklifini (ADDBA) reddediyordu.
  - Toplu gönderim artık kabul ediliyor, sırası karışan çerçeveler `reorder.rs` ile diziliyor. Donanımda henüz denenmedi.
  - Başka bir erişim noktasında (tekil çerçeveleri de hızlı yollayan) eski haliyle 9,1-13,0 Mbps, %0 ping kaybı.
  - Sonraya kalan: 40 MHz, gönderirken toplu gönderim.
- Aşama 4 yığını Linux'un ağ yığınına karşı sanal ağ kartıyla denendi: DHCP, ping, DNS, HTTP; %0, %1 ve %5 paket kaybıyla.
- `-v` günlüğü artık ekrana değil, bulunulan klasördeki `ar9271.log` dosyasına yazıyor.

## Aşama 3 nasıl doğrulandı
- Gönderme gücü: OpenBSD'nin C kodu ile aynı sahte çipte karşılaştırıldı, 14 kanalın hepsinde register değerleri aynı. OpenBSD'nin üst ölçüm noktası yerine alttakini okuyan hatası karşılaştırmada düzeltildi (Linux doğrusunu yapıyor).
- Güç 16 dBm ile sınırlı: 4 dBi antenle 20 dBm EIRP. Kazanç tablosu Linux'un yeni sürümü.
- CCMP: IEEE 802.11 test vektörü. WPA2 anahtarları: Python ile ayrıca hesaplandı. Bağlanma, kayıp çerçeve, tekrar saldırısı, yanlış cevaplar: sahte erişim noktasıyla test ediliyor.
- Desteklenmeyenler: gizli ağ, WPA3, TKIP, 802.11n (Aşama 6).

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
