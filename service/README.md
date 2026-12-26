# rquickshare-service

Quick Share over D-Bus, for desktop shells and other programs that have an interface of their own. It has none itself.

It serves `dev.mandre.rquickshare.Service` on the session bus, at `/dev/mandre/rquickshare/Service`, with the interface `dev.mandre.rquickshare.Share1`. D-Bus starts it when a program calls it. Nothing listens on the network until a program calls `SetVisible`, and that ends when the program stops or leaves the bus.

## Install

```bash
make
make install PREFIX=$HOME/.local   # or: sudo make install
systemctl --user daemon-reload
```

It needs the same development files as `core_lib`: `protobuf-compiler` and `libdbus-1-dev` on Debian and Ubuntu.

To receive behind a firewall, allow TCP port 8772 and mDNS (UDP port 5353):

```bash
sudo ufw allow 8772/tcp
```

When the port is in use, it takes another one.

## API

| Method | |
|---|---|
| `SetName(s name)` | The name other devices show, empty for the host's |
| `SetVisible(u seconds, s folder)` | Receive into `folder`; 0: until `Stop` |
| `Stop()` | Stop being visible. Accepted transfers go on |
| `Browse(u seconds)` | Look for devices, 120 s at most; 0: done |
| `Peers() → a(sss)` | The devices found: id, name, kind |
| `Route(s receiver) → s` | How a transfer to it would go: `network`, `hotspot` (a Wi-Fi network the receiver opens), `leaving-wifi` (the same if `MayLeaveWifi` is called, else Bluetooth) or `bluetooth` |
| `MayLeaveWifi()` | Lets the caller's next transfer leave the Wi-Fi network in use until it ends |
| `RequestRoute(t id) → s` | How a request's transfer would come: `network`, `hotspot` (a Wi-Fi network opened here) or `bluetooth`. A program that uses a channel of the card can free it before it accepts a `hotspot` |
| `Send(a(sh) files, s receiver) → t` | Send files, each a name and an open file |
| `SendUrl(s url, s receiver) → t` | Send a web link |
| `Cancel(t id)` | Cancel one's own transfer |
| `Answer(t id, b accept)` | Answer a request, within 30 s |

| Signal | |
|---|---|
| `PeerFound(s id, s name, s kind)`, `PeerLost(s id)` | `kind`: `phone`, `tablet`, `computer` or empty |
| `IncomingRequest(t id, s sender, s kind, a(st) files, as urls, s pin)` | Files with their sizes. A text comes as a file |
| `RequestWithdrawn(t id)` | It ended before an answer |
| `TransferDone(t id, as paths)`, `UrlsReceived(t id, as urls)`, `TransferFailed(t id, s reason)` | The end of an accepted request |
| `SendAccepted(t id)`, `SendProgress(t id, t sent, t total)` | |
| `SendDone(t id)`, `SendDeclined(t id)`, `SendFailed(t id, s reason)` | The end of a transfer |

The properties are `Version`, `Visible` and `VisibleUntil`. Every name, link and text comes from the other device: escape it before showing it.

Wi-Fi passwords shared by a phone are declined.

```bash
busctl --user call dev.mandre.rquickshare.Service /dev/mandre/rquickshare/Service \
  dev.mandre.rquickshare.Share1 SetVisible us 600 "$HOME/Downloads"
busctl --user monitor dev.mandre.rquickshare.Service
```

## Devices on no shared network

They are found and reached over Bluetooth, which is slow. The receiver may then open a Wi-Fi network for the transfer, joined through NetworkManager. To stay on the current network meanwhile, the card has to take two connections (`iw list`), and `rquickshare-wifi@.service`, a system unit, adds an interface for the second. If the receiver offers no network, one is opened here.

For what is received over Bluetooth, the computer opens the network: `rquickshare-hotspot@.service`, a system unit, starts a Wi-Fi Direct group beside the current network, with a `wpa_supplicant` of its own and `dnsmasq` for the addresses. It gives no way to the Internet, lets in the transfer's port only, and is closed when the transfer ends. It is on the current channel in the 2.4 GHz band, else on channel 6, so the card has to take a group owner and a connection on two channels. If the sender doesn't come, the transfer goes on over Bluetooth.

A polkit rule lets whoever sits at the computer start both units. They are installed when `PREFIX` is outside the home folder.
