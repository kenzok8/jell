#
# Copyright (C) 2015-2016 OpenWrt.org
#
# This is free software, licensed under the GNU General Public License v3.
#

include $(TOPDIR)/rules.mk

PKG_NAME:=speedtestcli
PKG_VERSION:=1.2.0
PKG_RELEASE:=2

ifeq ($(ARCH),x86_64)
  SPEEDTEST_ARCH:=x86_64
  PKG_HASH:=5690596c54ff9bed63fa3732f818a05dbc2db19ad36ed68f21ca5f64d5cfeeb7
else ifeq ($(ARCH),aarch64)
  SPEEDTEST_ARCH:=aarch64
  PKG_HASH:=3953d231da3783e2bf8904b6dd72767c5c6e533e163d3742fd0437affa431bd3
else ifeq ($(ARCH),i386)
  SPEEDTEST_ARCH:=i386
  PKG_HASH:=9ff7e18dbae7ee0e03c66108445a2fb6ceea6c86f66482e1392f55881b772fe8
else ifeq ($(ARCH),arm)
  ifeq ($(CONFIG_SOFT_FLOAT),y)
    SPEEDTEST_ARCH:=armel
    PKG_HASH:=629a455a2879224bd0dbd4b36d8c721dda540717937e4660b4d2c966029466bf
  else
    SPEEDTEST_ARCH:=armhf
    PKG_HASH:=e45fcdebbd8a185553535533dd032d6b10bc8c64eee4139b1147b9c09835d08d
  endif
endif

PKG_SOURCE:=ookla-speedtest-$(PKG_VERSION)-linux-$(SPEEDTEST_ARCH).tgz
PKG_SOURCE_URL:=https://install.speedtest.net/app/cli/

PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)-$(PKG_VERSION)

PKG_BUILD_PARALLEL:=1
PKG_USE_MIPS16:=0

include $(INCLUDE_DIR)/package.mk

PKG_UNPACK:=mkdir -p $(PKG_BUILD_DIR) && $(HOST_TAR) -C $(PKG_BUILD_DIR) -xzf $(DL_DIR)/$(PKG_SOURCE)

define Package/$(PKG_NAME)
	SECTION:=net
	CATEGORY:=Network
	SUBMENU:=Web Servers/Proxies
	TITLE:=SpeedTestCli - network speed test
	URL:=https://www.speedtest.net
	DEPENDS:=@(x86_64||aarch64||arm||i386)
endef

define Package/$(PKG_NAME)/description
  SpeedTestCli is a network speed test command
endef

define Build/Configure
endef

define Build/Compile
endef

define Package/$(PKG_NAME)/install
	$(INSTALL_DIR) $(1)/usr/bin
	$(INSTALL_BIN) $(PKG_BUILD_DIR)/speedtest $(1)/usr/bin/speedtest
endef

$(eval $(call BuildPackage,$(PKG_NAME)))

