# ar9271

[![macOS build](https://github.com/Protkan1/ar9271/actions/workflows/macos.yml/badge.svg?branch=main)](https://github.com/Protkan1/ar9271/actions)

**macOS için Rust ile yazılmış, kullanıcı alanında çalışan bir Wi-Fi sürücüsü.** TP-Link TL-WN722N v1 gibi Atheros AR9271 çipli USB adaptörleri, onlar için sürücüsü olmayan macOS 14'te çalıştırır.

Çekirdek eklentisi yoktur. Sıradan bir program çiple USB üzerinden konuşur ve bir Wi-Fi sürücüsünün işini kendisi yapar: firmware'i yükler, telsizi ayarlar, ağa bağlanır, şifrelemeyi ve 802.11n'i yürütür. macOS sonucu bir Ethernet kartı olarak görür, bu yüzden Safari ve diğer bütün uygulamalar olduğu gibi çalışır.

[English](README.md) | **Türkçe** | [Web sitesi](https://protkan1.github.io/ar9271/)

<img src="docs/menu.png" width="489" alt="Terminal'deki menü: durum, kayıtlı ağlar ve dokuz seçenek">

*Resimdeki ağ adı ve adres örnektir.*

## Neler yapar?

- WPA2, WPA3-Personal ve şifresiz ağlara bağlanır, Mac açılınca kendiliğinden bağlanır
- 40 MHz kanal genişliği ve iki yönde paket birleştirme ile 802.11n kullanır
- IPv4 ve IPv6 çalışır, ikisini de macOS'un kendisi ayarlar
- Terminal'de bir menüsü, tek tek komutları ve menü çubuğunda bir simgesi vardır
- Bağlı olunan ağın parolasını ve karekodunu gösterir, telefonu bağlamak kolaylaşır
- Yalnızca siz isteyince buradaki sürümlerden güncellenir, önceki sürüme dönebilir

## Hız

2,4 GHz ağı olan bir ev modeminde ölçüldü:

| Sürücünün hali | İndirme | Yükleme |
|---|---|---|
| Çalışan ilk bağlantı | 0,7 Mbps | – |
| Birleştirilmiş paketleri alabiliyor | 40 Mbps | – |
| 40 MHz ve birleştirilmiş paket gönderme | **76–83 Mbps** | **50 Mbps** |

## Nasıl çalışır?

```mermaid
flowchart TB
    subgraph user["Oturum açan kullanıcı"]
        ui["Menü, komutlar,<br/>menü çubuğu simgesi"]
    end
    subgraph root["root"]
        service["Servis<br/>kayıtlı ağlar, sanal arabirim"]
    end
    subgraph nobody["nobody, sandbox içinde"]
        driver["Sürücü<br/>802.11n, WPA2/WPA3, şifreleme"]
    end
    apps["Safari ve diğer uygulamalar"] <--> macos["macOS ağ katmanı"]
    macos <-->|"feth, sanal bir Ethernet kablosu"| service
    ui <-->|"Unix soketi, yalnızca yöneticiler"| service
    service <-->|"Ethernet çerçeveleri"| driver
    driver <-->|"USB"| adapter["AR9271 adaptör<br/>ve firmware'i"]
    adapter <-->|"2,4 GHz"| router["Wi-Fi modem"]
```

| Katman | Dosyalar |
|---|---|
| USB, firmware yükleme, çip registerları | `usb.rs`, `firmware.rs`, `htc.rs`, `chip.rs`, `eeprom.rs` |
| Telsiz: kanallar, güç, kalibrasyon | `radio.rs`, `power.rs`, `tables.rs` |
| 802.11 çerçeveleri, birleştirme, sıralama | `rx.rs`, `tx.rs`, `reorder.rs`, `station.rs` |
| WPA2, WPA3, çerçeve şifreleme | `wpa.rs`, `sae.rs`, `ccmp.rs`, `bip.rs` |
| macOS köprüsü, servis, güncelleme | `cli/src/` |

### Anlatmaya değer sorunlar

- **Hiç paket kaybı yok ama hız yalnızca 0,7 Mbps.** Her çerçeve ulaşıyordu, modem yine de yavaştı. Aynı modemde Linux sürücüsünün USB trafiği kaydedilince neden ortaya çıktı: bu modem tek tek yolladığı çerçevelerde 1 ya da 6 Mbps kullanıyor, yüksek hızları yalnızca birleştirilmiş olanlara ayırıyor. Bu sürücü ise birleştirmeyi reddediyordu. Kabul edip gelenleri sıraya dizince hız 40 Mbps oldu.
- **Adaptörü donduran aktarımlar.** Uzunluğu 512 baytın katı olan bir USB aktarımı boş bir paketle biter, adaptör de o pakette takılıyordu. Dört baytlık dolgu bu uzunluğu önlüyor.
- **Tek bir sahte çerçeve bağlantıyı dondurabiliyordu.** Saldırı benzetimleri, sahte bir çerçevenin sıra numarasını ileri sarabildiğini ve gerçek çerçevelerin eski sayıldığını gösterdi. Artık bir çerçeve önce gerçek olduğunu kanıtlıyor, sıraya sonra giriyor. Bunu bir test koruyor.

## Güvenlik

Havadan geleni işleyen kod en çok tehlikeye açık olan kısımdır, bu yüzden en az yetki ondadır.

- **Ayrı süreçler.** Sürücü, `nobody` kullanıcısıyla ve sandbox içinde çalışır. Kendi başına ağ kullanamaz, kullanıcıların dosyalarını göremez, program başlatamaz, dosya yazamaz. Yalnızca servis root'tur, o da sürücüye güvenmez.
- **Az sır.** Sürücü önce kayıtlı ağların yalnızca adını ve güvenlik türünü öğrenir. Sonra tek bir ağın, bulduğu ağın anahtarını alır. Anahtarlar kullanıldıktan sonra bellekten silinir.
- **Zayıfa düşmez.** WPA3 ile kaydedilen ağa WPA2 ile bağlanmaz. Şifresiz bir ağ, aynı adlı şifreli ağın yerine geçemez.
- **Saklanan parolalar** yalnızca root'un okuyabildiği bir dosyadadır. Dosyanın kendisi şifreli değildir, bu yüzden FileVault'u açın. Parolayı göstermek için Mac'in parolası istenir.
- **Saldırı benzetimleri** her derlemede sahte bir erişim noktasıyla çalışır: KRACK, FragAttacks, sahte el sıkışmalar, sahte bağlantı kesmeler, sahte sıra numaraları ve bozulmuş 240.000 çerçeve.
- **İncelemeler.** Root yetkili kısım iki kez incelendi, kodun tamamını da ikinci bir yapay zekâ modeli bağımsız olarak inceledi. Bulduklarından ikisi dışında hepsi giderildi: imzalı güncelleme henüz yapılmadı, parolaları sistem anahtar zincirine taşımak ise daha fazla koruma sağlamayacaktı.

## Testler

Her değişiklikte yaklaşık 90 test çalışır. Şifreleme, IEEE 802.11 standardındaki örnek değerlerle denetlenir. Register yazmaları, aynı sahte çipte çalışan OpenBSD sürücüsüyle karşılaştırıldı. GitHub Actions'taki gerçek bir macOS makinesinde köprü, sahte bir modemle denenir: adres, DNS, IPv6, 60 MB indirme, sürücünün çökmesi, kurma ve kaldırma. Kullanılan kütüphanelerde bilinen bir güvenlik açığı varsa sürüm yayımlanmaz.

## Bilinen eksikler

- Gerçek donanımda bir adaptör, macOS 14'lü bir Intel bilgisayar ve iki WPA2 erişim noktasıyla denendi. Şifresiz ağlar ve WPA3 yalnızca sahte erişim noktasıyla test edildi, saldırılar da havadan denenmedi.
- Sistem Bütünlüğü Koruması (SIP) tamamen açıkken henüz denenmedi.
- Yalnızca 2,4 GHz, çünkü çipte 5 GHz yok. Gizli ağlar, WEP, TKIP ve kurumsal giriş (802.1X) desteklenmiyor.
- Adaptör bağlıyken Mac'in dahili Wi-Fi'ı kapatılır, çünkü alıcıyı bozuyordu. Sonra yeniden açılır.
- Apple'ın kalıcı kullanım için sunmadığı `feth` ve `ipconfig set` üzerine kuruludur. Gelecekteki bir macOS bunları bozabilir.
- Güncellemeler HTTPS ve SHA-256 ile denetlenir ama henüz ayrı bir imzaları yok. Güvenlikleri bu GitHub hesabına bağlıdır.

## Kurulum

macOS 14'lü bir Intel Mac, adaptör ve indirmek için başka bir bağlantı gerekir. Program Apple tarafından imzalı değildir.

```sh
curl -LO https://github.com/Protkan1/ar9271/releases/latest/download/ar9271-macos-x86_64.tar.gz
curl -LO https://github.com/Protkan1/ar9271/releases/latest/download/ar9271-macos-x86_64.tar.gz.sha256
shasum -a 256 -c ar9271-macos-x86_64.tar.gz.sha256
tar -xzf ar9271-macos-x86_64.tar.gz
./ar9271 install
```

Bundan sonra `ar9271` menüyü açar, `ar9271 help` komutları listeler. `ar9271 uninstall` programı, ayarlarını ve kayıtlı ağları siler.

Kendiniz derlemek için Rust'ı kurup `cargo build --release` çalıştırın.

Geliştirme notları: [ILERLEME.md](ILERLEME.md), [PLAN.md](PLAN.md).

## Lisans ve teşekkür

Üzerine kurulduğu kaynaklar gibi [ISC](LICENSE) lisanslıdır. Firmware'in [kendi lisansı](ar9271-core/firmware/LICENCE.open-ath9k-htc-firmware) vardır.

Bu sürücü başkalarının emeği olmadan var olamazdı: Damien Bergamini ve Stefan Sperling'in yazdığı **OpenBSD** `athn` sürücüsü, **Linux'un** `ath9k` sürücüsü ve [firmware'in](https://github.com/qca/open-ath9k-htc-firmware) kaynağını açan Qualcomm Atheros.

Bir yapay zekâ yardımcısı olan Claude ile birlikte geliştirildi. Gerçek donanımdaki bütün denemeler elle yapıldı.
