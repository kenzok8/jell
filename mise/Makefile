#
# Copyright (C) 2026 jjm2473@gmail.com
#
# This is free software, licensed under the GNU General Public License v3.
#

include $(TOPDIR)/rules.mk

MISE_ARCH_x86_64:=x64
MISE_ARCH_aarch64:=arm64
MISE_ARCH:=$(MISE_ARCH_$(ARCH))

MISE_HASH_x86_64:=1a1413b809cc756184053f8e589b3d92acbcae04e447946fc217b64d5d46ea1f
MISE_HASH_aarch64:=257420de4374d9ff6510f7994517e5c89a49d9b70535e75890e3a4feef5681c8

PKG_NAME:=mise
PKG_VERSION:=2026.12.5
PKG_RELEASE:=29
PKG_SOURCE:=$(PKG_NAME)-v$(PKG_VERSION)-linux-$(MISE_ARCH)-musl.tar.gz
PKG_SOURCE_URL:=https://github.com/jdx/mise/releases/download/v$(PKG_VERSION)/
PKG_HASH:=$(MISE_HASH_$(ARCH))
PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)

PKG_BUILD_PARALLEL:=1
PKG_USE_MIPS16:=0

include $(INCLUDE_DIR)/package.mk

define Package/$(PKG_NAME)
	SECTION:=utils
	CATEGORY:=Utilities
	TITLE:=mise - polyglot tool version manager
	DEPENDS:=@(x86_64||aarch64)
	URL:=https://mise.jdx.dev
endef

define Package/$(PKG_NAME)/description
  mise manages development tool versions, environment variables, and tasks.
endef

define Package/$(PKG_NAME)/conffiles
/etc/config/mise
endef

define Package/$(PKG_NAME)/postinst
#!/bin/sh
if [ -z "$${IPKG_INSTROOT}" ]; then
	[ -f /etc/uci-defaults/mise ] && /etc/uci-defaults/mise && rm -f /etc/uci-defaults/mise
	exit 0
fi
exit 0
endef

define Build/Configure
endef

define Build/Compile
endef

define Package/$(PKG_NAME)/install
	$(INSTALL_DIR) $(1)/usr/bin $(1)/usr/sbin $(1)/etc/config $(1)/etc/uci-defaults $(1)/lib/functions
	$(INSTALL_BIN) $(PKG_BUILD_DIR)/bin/mise $(1)/usr/bin/mise
	$(INSTALL_BIN) ./files/mise-exec $(1)/usr/sbin/mise-exec
	$(INSTALL_BIN) ./files/mise-istore $(1)/usr/sbin/mise-istore
	$(INSTALL_CONF) ./files/mise.config $(1)/etc/config/mise
	$(INSTALL_BIN) ./files/mise.uci-default $(1)/etc/uci-defaults/mise
	$(INSTALL_DATA) ./files/mise.sh $(1)/lib/functions/mise.sh
endef

$(eval $(call BuildPackage,$(PKG_NAME)))
