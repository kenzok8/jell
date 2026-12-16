include $(TOPDIR)/rules.mk

PKG_NAME:=ipv6-neigh
PKG_VERSION:=0.1.0
PKG_RELEASE:=2

# rust/host vs libstd-rust is added conditionally by rust-package.mk
# (RUST_PKG_BUILD_DEPENDS) depending on the Rust toolchain selection.
PKG_BUILD_DEPENDS:=cmake/host
PKG_BUILD_PARALLEL:=1

RUST_PKG_LOCKED:=0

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

# Sources are copied from this feed and not vendored; let cargo fetch
# crates online instead of forcing --offline like the core defaults do.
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

define Package/ipv6-neigh
  SECTION:=net
  CATEGORY:=Network
  SUBMENU:=IP Addresses and Names
  TITLE:=LAN neighbor DNS updater for hickory-dns
  URL:=https://github.com/nicebonn/hickory-dns-openwrt
  DEPENDS:=$(RUST_PKG_DEPENDS) +hickory-dns
endef

define Package/ipv6-neigh/description
  Monitors Linux neighbor table (ARP/NDP) via netlink and dynamically
  updates DNS records in a local hickory-dns server using RFC 2136
  DNS UPDATE over TCP. Maps MAC addresses to hostnames via OpenWrt
  DHCP leases (ubus).
endef

define Build/Prepare
	mkdir -p $(PKG_BUILD_DIR)/src
	$(CP) $(CURDIR)/src/. $(PKG_BUILD_DIR)/src/
	$(CP) $(CURDIR)/Cargo.toml $(PKG_BUILD_DIR)/
	$(CP) $(CURDIR)/Cargo.lock $(PKG_BUILD_DIR)/
endef

define Build/Compile
	+$(CARGO_PKG_VARS) \
	CARGO_PROFILE_RELEASE_OPT_LEVEL=3 \
	CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=false \
	CARGO_PROFILE_RELEASE_PANIC=abort \
	RUSTFLAGS="$(CARGO_RUSTFLAGS) $(PKG_RUST_CPU_FLAGS)" \
	cargo build -v --profile $(CARGO_PKG_PROFILE) \
		--manifest-path "$(PKG_BUILD_DIR)/Cargo.toml" \
		--target $(RUSTC_TARGET_ARCH) \
		--no-default-features \
		$(if $(filter --jobserver%,$(PKG_JOBS)),,-j1) \
		$(CARGO_PKG_ARGS)
	+$(INSTALL_DIR) $(PKG_INSTALL_DIR)/bin/
	+$(INSTALL_BIN) $(PKG_BUILD_DIR)/target/$(RUSTC_TARGET_ARCH)/$(CARGO_PKG_PROFILE)/ipv6-neigh $(PKG_INSTALL_DIR)/bin/
endef

define Package/ipv6-neigh/install
	$(INSTALL_DIR) $(1)/usr/bin/
	$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/ipv6-neigh $(1)/usr/bin/ipv6-neigh
endef

$(eval $(call RustBinPackage,ipv6-neigh))
$(eval $(call BuildPackage,ipv6-neigh))
