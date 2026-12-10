#!/bin/sh

export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# 识别终端类型：vt(直连显示器原生终端) / serial(串口) / pts(SSH、ttyd、kmscon等)
_sysinfo_tty_type="pts"
if [ -z "${SSH_CONNECTION:-}${SSH_CLIENT:-}${SSH_TTY:-}" ] && [ -t 1 ]; then
	_sysinfo_t=""
	[ -e /proc/self/fd/1 ] && _sysinfo_t=$(readlink /proc/self/fd/1 2>/dev/null)
	[ -n "$_sysinfo_t" ] || _sysinfo_t=$(tty 2>/dev/null)
	case "$_sysinfo_t" in
		/dev/tty[0-9]*)
			_sysinfo_tty_type="vt"
			;;
		/dev/console)
			_sysinfo_act=""
			[ -r /sys/class/tty/console/active ] && read -r _sysinfo_act < /sys/class/tty/console/active
			case "${_sysinfo_act##* }" in
				tty[0-9]*) _sysinfo_tty_type="vt" ;;
				*)         _sysinfo_tty_type="serial" ;;
			esac
			unset _sysinfo_act
			;;
		/dev/ttyS*|/dev/ttyAMA*|/dev/ttyAML*|/dev/ttyMSM*|/dev/ttyFIQ*|/dev/ttyLP*|/dev/ttyUSB*|/dev/ttyACM*)
			_sysinfo_tty_type="serial"
			;;
	esac
	unset _sysinfo_t
fi

# 直连显示器原生 fbcon 无中文字库，切为 C.UTF-8 避免后续命令输出中文方块
if [ "$_sysinfo_tty_type" = "vt" ]; then
	export LANG=C.UTF-8
else
	export LANG=zh_CN.UTF-8
fi

# 仅在交互式终端输出，避免干扰 scp/sftp/rsync 等非交互会话
if [ ! -t 1 ]; then
	unset _sysinfo_tty_type
	return 0 2>/dev/null || exit 0
fi

