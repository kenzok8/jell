include $(TOPDIR)/rules.mk

PKG_NAME:=sendat
PKG_RELEASE:=2

PKG_SOURCE_PROTO:=git
PKG_SOURCE_URL:=https://github.com/ouyangzq/sendat.git
PKG_SOURCE_DATE:=2023-10-26
PKG_VERSION:=$(subst -,.,$(PKG_SOURCE_DATE))
PKG_SOURCE_SUBDIR:=$(PKG_NAME)-$(PKG_SOURCE_DATE)
PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)-$(PKG_SOURCE_DATE)
PKG_SOURCE_VERSION:=624c58f6331e5be3eac6d144ed985b4a4af94b10
PKG_MIRROR_HASH:=a8b787b350ca8f4993059f6f54390b0f6b166c3bcd21c555f0d3a9841da36633

MAKE_PATH:=src

include $(INCLUDE_DIR)/package.mk

define Package/sendat
  SECTION:=utils
  CATEGORY:=Utilities
  TITLE:=Send AT Commnad
  DEPENDS:=+libpthread
endef

define Package/sendat/install
	$(INSTALL_DIR) $(1)/usr/bin
	$(INSTALL_BIN) $(PKG_BUILD_DIR)/src/sendat $(1)/usr/bin/
endef

$(eval $(call BuildPackage,sendat))
