include $(TOPDIR)/rules.mk

PKG_NAME:=hickory-dns
PKG_VERSION:=2026.12.23~76fde4a
PKG_RELEASE:=2

HICKORY_COMMIT:=76fde4a3860e29547609d34f389a1c2c0f74d9a2

PKG_SOURCE:=$(PKG_NAME)-$(PKG_VERSION).tar.gz
PKG_SOURCE_URL:=https://codeload.github.com/hickory-dns/hickory-dns/tar.gz/76fde4a3860e29547609d34f389a1c2c0f74d9a2?
PKG_HASH:=717870b2a8d616497117a159022b86b3a962669c4b5c769e587c28488d7fbd69

PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)-76fde4a3860e29547609d34f389a1c2c0f74d9a2

# rust/host vs libstd-rust is added conditionally by rust-package.mk
# (RUST_PKG_BUILD_DEPENDS) depending on the Rust toolchain selection.
PKG_BUILD_DEPENDS:=cmake/host
PKG_BUILD_PARALLEL:=1

RUST_PKG_LOCKED:=0
RUST_PKG_FEATURES:=resolver,tls-aws-lc-rs,https-aws-lc-rs,quic-aws-lc-rs,h3-aws-lc-rs,rustls-platform-verifier,sqlite,prometheus-metrics,dnssec-aws-lc-rs

include $(INCLUDE_DIR)/package.mk
# 25.12+ SDK 把 rust-package.mk 移入 core include/；24.10 SDK 没有该文件，
# rust 支持在 packages feed 的 lang/rust/ 下。旧版没有 RUST_PKG_DEPENDS，
# 也不自动加 PKG_BUILD_DEPENDS，分别用 RUST_ARCH_DEPENDS 与 rust/host
# 补齐（同 tuic-server/dufs 等旧式 rust 包的写法）。
ifneq ($(wildcard $(INCLUDE_DIR)/rust-package.mk),)
include $(INCLUDE_DIR)/rust-package.mk
else
include $(TOPDIR)/feeds/packages/lang/rust/rust-package.mk
PKG_BUILD_DEPENDS+=rust/host
RUST_PKG_DEPENDS:=$(RUST_ARCH_DEPENDS)
endif

# The upstream tarball is not vendored; let cargo fetch crates online
# instead of forcing --offline like the core defaults do.
CARGO_PKG_ARGS:=

# Derive Rust CPU flags from TARGET_CFLAGS (e.g. -mcpu=cortex-a53+crc+crypto)
_comma:=,
_empty:=
_space:=$(_empty) $(_empty)
_mcpu:=$(patsubst -mcpu=%,%,$(filter -mcpu=%,$(TARGET_CFLAGS)))
_mcpu_parts:=$(subst +,$(_space),$(_mcpu))
_cpu_base:=$(firstword $(_mcpu_parts))
_cpu_feats:=$(subst $(_space),$(_comma),$(addprefix +,$(wordlist 2,99,$(_mcpu_parts))))
# rustc does not know GCC's "+crypto"; LLVM defines it as AES+PMULL plus SHA1+SHA256.
_cpu_feats:=$(subst +crypto,+aes$(_comma)+sha2,$(_cpu_feats))
PKG_RUST_CPU_FLAGS:=$(if $(_cpu_base),-Ctarget-cpu=$(_cpu_base)$(if $(_cpu_feats), -Ctarget-feature=$(_cpu_feats)))
# ring 0.17 在 x86 上强制要求 SSE2；OpenWrt i586 rust target 默认没开，
# 而 i386_pentium4 (Pentium 4) 实际支持 SSE2，显式打开以通过 ring 的编译期断言
ifeq ($(ARCH_PACKAGES),i386_pentium4)
  PKG_RUST_CPU_FLAGS+= -Ctarget-feature=+sse,+sse2
endif

define Package/hickory-dns
  SECTION:=net
  CATEGORY:=Network
  SUBMENU:=IP Addresses and Names
  TITLE:=A plug-in DNS forwarder/splitter
  URL:=https://github.com/hickory-dns/hickory-dns
  DEPENDS:=$(RUST_PKG_DEPENDS)