(
	THIS_SCRIPT="sysinfo"
	MOTD_DISABLE="${MOTD_DISABLE:-}"
	BOOT_READY_FLAG="/tmp/.sysinfo_boot_ready"
	_tty_type="$_sysinfo_tty_type"

	case " $MOTD_DISABLE " in
		*" $THIS_SCRIPT "*) exit 0 ;;
	esac

	# 语言选择：支持 SYSINFO_LANG=en|zh 手动覆盖，默认仅直连显示器(vt)启用英文
	case "${SYSINFO_LANG:-}" in
		en|EN|en_*|C|C.*) _use_en=1 ;;
		zh|ZH|zh_*)       _use_en=0 ;;
		*) [ "$_tty_type" = "vt" ] && _use_en=1 || _use_en=0 ;;
	esac

	if [ "$_use_en" -eq 1 ]; then
		L_LOAD="System load"
		L_UPTIME="Uptime"
		L_MEM="Memory usage"
		L_STORAGE="Root storage"
		L_IP="IP address"
		L_CPU="CPU info"
		L_BAT="Battery"
	else
		L_LOAD="系统负载"
		L_UPTIME="运行时间"
		L_MEM="内存已用"
		L_STORAGE="系统存储"
		L_IP="IP  地址"
		L_CPU="CPU 信息"
		L_BAT="电池电量"
	fi

	# 仅获取后台管理 IP（优先 OpenWrt network.interface.lan，兼容静态 IP、AP 模式 DHCP 及单臂旁路由）
	get_lan_ip() {
		_ip=""
		if command -v ubus >/dev/null 2>&1; then
			_status=$(ubus call network.interface.lan status 2>/dev/null)
			if [ -n "$_status" ]; then
				if command -v jsonfilter >/dev/null 2>&1; then
					_ip=$(printf '%s\n' "$_status" | jsonfilter -e '@["ipv4-address"][0].address' 2>/dev/null)
				else
					_ip=$(printf '%s\n' "$_status" | awk -F'"' '
						/"ipv4-address"/ { in_v4 = 1 }
						in_v4 && $2 == "address" && $4 ~ /^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$/ { print $4; exit }
						in_v4 && /\]/ { in_v4 = 0 }
					')
				fi
				if [ -n "$_ip" ]; then
					printf '%s\n' "$_ip"
					return 0
				fi
			fi
		fi

		# 回退读取 UCI lan 绑定设备或 br-lan 的实时 IPv4
		_lan_dev=""
		if command -v uci >/dev/null 2>&1; then
			_lan_dev=$(uci -q get network.lan.device || uci -q get network.lan.device)
			_lan_dev=${_lan_dev%% *}
			[ "$_lan_dev" = "br-lan" ] && _lan_dev=""
		fi
		for _d in $_lan_dev br-lan; do
			[ -n "$_d" ] && [ -e "/sys/class/net/$_d" ] || continue
			if command -v ip >/dev/null 2>&1; then
				_ip=$(ip -4 addr show dev "$_d" 2>/dev/null | awk '$1 == "inet" { sub(/\/.*/, "", $2); print $2; exit }')
			elif command -v ifconfig >/dev/null 2>&1; then
				_ip=$(ifconfig "$_d" 2>/dev/null | awk '
					/inet (addr:)?[0-9]/ {
						for (i = 1; i <= NF; i++) {
							if ($i ~ /^(addr:)?[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$/) {
								sub(/^addr:/, "", $i); print $i; exit
							}
						}
					}
				')
			fi
			if [ -n "$_ip" ]; then
				printf '%s\n' "$_ip"
				return 0
			fi
		done

		# 兜底（如 LXC 容器或无 UCI 环境）：取首个内网物理/网桥接口 IPv4，排除 WAN 与虚拟隧道
		if command -v ip >/dev/null 2>&1; then
			ip -4 addr show 2>/dev/null | awk '
				/^[0-9]+:/ { intf = $2; sub(/[:@].*/, "", intf) }
				$1 == "inet" && intf !~ /^(lo|wan|pppoe|docker|veth|tun|tap|wg|tailscale|zt)/ && intf ~ /^(br-lan|br[0-9]|lan|eth|en)/ {
					sub(/\/.*/, "", $2); print $2; exit
				}
			'
		fi
	}

	is_boot_complete() {
		[ -f "$BOOT_READY_FLAG" ] && return 0
		[ -f /tmp/.boot_done ] && return 0

		if dmesg >/dev/null 2>&1; then
			dmesg 2>/dev/null | grep -Fq "init complete" && return 0
			_cur_up=0
			[ -r /proc/uptime ] && read -r _cur_up _ < /proc/uptime
			_cur_s=${_cur_up%%.*}
			case "$_cur_s" in ''|*[!0-9]*) _cur_s=0 ;; esac
			[ "$_cur_s" -lt 25 ] && return 1
		fi

		if (ps w 2>/dev/null || ps 2>/dev/null) | grep -Eq "/etc/rc\.common|uci_apply_defaults"; then
			return 1
		fi
		return 0
	}

	wait_local_boot() {
		[ -f "$BOOT_READY_FLAG" ] && return 0
		[ -z "${FAILSAFE:-}" ] || return 0
		[ "$_tty_type" = "vt" ] || [ "$_tty_type" = "serial" ] || return 0

		_b_up=0
		[ -r /proc/uptime ] && read -r _b_up _ < /proc/uptime
		_b_secs=${_b_up%%.*}
		case "$_b_secs" in ''|*[!0-9]*) _b_secs=0 ;; esac
		if [ "$_b_secs" -ge 90 ]; then
			: > "$BOOT_READY_FLAG" 2>/dev/null
			return 0
		fi

		if is_boot_complete && [ -n "$(get_lan_ip)" ]; then
			: > "$BOOT_READY_FLAG" 2>/dev/null
			return 0
		fi

		_skip_wait=0
		trap '_skip_wait=1' INT
		printf '\033[0;93m[sysinfo] Waiting for system init... (Ctrl+C to skip)\033[0m'

		# 1. 等待系统 init 队列执行完毕（最多 45 秒）
		_w=0
		while [ "$_skip_wait" -eq 0 ] && [ "$_w" -lt 45 ]; do
			is_boot_complete && break
			sleep 1
			_w=$(( _w + 1 ))
		done

		# 2. 等待后台管理接口拿到 IP（最多 15 秒）
		_w=0
		while [ "$_skip_wait" -eq 0 ] && [ "$_w" -lt 15 ]; do
			[ -n "$(get_lan_ip)" ] && break
			sleep 1
			_w=$(( _w + 1 ))
		done

		trap - INT

		if [ "$_skip_wait" -eq 0 ]; then
			sleep 1
			: > "$BOOT_READY_FLAG" 2>/dev/null
			if [ "$_tty_type" = "vt" ]; then
				printf '\033[2J\033[H'
				[ -r /etc/banner ] && cat /etc/banner
			else
				printf '\r\033[K\n'
			fi
		else
			printf '\r\033[K\n'
		fi
	}

	wait_local_boot

	to_centi() {
		[ -n "$1" ] || return 1
		case "$1" in
			.*)  _i=0 ;;
			*.*) _i=${1%%.*} ;;
			*)   _i=$1 ;;
		esac
		case "$_i" in
			''|*[!0-9]*) return 1 ;;
		esac
		while [ "${_i#0}" != "$_i" ] && [ "${#_i}" -gt 1 ]; do
			_i=${_i#0}
		done
		case "$1" in
			*.*)
				_f="${1#*.}00"
				_d1=${_f%${_f#?}}
				_r=${_f#?}
				_d2=${_r%${_r#?}}
				case "$_d1$_d2" in *[!0-9]*) return 1 ;; esac
				;;
			*)
				_d1=0
				_d2=0
				;;
		esac
		_centi=$(( _i * 100 + _d1 * 10 + _d2 ))
	}

	_col=0
	_l_lbl=""; _l_col=""; _l_txt=""; _l_aft=""; _l_spc=0

	format_label() {
		if [ "$_use_en" -eq 1 ]; then
			_lbl="$1:"
			while [ "${#_lbl}" -lt 14 ]; do
				_lbl="$_lbl "
			done
		else
			case "$1" in
				Battery) _lbl="Battery:   " ;;
				*)       _lbl="$1:  " ;;
			esac
		fi
	}

	# $1=label $2=color $3=colored_text $4=after_text $5=trailing_spaces
	emit_cell() {
		if [ "$_col" -eq 0 ]; then
			_l_lbl=$1; _l_col=$2; _l_txt=$3; _l_aft=$4; _l_spc=$5
			_col=1
		else
			printf '%s\033[0;%sm%s\033[0m%s%*s%s\033[0;%sm%s\033[0m%s\n' \
				"$_l_lbl" "$_l_col" "$_l_txt" "$_l_aft" "$_l_spc" "" \
				"$1" "$2" "$3" "$4"
			_col=0
		fi
	}

	flush_row() {
		if [ "$_col" -eq 1 ]; then
			printf '%s\033[0;%sm%s\033[0m%s\n' "$_l_lbl" "$_l_col" "$_l_txt" "$_l_aft"
			_col=0
		fi
	}

	# $1=name $2=value $3=red_limit $4=minimal_show_limit $5=unit $6=after(ASCII)
	display() {
		to_centi "$2" || return 0
		_val_c=$_centi
		to_centi "$4" || _centi=0
		_min_c=$_centi
		[ "$_val_c" -ge "$_min_c" ] || return 0

		to_centi "$3" || _centi=0
		_red_c=$_centi

		if [ "$1" = "$L_BAT" ] || [ "$1" = "Battery" ]; then
			[ "$_val_c" -lt "$_red_c" ] && _color="91" || _color="92"
		else
			[ "$_val_c" -gt "$_red_c" ] && _color="91" || _color="92"
		fi

		format_label "$1"
		_vu="${2}${5}"
		_spc=$(( 21 - ${#_vu} - ${#6} ))
		[ "$_spc" -lt 1 ] && _spc=1

		emit_cell "$_lbl" "$_color" "$_vu" "$6" "$_spc"
	}

	# 通俗化系统负载显示：按 CPU 核心数折算负载百分比 + 状态评级
	display_load() {
		_pct=$1
		if [ "$_pct" -lt 10 ]; then
			_l_clr="92"
			[ "$_use_en" -eq 1 ] && _l_tag="Idle" || _l_tag="空闲"
		elif [ "$_pct" -lt 40 ]; then
			_l_clr="92"
			[ "$_use_en" -eq 1 ] && _l_tag="Smooth" || _l_tag="流畅"
		elif [ "$_pct" -lt 70 ]; then
			_l_clr="92"
			[ "$_use_en" -eq 1 ] && _l_tag="Normal" || _l_tag="正常"
		elif [ "$_pct" -lt 100 ]; then
			_l_clr="93"
			[ "$_use_en" -eq 1 ] && _l_tag="Busy" || _l_tag="繁忙"
		else
			_l_clr="91"
			[ "$_use_en" -eq 1 ] && _l_tag="Overload" || _l_tag="过载"
		fi

		format_label "$L_LOAD"
		_l_str="${_pct}% (${_l_tag})"
		if [ "$_use_en" -eq 1 ]; then
			_vis_w=${#_l_str}
		else
			# "${_pct}% (" 占 ${#_pct}+3 列，2 个汉字占 4 列，")" 占 1 列
			_vis_w=$(( ${#_pct} + 8 ))
		fi
		_spc=$(( 21 - _vis_w ))
		[ "$_spc" -lt 1 ] && _spc=1

		emit_cell "$_lbl" "$_l_clr" "$_l_str" "" "$_spc"
	}

	display_info() {
		[ -n "$2" ] || return 0
		format_label "$1"
		_spc=$(( 21 - ${#2} ))
		[ "$_spc" -lt 1 ] && _spc=1

		emit_cell "$_lbl" "92" "$2" "" "$_spc"
	}

	# 根分区存储信息
	set -f
	set -- $(df -Ph / 2>/dev/null | awk 'NR==2 { sub(/%/, "", $(NF-1)); print $(NF-1), $(NF-4) }')
	set +f
	root_usage=${1:-0}
	root_total=${2:-}
	case "$root_usage" in ''|*[!0-9]*) root_usage=0 ;; esac

	# CPU 核心数
	_cpus=0
	if [ -r /proc/cpuinfo ]; then
		while read -r _k _; do
			case "$_k" in processor|processor:) _cpus=$(( _cpus + 1 )) ;; esac
		done < /proc/cpuinfo
	fi
	[ "$_cpus" -gt 0 ] || _cpus=1

	# 运行时间与折算负载百分比
	_secs=0
	if [ -r /proc/uptime ]; then
		read -r _up _ < /proc/uptime
		_secs=${_up%%.*}
	fi
	case "$_secs" in ''|*[!0-9]*) _secs=0 ;; esac
	_ud=$(( _secs / 86400 ))
	_uh=$(( (_secs % 86400) / 3600 ))
	_um=$(( (_secs % 3600) / 60 ))
	[ "${#_uh}" -lt 2 ] && _uh="0$_uh"
	[ "${#_um}" -lt 2 ] && _um="0$_um"
	if [ "$_ud" -gt 0 ]; then
		if [ "$_use_en" -eq 1 ]; then
			time="${_ud}d ${_uh}:${_um}"
		else
			time="${_ud}天 ${_uh}:${_um}"
		fi
	else
		time="${_uh}:${_um}"
	fi

	_l1="0.00"
	if [ -r /proc/loadavg ]; then
		read -r _l1 _ < /proc/loadavg
	fi
	to_centi "$_l1" || _centi=0
	load_pct=$(( (_centi + _cpus / 2) / _cpus ))

	# 物理内存信息
	_mt=0; _mf=0; _mb=0; _mc=0
	if [ -r /proc/meminfo ]; then
		while read -r _k _v _; do
			case "$_k" in
				MemTotal:) _mt=$_v ;;
				MemFree:)  _mf=$_v ;;
				Buffers:)  _mb=$_v ;;
				Cached:)   _mc=$_v ;;
			esac
		done < /proc/meminfo
	fi

	_mem_used=$(( _mt - _mf - _mb - _mc ))
	[ "$_mem_used" -lt 0 ] && _mem_used=0
	if [ "$_mt" -gt 10000000 ]; then
		memory_usage=$(( ((_mem_used / 1024) * 100 + (_mt / 2048)) / (_mt / 1024) ))
	elif [ "$_mt" -gt 0 ]; then
		memory_usage=$(( (_mem_used * 100 + _mt / 2) / _mt ))
	else
		memory_usage=0
	fi
	memory_total=$(( _mt / 1024 ))

	# 获取后台管理 IP
	ip_address=$(get_lan_ip)
	if [ -z "$ip_address" ] && [ "$_tty_type" = "pts" ]; then
		_c=0
		while [ -z "$ip_address" ] && [ "$_c" -lt 2 ]; do
			sleep 1
			_c=$(( _c + 1 ))
			ip_address=$(get_lan_ip)
		done
	fi

	# CPU 信息（英文模式下清洗中文字符与 ℃ 符号）
	cpu_info=""
	if [ -x /sbin/cpuinfo ]; then
		if [ "$_use_en" -eq 1 ]; then
			cpu_info=$(/sbin/cpuinfo 2>/dev/null | sed \
				-e 's/℃/C/g' \
				-e 's/°C/C/g' \
				-e 's/核心/C/g' \
				-e 's/核/C/g' \
				-e 's/线程/T/g' | LC_ALL=C tr -cd '\40-\176\n' | awk '{
				out = ""
				for (i = 1; i <= 7 && i <= NF; i++) out = out (i > 1 ? " " : "") $i
				print out
			}')
		else
			cpu_info=$(/sbin/cpuinfo 2>/dev/null | awk '{
				out = ""
				for (i = 1; i <= 7 && i <= NF; i++) out = out (i > 1 ? " " : "") $i
				print out
			}')
		fi
	fi

	# 双列自动对齐输出（固定 3 行 × 2 列）
	display_load "$load_pct"
	display_info "$L_UPTIME" "$time"

	display "$L_MEM" "$memory_usage" "70" "0" "%" " of ${memory_total}MB"
	display_info "$L_IP" "${ip_address:--}"

	[ -n "$root_total" ] && display "$L_STORAGE" "$root_usage" "90" "0" "%" " of $root_total"
	display_info "$L_CPU" "$cpu_info"

	flush_row
	printf '\n'
)

unset _sysinfo_tty_type
