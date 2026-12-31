#!/bin/bash
# Records what Linux's own driver does with the adapter, from firmware upload
# to a short download, so that it can be compared with this driver.
#
# The recording contains the network's name and the WPA2 handshake.
# Keep it private: never add it to this repository.
set -u

[ "$(id -u)" = 0 ] || { echo "Başına sudo yazın: sudo bash $0"; exit 1; }
home=$(getent passwd "${SUDO_USER:-root}" | cut -d: -f6)
out=$(mktemp -d)
name=ar9271-linux.tar.gz
url=http://cachefly.cachefly.net/100mb.test

adapter() {
    local d
    for d in /sys/bus/usb/devices/*; do
        [ "$(cat "$d/idVendor" 2>/dev/null)" = 0cf3 ] || continue
        [ "$(cat "$d/idProduct" 2>/dev/null)" = 9271 ] || continue
        echo "$d"
        return
    done
}

interface() {
    local n
    for n in /sys/class/net/*; do
        [ "$(basename "$(readlink -f "$n/device/driver" 2>/dev/null)")" = ath9k_htc ] || continue
        basename "$n"
        return
    done
}

device=$(adapter)
[ -n "$device" ] || { echo "HATA: adaptör bulunamadı, takılı mı?"; exit 1; }
bus=$(cat "$device/busnum")

if ! command -v tcpdump >/dev/null; then
    echo "tcpdump kuruluyor..."
    dnf install -y -q tcpdump || { echo "HATA: tcpdump kurulamadı"; exit 1; }
fi
modprobe usbmon || { echo "HATA: usbmon yüklenemedi"; exit 1; }

echo "1/4 Kayıt başlıyor (USB yolu $bus)"
modprobe -r ath9k_htc
tcpdump -i "usbmon$bus" -Z root -B 16384 -s 1000 -w "$out/usb.pcap" 2>"$out/tcpdump.txt" &
recorder=$!
trap 'kill "$recorder" 2>/dev/null' EXIT
sleep 2
kill -0 "$recorder" 2>/dev/null || { echo "HATA: kayıt başlamadı"; cat "$out/tcpdump.txt"; exit 1; }
modprobe ath9k_htc

echo "2/4 Ağa bağlanın: sağ alttaki Wi-Fi simgesi (2 dakika bekliyorum)"
card=
for _ in $(seq 120); do
    card=$(interface)
    if [ -n "$card" ] && iw dev "$card" link | grep -q '^Connected' &&
        ip -4 addr show dev "$card" | grep -q 'inet '; then
        break
    fi
    card=
    sleep 1
done
[ -n "$card" ] || { echo "HATA: bağlantı kurulmadı"; exit 1; }

echo "3/4 Hız ölçülüyor"
sleep 5
speed=$(curl --interface "$card" -s -o /dev/null -m 4 -w '%{speed_download}' "$url")
{
    uname -r
    iw dev "$card" info
    iw dev "$card" link
    iw dev "$card" station dump
    iw phy "$(cat "/sys/class/net/$card/phy80211/name")" info
} >"$out/durum.txt" 2>&1
debug=/sys/kernel/debug/ieee80211/$(cat "/sys/class/net/$card/phy80211/name")/ath9k_htc
for f in "$debug"/*; do
    [ -r "$f" ] && { echo "== $(basename "$f")"; timeout 2 head -c 20000 "$f"; } >>"$out/debug.txt" 2>&1
done
sleep 1
kill -INT "$recorder"
wait "$recorder"
trap - EXIT

echo "4/4 Paketleniyor"
tar -czf "$home/$name" -C "$out" . && rm -r "$out"
chown "${SUDO_USER:-root}" "$home/$name"
echo
awk -v s="$speed" 'BEGIN { printf "Hız: %.1f Mbps\n", s * 8 / 1000000 }'
ls -lh "$home/$name"
echo "TAMAM"