endef

define Build/Compile
	+$(CARGO_PKG_VARS) \
	CARGO_PROFILE_RELEASE_OPT_LEVEL=3 \
	CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=false \
	RUSTFLAGS="$(CARGO_RUSTFLAGS) $(PKG_RUST_CPU_FLAGS)" \
	cargo build -v --profile $(CARGO_PKG_PROFILE) \
		--manifest-path "$(PKG_BUILD_DIR)/Cargo.toml" \
		--bin hickory-dns \
		--target $(RUSTC_TARGET_ARCH) \
		--features "$(RUST_PKG_FEATURES)" \
		--no-default-features \
		$(if $(filter --jobserver%,$(PKG_JOBS)),,-j1) \
		$(CARGO_PKG_ARGS)
	+$(INSTALL_DIR) $(PKG_INSTALL_DIR)/bin/
	+$(INSTALL_BIN) $(PKG_BUILD_DIR)/target/$(RUSTC_TARGET_ARCH)/$(CARGO_PKG_PROFILE)/hickory-dns $(PKG_INSTALL_DIR)/bin/
endef

define Package/hickory-dns/conffiles
/etc/config/hickory-dns
endef

define Package/hickory-dns/install
	$(INSTALL_DIR) $(1)/usr/bin/
	$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/* $(1)/usr/bin/
	$(INSTALL_BIN) ./files/usr/bin/ipv6-neigh-wrapper $(1)/usr/bin/ipv6-neigh-wrapper
	$(INSTALL_DIR) $(1)/etc/init.d/
	$(INSTALL_DIR) $(1)/etc/hickory-dns/
	$(INSTALL_DIR) $(1)/etc/hotplug.d/iface/
	$(INSTALL_DIR) $(1)/etc/config/
	$(INSTALL_BIN) ./files/etc/init.d/hickory-dns $(1)/etc/init.d/hickory-dns
	$(INSTALL_BIN) ./files/etc/hotplug.d/iface/99-hickory-dns $(1)/etc/hotplug.d/iface/99-hickory-dns
	$(INSTALL_CONF) ./files/etc/config/hickory-dns $(1)/etc/config/hickory-dns
	$(INSTALL_BIN) ./files/etc/hickory-dns/forwarder.toml $(1)/etc/hickory-dns/forwarder.toml
	$(INSTALL_DATA) ./files/etc/hickory-dns/lan.zone $(1)/etc/hickory-dns/lan.zone
	$(INSTALL_DATA) ./files/etc/hickory-dns/localhost.zone $(1)/etc/hickory-dns/localhost.zone
	$(INSTALL_DATA) ./files/etc/hickory-dns/127.0.0.1.zone $(1)/etc/hickory-dns/127.0.0.1.zone
	$(INSTALL_DATA) ./files/etc/hickory-dns/ipv6_1.zone $(1)/etc/hickory-dns/ipv6_1.zone
	$(INSTALL_DATA) ./files/etc/hickory-dns/255.zone $(1)/etc/hickory-dns/255.zone
	$(INSTALL_DATA) ./files/etc/hickory-dns/0.zone $(1)/etc/hickory-dns/0.zone
	$(INSTALL_DATA) ./files/etc/hickory-dns/d.f.ip6.arpa.zone $(1)/etc/hickory-dns/d.f.ip6.arpa.zone
	$(INSTALL_DATA) ./files/etc/hickory-dns/c.f.ip6.arpa.zone $(1)/etc/hickory-dns/c.f.ip6.arpa.zone
	$(INSTALL_DATA) ./files/etc/hickory-dns/empty.zone $(1)/etc/hickory-dns/empty.zone
	echo "$(HICKORY_COMMIT)" > $(1)/etc/hickory-dns/commit
endef

$(eval $(call RustBinPackage,hickory-dns))
$(eval $(call BuildPackage,hickory-dns))
