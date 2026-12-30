# İlerleme

## Durum
- **Aşama 0: Windows'ta geçti (30.12.2026).** READY: credits=33, credit_size=320, max_endpoints=22. macOS'ta ilk deneme: aygıt izinsiz açılıyor, ama arabirim yok (aşağıda).
- **Aşama 1: Windows'ta geçti (30.12.2026).** Üç soğuk açılışta aynı EEPROM ve MAC okundu; sağlama doğru, çip AR9271 rev 1. 15 birim testi geçiyor.
- Sırada: Aşama 0-1'in Mac'te denenmesi, sonra Aşama 2.

## Donanımda görülenler
- Açılış ROM'unda `bcdDevice = 0x0108`, 1.4.0 firmware çalışırken `0xffff`.
- REG uçları (0x83, 0x04) Interrupt, 64 bayt. WLAN uçları (0x01, 0x82) Bulk, 512 bayt.
- macOS sürücüsüz aygıtı kendiliğinden yapılandırmıyor; `claim_interface` "interface not found" veriyor. Aygıt yine de bir yapılandırma bildirebiliyor, o cevaba güvenilmez. Kod artık arabirim yoksa yapılandırmayı kendisi seçiyor (donanımda doğrulanacak).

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
