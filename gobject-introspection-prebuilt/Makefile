include $(TOPDIR)/rules.mk

PKG_NAME:=gobject-introspection
PKG_VERSION:=1.78.1
PKG_RELEASE:=1

PKG_SOURCE:=gobject-introspection-prebuilt-$(PKG_VERSION).tar.gz
PKG_SOURCE_URL:=https://github.com/jjm2473/openwrt-apps/releases/download/prebuilt/
PKG_HASH:=8fedec012cdaf0e8138ad5ef6cda34d5aa05572024a66781a010329d7d74dc82

PKG_MAINTAINER:=jjm2473 <jjm2473@gmail.com>
PKG_LICENSE:=LGPL-2.0-or-later AND GPL-2.0-or-later AND MIT
PKG_LICENSE_FILES:=COPYING

PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)-$(PKG_VERSION)/gobject-introspection

include $(INCLUDE_DIR)/package.mk

define Package/gobject-introspection
  SECTION:=libs
  CATEGORY:=Libraries
  TITLE:=Introspection system for GObject-based libraries
  DEPENDS:=@(x86_64||aarch64) +libc +glib2 +alpine-musl-compat
  URL:=https://gi.readthedocs.io
endef

define Build/Compile
	for f in $$(find $(PKG_BUILD_DIR)/$(ARCH)/usr/lib -type f -name '*.so*'); do \
		$(STAGING_DIR_HOST)/bin/patchelf --replace-needed libc.musl-aarch64.so.1 libc.so --replace-needed libc.musl-x86_64.so.1 libc.so "$$f" 2>/dev/null || true; \
	done
endef

define Build/Configure
	true
endef

define Package/gobject-introspection/install
	$(INSTALL_DIR) \
		$(1)/usr

	$(CP) \
		$(PKG_BUILD_DIR)/$(ARCH)/usr/lib \
		$(1)/usr
endef

$(eval $(call BuildPackage,gobject-introspection))
