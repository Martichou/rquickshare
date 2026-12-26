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

install:
	install -Dm755 $(CARGO_TARGET_DIR)/release/rquickshare-service $(DESTDIR)$(BINDIR)/rquickshare-service
	install -d $(DESTDIR)$(UNITDIR) $(DESTDIR)$(DBUSDIR)
	sed 's|@bindir@|$(BINDIR)|' data/rquickshare-service.service.in > $(DESTDIR)$(UNITDIR)/rquickshare-service.service
	sed 's|@bindir@|$(BINDIR)|' data/$(NAME).service.in > $(DESTDIR)$(DBUSDIR)/$(NAME).service

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/rquickshare-service
	rm -f $(DESTDIR)$(UNITDIR)/rquickshare-service.service
	rm -f $(DESTDIR)$(DBUSDIR)/$(NAME).service

.PHONY: all install uninstall
