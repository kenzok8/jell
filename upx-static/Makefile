
# SPDX-License-Identifier: GPL-2.0-only
# Copyright (C) kenzok8 <https://github.com/kenzok8>

include $(TOPDIR)/rules.mk

PKG_NAME:=upx-static
PKG_VERSION:=5.3.1
PKG_RELEASE:=1
PKG_SOURCE_VERSION:=cc57ba7da6d80e5d58fcdef64f6340923b4d0e8b

# Map OpenWrt $(ARCH) to UPX pre-built binary arch name.
# NOTE: OpenWrt uses "aarch64", UPX tarball uses "arm64".
UPX_ARCH:=$(ARCH)
ifeq ($(findstring x86_64,$(ARCH)),x86_64)
  UPX_ARCH:=amd64
else ifeq ($(findstring i386,$(ARCH)),i386)
  UPX_ARCH:=i386
else ifeq ($(findstring aarch64,$(ARCH)),aarch64)
  UPX_ARCH:=arm64
else ifeq ($(findstring arm,$(ARCH)),arm)
  UPX_ARCH:=arm
else ifeq ($(findstring armeb,$(ARCH)),armeb)
  UPX_ARCH:=armeb
else ifeq ($(findstring mipsel,$(ARCH)),mipsel)
  UPX_ARCH:=mipsel
else ifeq ($(findstring mips,$(ARCH)),mips)
  UPX_ARCH:=mips
else ifeq ($(findstring powerpc,$(ARCH)),powerpc)
  UPX_ARCH:=powerpc
else ifeq ($(findstring powerpc64,$(ARCH)),powerpc64)
  UPX_ARCH:=powerpc64le
else ifeq ($(findstring riscv64,$(ARCH)),riscv64)
  UPX_ARCH:=riscv64
endif

PKG_SOURCE:=upx-$(PKG_VERSION)-$(UPX_ARCH)_linux.tar.xz
PKG_SOURCE_URL:=https://github.com/upx/upx/releases/download/$(PKG_SOURCE_VERSION)

# AUTO-GENERATED HASHES BEGIN
ifeq ($(UPX_ARCH),amd64)
  PKG_HASH:=a559745c9de96101f77cab4a71c396556181b748fcade73e51cc5a6268dcecad
else ifeq ($(UPX_ARCH),i386)
  PKG_HASH:=857cecd35df49decddeb5a15be538f7428ba8a99bfd75ffb248eddb0114bda7e
else ifeq ($(UPX_ARCH),arm64)
  PKG_HASH:=e227cff8f0458b9754c9fa8747d094237b34be0ad5466d6fc89d7cee542963a8
else ifeq ($(UPX_ARCH),arm)
  PKG_HASH:=5c4331aecddb5aeea5151f7ba08d2465fa280d84caea9bd6d3eb5d7ae545b143
else ifeq ($(UPX_ARCH),armeb)
  PKG_HASH:=300110e552a7815e26d7c25893848005fcae512985df127a700eb50cb6ebfc6c
else ifeq ($(UPX_ARCH),mipsel)
  PKG_HASH:=2e6832c3e1c8c5ef7ab6b3dcb50dc862a46b08c536310c38381ad3f808abe910
else ifeq ($(UPX_ARCH),mips)
  PKG_HASH:=275e69d452d7cddafe9ac1a1b70b56be2126e1c0e94047788fde400acc78e2cb
else ifeq ($(UPX_ARCH),powerpc)
  PKG_HASH:=56680a917041074ca92326ef6ef0d572f131c4551b1a4f2c1fb2eed78ffdbc80
else ifeq ($(UPX_ARCH),powerpc64le)
  PKG_HASH:=df5e2e23d6cac2f8da4d8a79863d833bdd813f0199887e1975f3219c6fdb72bc
else ifeq ($(UPX_ARCH),riscv64)
  PKG_HASH:=b24e2d981150d205267405f563938afd9ee6ae130c5c9cb8cb7be883414552fc
else
  $(if $(UPX_ARCH),$(error Unsupported UPX_ARCH '$(UPX_ARCH)' for upx-static))
endif
# AUTO-GENERATED HASHES END

PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)

include $(INCLUDE_DIR)/package.mk

define Package/$(PKG_NAME)
  SUBMENU:=Compression
  SECTION:=utils
  CATEGORY:=Utilities
  TITLE:=UPX - The Ultimate Packer for eXecutables
  URL:=https://upx.github.io
endef

define Package/$(PKG_NAME)/description
  UPX is a free, portable, extendable, high-performance executable
  packer for several executable formats. This package installs the
  statically-linked pre-built binary from the official upstream release.
endef

define Build/Prepare
	rm -rf $(PKG_BUILD_DIR)
	mkdir -p $(PKG_BUILD_DIR)
	tar -xJf $(DL_DIR)/$(PKG_SOURCE) -C $(PKG_BUILD_DIR) --strip-components=1
endef

define Build/Compile
endef

define Package/$(PKG_NAME)/install
	$(INSTALL_DIR) $(1)/bin
	$(INSTALL_BIN) $(PKG_BUILD_DIR)/upx $(1)/bin/upx
endef

$(eval $(call BuildPackage,$(PKG_NAME)))
