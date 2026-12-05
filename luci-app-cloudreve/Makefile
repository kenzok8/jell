# SPDX-License-Identifier: Apache-2.0
#
# Copyright (C) 2019-2026 OpenWrt.org

include $(TOPDIR)/rules.mk

LUCI_TITLE:=LuCI support for Cloudreve
LUCI_DESCRIPTION:=Self-hosted file management and sharing system for OpenWrt (LuCI 25.12 JS + ucode)
LUCI_DEPENDS:=+luci-base +rpcd-mod-ucode +ucode-mod-fs +ucode-mod-uci +ucode-mod-ubus +cloudreve
LUCI_PKGARCH:=all

define Package/luci-app-cloudreve/conffiles
/etc/config/cloudreve
/etc/cloudreve/
endef

define Build/Prepare/luci-app-cloudreve
	chmod 0755 $(PKG_BUILD_DIR)/root/etc/init.d/cloudreve
endef

include $(TOPDIR)/feeds/luci/luci.mk

# call BuildPackage - OpenWrt buildroot signature
