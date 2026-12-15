#
# Copyright (c) 2017 Yu Wang <wangyucn@gmail.com>
#
# This is free software, licensed under the MIT.
# See /LICENSE for more information.
#

include $(TOPDIR)/rules.mk

PKG_NAME:=tinyfecVPN
PKG_VERSION:=20261202.0
PKG_RELEASE:=1

PKG_SOURCE_PROTO:=git
PKG_SOURCE_URL:=https://github.com/wangyu-/tinyfecVPN.git
PKG_SOURCE_VERSION:=050874ca7c6941c94d6100faf467a88ecd818700
ifeq ($(CONFIG_USE_APK),y)
  PKG_MIRROR_HASH:=52e8dff0dee8374847721848142c54498e97771690d60a72e4d8899f27f6350d
else
  PKG_MIRROR_HASH:=9e48b5f8c366e064b6f93aa1f67255cc1b55b748193a93cc2c8678bad3c49d60
endif

PKG_LICENSE:=MIT
PKG_MAINTAINER:=Yu Wang

PKG_BUILD_PARALLEL:=1

include $(INCLUDE_DIR)/package.mk

define Package/tinyfecvpn
  SECTION:=net
  CATEGORY:=Network
  SUBMENU:=VPN
  TITLE:=A Network Improving Tool
  URL:=https://github.com/wangyu-/tinyfecVPN
  DEPENDS:=+libstdcpp +kmod-tun
endef

define Package/tinyfecvpn/description
  A Lightweight VPN with Build-in Forward Error Correction Support
  (or A Network Improving Tool which works at VPN mode). Improves
  your Network Quality on a High-latency Lossy Link.
endef

MAKE_FLAGS += \
	cc_cross=$(TARGET_CXX) \
	cross

define Build/Configure
	$(SED) 's,cross:git_version,cross:,g' $(PKG_BUILD_DIR)/makefile
	echo 'const char *gitversion = "$(PKG_SOURCE_VERSION)";' > $(PKG_BUILD_DIR)/git_version.h

	$(call Build/Configure/Default)
endef

define Package/tinyfecvpn/install
	$(INSTALL_DIR) $(1)/usr/bin
	$(INSTALL_BIN) $(PKG_BUILD_DIR)/tinyvpn_cross $(1)/usr/bin/tinyvpn
endef

$(eval $(call BuildPackage,tinyfecvpn))
