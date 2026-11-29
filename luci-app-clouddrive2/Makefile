# SPDX-License-Identifier: GPL-2.0-only
#
# Copyright (C) 2024-2026 OpenWrt.org
#

include $(TOPDIR)/rules.mk

LUCI_TITLE:=LuCI support for CloudDrive2
LUCI_DEPENDS:=+luci-base +clouddrive2
LUCI_PKGARCH:=all

define Build/Prepare/luci-app-clouddrive2
	chmod 0755 $(PKG_BUILD_DIR)/root/usr/libexec/*
endef

include $(TOPDIR)/feeds/luci/luci.mk

# call BuildPackage - OpenWrt buildroot signature
