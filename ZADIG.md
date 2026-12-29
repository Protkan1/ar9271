# Zadig adımları

Zadig, Windows'un adaptörle konuşmamıza izin vermesi için WinUSB sürücüsünü kurar.

## Kurulum
1. Adaptör takılı kalsın. Zadig'i https://zadig.akeo.ie adresinden indirip aç.
2. Üstteki listeden **USB2.0 WLAN** seç. Görünmüyorsa `Options > List All Devices` işaretle.
3. **USB ID kutusunda `0CF3` `9271` yazdığını kontrol et. Başka bir şey yazıyorsa düğmeye basma.**
4. Yeşil okun sağında **WinUSB** seçili olsun.
5. **Install Driver** (ya da Replace Driver) düğmesine bas, bitmesini bekle, Zadig'i kapat.

## Geri alma
Bu adaptörde önceden sürücü yoktu; geri almak WinUSB'yi silmek demek.
1. Aygıt Yöneticisi > **Evrensel Seri Veri Yolu aygıtları** > **USB2.0 WLAN**.
2. Sağ tık > **Aygıtı kaldır** > sürücüyü de kaldırma kutusunu işaretle > Kaldır.
3. Adaptörü çıkarıp tak.
