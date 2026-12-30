# Plan

| Aşama | İş | Geçme şartı |
|---|---|---|
| 0 | Firmware yükle, READY al. Windows, hemen ardından Mac | READY ve credit okundu |
| 1 | Servisleri bağla, register, EEPROM | MAC her seferinde aynı |
| 2 | Çip ayarı, kanal, dinleme | `scan` ağları listeliyor |
| 3 | Bağlanma, WPA2, yazılım CCMP | 10 dakika kopmuyor |
| 4 | DHCP, ping, indirme (programın içinde) | %0 kayıp, en az 5 Mbps |
| 5 | macOS `feth` köprüsü | Safari, en az 5 Mbps |
| 6 | 802.11n, A-MPDU | Hedef 20 Mbps ve üstü |
| 7 | Açılışta çalışma, toparlanma, kaldırma | Kendi kendine bağlanıyor |

## En riskli üç nokta
1. **macOS'un USB izni.** Mac cihazı ayarlanmamış bırakabilir ya da erişimi reddedebilir. Bu yüzden Aşama 0 hemen Mac'te de denenecek.
2. **Telsizin açılması (Aşama 2).** Yüzlerce register doğru sırayla yazılmalı; yanlışta çip hata vermez, sadece sağır kalır. Önlem: OpenBSD sırasını izlemek, Linux ile karşılaştırmak.
3. **`feth` yolu (Aşama 5).** Apple bunu belgelemiyor. ZeroTier kullanıyor, ama hedef macOS sürümünde kendimiz denemeden emin olamayız.
