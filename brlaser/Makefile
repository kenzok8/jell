#
# Copyright (C) 2006-2009 OpenWrt.org
# Copyright (C) 2005-2016 Weijie Gao <hackpascal@gmail.com>
#
# This is free software, licensed under the GNU General Public License v2.
# See /LICENSE for more information.
#

include $(TOPDIR)/rules.mk

PKG_NAME:=brlaser
PKG_VERSION:=3
PKG_RELEASE:=2

PKG_SOURCE_URL:=https://github.com/pdewacht/brlaser.git
PKG_SOURCE_PROTO:=git
PKG_SOURCE_SUBDIR:=$(PKG_NAME)-$(PKG_VERSION)
PKG_SOURCE_VERSION:=2a49e3287c70c254e7e3ac9dabe9d6a07218c3fa
PKG_SOURCE:=$(PKG_NAME)-$(PKG_VERSION)-$(PKG_SOURCE_VERSION).tar.gz
ifeq ($(CONFIG_USE_APK),y)
  PKG_MIRROR_HASH:=28059a160a1d497b70d67cfd748d11f85b02a925c939bfc8b005b250c209a87e
else
  PKG_MIRROR_HASH:=7b3a39e6fe1a4ed1097007e4c958e3935b531ca4e5f8c2835a4a413859ca75c9
endif

PKG_FIXUP:=autoreconf
PKG_INSTALL:=1

# Add CMAKE_POLICY_VERSION_MINIMUM to handle CMake 3.5+ compatibility
CMAKE_OPTIONS += -DCMAKE_POLICY_VERSION_MINIMUM=3.5

include $(INCLUDE_DIR)/package.mk
include $(INCLUDE_DIR)/cmake.mk

define Package/brlaser
  SECTION:=print
  CATEGORY:=Printing and Imaging
  TITLE:=Driver for (some) Brother laster printers
  DEPENDS:=+libcupsimage +libstdcpp
  MAINTAINER:=Weijie Gao <hackpascal@gmail.com>
  URL:=https://github.com/pdewacht/brlaser
endef

define Package/brlaser/description
  Driver for Brother DCP-7030 / Brother DCP-7055 / Brother DCP-7065DN
endef

define Package/brlaser/install
	$(INSTALL_DIR) $(1)/usr/lib/cups/filter
	$(INSTALL_BIN) $(PKG_INSTALL_DIR)/usr/lib/cups/filter/rastertobrlaser $(1)/usr/lib/cups/filter/

	$(INSTALL_DIR) $(1)/usr/share/cups/drv
	$(INSTALL_DATA) $(PKG_INSTALL_DIR)/usr/share/cups/drv/brlaser.drv $(1)/usr/share/cups/drv/

	(cd $(PKG_BUILD_DIR) && ppdc brlaser.drv)

	$(INSTALL_DIR) $(1)/usr/share/ppd/Brother
	$(CP) $(PKG_BUILD_DIR)/ppd/*.ppd $(1)/usr/share/ppd/Brother

	$(INSTALL_DIR) $(1)/etc/uci-defaults
	$(INSTALL_BIN) ./files/brlaser-set-cups-filter-permission $(1)/etc/uci-defaults/
endef

$(eval $(call BuildPackage,brlaser))
