#!/bin/bash
# Opens a Wi-Fi Direct network for a Quick Share transfer, beside the Wi-Fi
# network in use, and closes it. Run as root by rquickshare-hotspot@.service;
# the instance is the user who may read the password.
#
# By a wpa_supplicant of its own: NetworkManager takes over each group of the
# system's, and removes those it didn't ask for.
set -euo pipefail

# NetworkManager leaves this one alone, see 90-rquickshare.conf.
readonly go=p2p-wlrqs0
readonly dir=/run/rquickshare-hotspot ip=192.168.49.1 port=8773
readonly action=$1 user=$2

rules() {
    iptables "$1" INPUT -i "$go" -p udp --dport 67 -j ACCEPT
    iptables "$1" INPUT -i "$go" -d "$ip" -p tcp --dport "$port" -j ACCEPT
}

close() {
    local pid
    for pid in "$dir"/{dnsmasq,wpa}.pid; do
        [ ! -s "$pid" ] || kill "$(cat "$pid")" 2>/dev/null || true
    done
    while rules -D 2>/dev/null; do :; done
    iw dev "$go" del 2>/dev/null || true
    rm -f "$dir"/{network,wpa.conf,leases,dnsmasq.pid,wpa.pid}
}

random() { tr -dc 'A-HJ-NP-Za-km-z2-9' < /dev/urandom | head -c "$1" || true; }

# The Wi-Fi interface in use, else any.
station() {
    local name path first=
    for path in /sys/class/net/*/phy80211; do
        name=${path%/phy80211}
        name=${name##*/}
        iw dev "$name" info | grep 'type managed' > /dev/null || continue
        if iw dev "$name" link | grep '^Connected' > /dev/null; then echo "$name"; return; fi
        first=${first:-$name}
    done
    echo "$first"
}

open() {
    local wlan used freq ssid passphrase mac
    id -u "$user" >/dev/null
    wlan=$(station)
    [ -n "$wlan" ]
    # On the channel in use if it is in the 2.4 GHz band, which every phone has.
    # The others may need a radar watch, or be closed to phones here.
    used=$(iw dev "$wlan" link | awk '$1 == "freq:" { print int($2) }')
    freq=2437
    if [ -n "$used" ] && [ "$used" -ge 2412 ] && [ "$used" -le 2472 ]; then freq=$used; fi

    iw dev "$wlan" interface add "$go" type __p2pgo
    # A random one, marked as such.
    mac=02$(od -An -N5 -tx1 /dev/urandom | tr -d ' \n')
    ip link set "$go" address "$(sed 's/../&:/g; s/:$//' <<< "$mac")"
    ssid=DIRECT-$(random 2)-$(random 4) passphrase=$(random 16)

    # The element says that it is a Wi-Fi Direct group, and who owns it: its
    # capabilities, the device's id, and its description (a computer, "PC").
    (umask 077; cat > "$dir/wpa.conf") <<EOF
ap_scan=2
p2p_disabled=1
ap_vendor_elements=dd2c506f9a090202000001030600${mac}0d1700${mac}000000010050f204000100101100025043
network={
    ssid="$ssid"
    mode=3
    frequency=$freq
    proto=RSN
    key_mgmt=WPA-PSK
    pairwise=CCMP
    group=CCMP
    psk="$passphrase"
}
EOF
    wpa_supplicant -B -D nl80211 -i "$go" -c "$dir/wpa.conf" -P "$dir/wpa.pid"
    # It has a channel once it is on the air.
    for _ in {1..50}; do
        ! iw dev "$go" info | grep channel > /dev/null || break
        sleep 0.1
    done
    iw dev "$go" info | grep channel

    ip addr replace "$ip/24" dev "$go"
    rules -I
    # Addresses only: no way to the Internet, nor names.
    dnsmasq --conf-file=/dev/null --user=root --group=root --port=0 --interface="$go" \
        --except-interface=lo --bind-interfaces --dhcp-authoritative \
        --dhcp-range=192.168.49.10,192.168.49.50,1h --dhcp-option=3 --dhcp-option=6 \
        --dhcp-leasefile="$dir/leases" --pid-file="$dir/dnsmasq.pid"

    # Renamed once complete, for the program that waits for it.
    (umask 077; printf '%s\n' "$ssid" "$passphrase" "$freq" "$ip" "$port" > "$dir/network.new")
    chown "$user" "$dir/network.new"
    mv "$dir/network.new" "$dir/network"
}

case $action in
open) close; open ;;
close) close ;;
*) exit 2 ;;
esac
