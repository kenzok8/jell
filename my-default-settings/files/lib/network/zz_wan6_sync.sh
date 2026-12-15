#!/bin/sh

sync_wan6_with_wan() {
	# 若存在未提交的 LuCI/UCI 暂存草稿，跳过以免误 commit
	[ -s /tmp/.uci/network ] && return 0

	uci -q get network.wan >/dev/null || return 0
	uci -q get network.wan6 >/dev/null || return 0

	local wan_proto wan_dev wan_ipv6 wan6_dev wan6_dis auto_dis last_proto
	wan_proto="$(uci -q get network.wan.proto)"
	[ -n "$wan_proto" ] || return 0

	last_proto="$(uci -q get network.wan6._last_wan_proto)"
	# 仅在首次初始化或 wan 协议发生切换时联动，避免覆盖用户手动修改
	[ "$wan_proto" = "$last_proto" ] && return 0

	wan_dev="$(uci -q get network.wan.device)"
	wan_ipv6="$(uci -q get network.wan.ipv6)"
	wan6_dev="$(uci -q get network.wan6.device)"
	wan6_dis="$(uci -q get network.wan6.disabled)"
	auto_dis="$(uci -q get network.wan6._auto_disabled)"

	case "$wan_proto" in
		pppoe|pptp|l2tp)
			# 仅当 wan6 与 wan 共用同一物理口（非 @wan）且 wan IPv6 为默认自动模式时才自动禁用
			if [ -n "$wan_dev" ] && [ "$wan6_dev" = "$wan_dev" ] && \
			   { [ -z "$wan_ipv6" ] || [ "$wan_ipv6" = "auto" ]; }; then
				if [ "$wan6_dis" != "1" ]; then
					uci -q set network.wan6.disabled='1'
					uci -q set network.wan6._auto_disabled='1'
				fi
			fi
			;;
		*)
			# 切回 DHCP/静态等协议时，仅恢复曾由脚本自动禁用的 wan6
			if [ "$auto_dis" = "1" ]; then
				uci -q del network.wan6.disabled
				uci -q del network.wan6._auto_disabled
			fi
			;;
	esac

	uci -q set network.wan6._last_wan_proto="$wan_proto"
	uci -q commit network
}

setup_switch() {
	sync_wan6_with_wan
	if type setup_switch_dev >/dev/null 2>&1; then
		config_load network
		config_foreach setup_switch_dev switch
	fi
}
