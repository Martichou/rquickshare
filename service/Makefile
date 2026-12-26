# make && sudo make install, or make install PREFIX=$HOME/.local
PREFIX ?= /usr/local
DESTDIR ?=
BINDIR = $(PREFIX)/bin
# In a home folder, systemd looks for user units in share.
UNITDIR ?= $(if $(filter $(HOME)/%,$(PREFIX)),$(PREFIX)/share,$(PREFIX)/lib)/systemd/user
DBUSDIR = $(PREFIX)/share/dbus-1/services
CARGO_TARGET_DIR ?= target
export CARGO_TARGET_DIR

NAME = dev.mandre.rquickshare.Service

all:
	cargo build --release

# For the whole system only: a second Wi-Fi interface, see README.md.
SYSTEM = $(if $(filter $(HOME)/%,$(PREFIX)),,yes)

install:
	install -Dm755 $(CARGO_TARGET_DIR)/release/rquickshare-service $(DESTDIR)$(BINDIR)/rquickshare-service
	install -d $(DESTDIR)$(UNITDIR) $(DESTDIR)$(DBUSDIR)
	sed 's|@bindir@|$(BINDIR)|' data/rquickshare-service.service.in > $(DESTDIR)$(UNITDIR)/rquickshare-service.service
	sed 's|@bindir@|$(BINDIR)|' data/$(NAME).service.in > $(DESTDIR)$(DBUSDIR)/$(NAME).service
ifneq ($(SYSTEM),)
	install -Dm644 data/rquickshare-wifi@.service $(DESTDIR)$(PREFIX)/lib/systemd/system/rquickshare-wifi@.service
	install -Dm644 data/50-rquickshare-wifi.rules $(DESTDIR)$(PREFIX)/share/polkit-1/rules.d/50-rquickshare-wifi.rules
	install -Dm755 data/rquickshare-hotspot.sh $(DESTDIR)$(PREFIX)/lib/rquickshare/hotspot
	sed 's|@libdir@|$(PREFIX)/lib|' data/rquickshare-hotspot@.service.in > $(DESTDIR)$(PREFIX)/lib/systemd/system/rquickshare-hotspot@.service
	install -Dm644 data/90-rquickshare.conf $(DESTDIR)$(PREFIX)/lib/NetworkManager/conf.d/90-rquickshare.conf
endif

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/rquickshare-service
	rm -f $(DESTDIR)$(UNITDIR)/rquickshare-service.service
	rm -f $(DESTDIR)$(DBUSDIR)/$(NAME).service
ifneq ($(SYSTEM),)
	rm -f $(DESTDIR)$(PREFIX)/lib/systemd/system/rquickshare-wifi@.service
	rm -f $(DESTDIR)$(PREFIX)/lib/systemd/system/rquickshare-hotspot@.service
	rm -f $(DESTDIR)$(PREFIX)/lib/rquickshare/hotspot
	rm -f $(DESTDIR)$(PREFIX)/lib/NetworkManager/conf.d/90-rquickshare.conf
	rm -f $(DESTDIR)$(PREFIX)/share/polkit-1/rules.d/50-rquickshare-wifi.rules
endif

.PHONY: all install uninstall
