# Plan

| Aşama | İş | Geçme şartı |
|---|---|---|
| 0 | Firmware yükle, READY al. Windows, hemen ardından Mac | READY ve credit okundu |
| 1 | Servisleri bağla, register, EEPROM | MAC her seferinde aynı |
| 2 | Çip ayarı, kanal, dinleme | `scan` ağları listeliyor |
| 3 | Bağlanma, WPA2, yazılım CCMP | 10 dakika kopmuyor |
| 4 | DHCP, ping, indirme (programın içinde) | %0 kayıp, en az 10 Mbps |
| 5 | macOS `feth` köprüsü | Safari, en az 10 Mbps |
| 6 | 802.11n, A-MPDU | Hedef 20 Mbps ve üstü |
| 7 | Açılışta çalışma, toparlanma, kaldırma | Kendi kendine bağlanıyor |

## Güvenlik kapısı
Sürücü bitip düzgün çalıştıktan sonra, en son yapılacak. **Dördü de tamamlanmadan bu sürücüyle günlük kullanım ve hesap girişi yok.**
- [ ] Kendi ağında Kali ile port taraması ve Wi-Fi saldırı testleri (KRACK, FragAttacks, sahte çerçeveler)
- [ ] Yönetici yetkisiyle çalışan kısmın ayrıca incelenmesi; Wi-Fi anahtarının yetkisiz okunamadığının denetlenmesi (Anahtar Zinciri denendi, dosyadan daha zayıf çıktı)
- [ ] Başka bir yapay zekâ modelinin bağımsız incelemesi; her bulgu kodda ve testle doğrulanacak
- [ ] macOS'ta hangi korumaların kapalı olduğunun kontrolü

Kapıdan önce kodda düzeltilecekler:
- [ ] Parola ve anahtarları kullanımdan sonra bellekten silmek
- [ ] `heapless` 0.8 için yayımlanmış güvenlik uyarıları: `smoltcp` güncellenecek
- [ ] GitHub Actions adımlarını tam sürüme (commit) kilitlemek

## En riskli üç nokta
1. **macOS'un USB izni.** Mac cihazı ayarlanmamış bırakabilir ya da erişimi reddedebilir. Bu yüzden Aşama 0 hemen Mac'te de denenecek.
2. **Telsizin açılması (Aşama 2).** Yüzlerce register doğru sırayla yazılmalı; yanlışta çip hata vermez, sadece sağır kalır. Önlem: OpenBSD sırasını izlemek, Linux ile karşılaştırmak.
3. **`feth` yolu (Aşama 5).** Apple bunu belgelemiyor. ZeroTier kullanıyor, ama hedef macOS sürümünde kendimiz denemeden emin olamayız.
