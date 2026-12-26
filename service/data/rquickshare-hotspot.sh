#!/bin/bash
# Opens a Wi-Fi Direct network for a Quick Share transfer, beside the Wi-Fi
# network in use, and closes it. Run as root by rquickshare-hotspot@.service;
# the instance is the user who may read the password.
set -euo pipefail

readonly dir=/run/rquickshare-hotspot ip=192.168.49.1 port=8773
readonly action=$1 user=$2

wpa() { wpa_cli -s "$dir" -p /run/wpa_supplicant -i "$@"; }

rules() {
    iptables "$1" INPUT -i "$2" -p udp --dport 67 -j ACCEPT
    iptables "$1" INPUT -i "$2" -d "$ip" -p tcp --dport "$port" -j ACCEPT
}

group() { iw dev | awk '$1 == "Interface" { i = $2 } $1 == "type" && $2 == "P2P-GO" && i ~ /^p2p-/ { print i; exit }'; }

close() {
    local go
    go=$(cat "$dir/interface" 2>/dev/null || group)
    [ ! -s "$dir/dnsmasq.pid" ] || kill "$(cat "$dir/dnsmasq.pid")" 2>/dev/null || true
    if [ -n "$go" ]; then
        while rules -D "$go" 2>/dev/null; do :; done
        wpa "$go" p2p_group_remove "$go" >/dev/null 2>&1 || true
    fi
    rm -f "$dir"/{network,interface,leases,dnsmasq.pid}
}

open() {
    local device wlan used freq go= ssid passphrase
    id -u "$user" >/dev/null
    device=$(cd /run/wpa_supplicant && ls -d p2p-dev-* | head -n 1)
    wlan=${device#p2p-dev-}
    # On the channel in use if it is in the 2.4 GHz band, which every phone has.
    # The others may need a radar watch, or be closed to phones here.
    used=$(iw dev "$wlan" link | awk '$1 == "freq:" { print int($2) }')
    freq=2437
    if [ -n "$used" ] && [ "$used" -ge 2412 ] && [ "$used" -le 2472 ]; then freq=$used; fi

    [ "$(wpa "$device" p2p_group_add "freq=$freq")" = OK ]
    for _ in {1..50}; do
        go=$(group)
        [ -z "$go" ] || ! wpa "$go" status 2>/dev/null | grep -qx wpa_state=COMPLETED || break
        sleep 0.1
    done
    [ -n "$go" ]
    echo "$go" > "$dir/interface"
    ssid=$(wpa "$go" status | sed -n 's/^ssid=//p')
    passphrase=$(wpa "$go" p2p_get_passphrase)
    [ -n "$ssid" ] && [ "${#passphrase}" -ge 8 ]

    ip addr replace "$ip/24" dev "$go"
    rules -I "$go"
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
