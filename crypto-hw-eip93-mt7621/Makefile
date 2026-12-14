include $(TOPDIR)/rules.mk
include $(INCLUDE_DIR)/kernel.mk

PKG_NAME:=crypto-hw-eip93-mt7621
PKG_RELEASE:=2

PKG_SOURCE_PROTO:=git
PKG_SOURCE_URL:=https://github.com/denisyuriev/crypto-hw-eip93-mt7621.git
PKG_SOURCE_DATE:=2026-11-05
PKG_VERSION:=$(subst -,.,$(PKG_SOURCE_DATE))
PKG_SOURCE_SUBDIR:=$(PKG_NAME)-$(PKG_SOURCE_DATE)
PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)-$(PKG_SOURCE_DATE)
PKG_SOURCE_VERSION:=b8afd5f5c5ecdb5c8642f89d3008f4ad04fd36c9
PKG_MIRROR_HASH:=11d4d3055c19d8f16554d55558c63aed48c71be21cab5530654662a8c6fd9003

PKG_LICENSE:=GPL-2.0
PKG_BUILD_PARALLEL:=1

include $(INCLUDE_DIR)/package.mk

define KernelPackage/crypto-hw-eip93-mt7621
  SUBMENU:=Cryptographic API modules
  TITLE:=MTK EIP93 crypto engine (MT7621)
  DEPENDS:=@TARGET_ramips_mt7621 \
	+kmod-crypto-authenc \
	+kmod-crypto-des \
	+kmod-crypto-md5 \
	+kmod-crypto-sha1 \
	+kmod-crypto-sha256
  FILES:=$(PKG_BUILD_DIR)/crypto-hw-eip93.ko
  AUTOLOAD:=$(call AutoLoad,09,crypto-hw-eip93)
  $(call AddDepends/crypto)
endef

define KernelPackage/crypto-hw-eip93-mt7621/description
  Hardware crypto engine EIP-93 found in the MediaTek MT7621 SoC.
  DES/3DES/AES in ECB/CBC modes, MD5/SHA1/SHA2 hashes and HMAC.
endef

NOSTDINC_FLAGS = \
	-I$(PKG_BUILD_DIR) \
	-I$(STAGING_DIR)/usr/include/mac80211-backport/uapi

define Build/Compile
	$(KERNEL_MAKE) $(PKG_JOBS) \
		M="$(PKG_BUILD_DIR)" \
		CONFIG_CRYPTO_DEV_EIP93=m \
		modules
endef

$(eval $(call KernelPackage,crypto-hw-eip93-mt7621))
