--[[
LuCI - Lua Configuration Interface

Copyright 2025 LunaticKochiya<125438787@qq.com>

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

	http://www.apache.org/licenses/LICENSE-2.0

$Id$
]]--
module("luci.controller.openvpn-server", package.seeall)

local fs = require "nixio.fs"

function index()
	if not nixio.fs.access("/etc/config/openvpn") then
		return
	end

	entry({"admin", "services", "openvpn-server"},firstchild(), _("OpenVPN Server"), 1).dependent = true

	entry({"admin", "services", "openvpn-server", "general"}, cbi("openvpn-server/openvpn-server"), _("OpenVPN Server"), 1).leaf = true
	entry({"admin", "services", "openvpn-server", "users"}, cbi("openvpn-server/openvpn-server_users"), _("Users and Passwords"), 2).leaf = true
	entry({"admin", "services", "openvpn-server", "client"},cbi("openvpn-server/openvpn-server_ovpn"), _("Client"), 3).leaf = true
	entry({"admin", "services", "openvpn-server", "connections"}, template("openvpn/openvpn_connections"), _("Connection Status"), 4).leaf = true
	entry({"admin", "services", "openvpn-server", "log"},form("openvpn-server/openvpn-server_run_log"), _("Running log"), 5).leaf = true

	entry({"admin", "services", "openvpn-server","status"},call("act_status")).leaf=true
	entry({"admin", "services", "openvpn-server","users_add"},call("add_user")).leaf=true
	entry({"admin", "services", "openvpn-server","users_delete"},call("delete_user")).leaf=true
	entry({"admin", "services", "openvpn-server","connections_kick"},call("kick_client")).leaf=true
	entry({"admin", "services", "openvpn-server","connections_ban"},call("ban_client")).leaf=true
	entry({"admin", "services", "openvpn-server","connections_unban"},call("unban_client")).leaf=true
end

-- 内核是否提供 DCO (需要 ovpn.ko)
function dco_kernel_supported()
	local fs = require "nixio.fs"
	local krel = luci.sys.exec("uname -r"):gsub("%s+$", "")
	return (fs.access("/sys/module/ovpn") or fs.access("/lib/modules/" .. krel .. "/ovpn.ko")) and true or false
end

-- openvpn 是否编译了 DCO 支持
function dco_build_supported()
	local v = luci.sys.exec("openvpn --version 2>/dev/null | head -n1")
	return v:find("%[DCO%]") ~= nil
end

-- DCO 是否真的在工作: 优先看内核模块引用计数, 退路是查运行日志
function dco_in_use()
	local fs = require "nixio.fs"
	local rc = fs.readfile("/sys/module/ovpn/refcnt")
	if rc then
		-- 注意: gsub 返回两个值, 必须加括号只取第一个
		local n = tonumber((rc:gsub("%s+$", "")))
		if n and n > 0 then
			return true
		end
	end

	local uci = require("luci.model.uci").cursor()
	local logf = uci:get("openvpn", "myvpn", "log") or "/tmp/openvpn.log"
	local hit = luci.sys.exec("grep -m1 -E 'DCO device .* opened|ovpn-dco device' '" .. logf .. "' 2>/dev/null")
	return hit ~= nil and hit ~= ""
end

-- OpenVPN status 文件解析 ---------------------------------------------------
-- 兼容:
--   * v1: "OpenVPN CLIENT LIST" + CLIENT LIST / ROUTING TABLE
--   * v2/v3: "HEADER,CLIENT_LIST,..." + "CLIENT_LIST,..."
-- v1 在 duplicate-cn 模式下 CLIENT LIST 里没有 Virtual Address, 需要从
-- ROUTING TABLE 用 Common Name + Real Address 关联出内网 IP。

local MONTHS = {
	Jan = 1, Feb = 2, Mar = 3, Apr = 4, May = 5, Jun = 6,
	Jul = 7, Aug = 8, Sep = 9, Oct = 10, Nov = 11, Dec = 12,
}

local function trim(s)
	return ((s or ""):gsub("^%s+", ""):gsub("%s+$", ""))
end

-- OpenVPN 的 status 文件用 UNDEF 表示没有该字段
local function clean_value(s)
	s = trim(s)
	if s == "UNDEF" then
		return ""
	end
	return s
end

local function csv_split(line)
	local out = {}
	local pos = 1

	while true do
		local comma = line:find(",", pos, true)
		if not comma then
			out[#out + 1] = line:sub(pos)
			break
		end
		out[#out + 1] = line:sub(pos, comma - 1)
		pos = comma + 1
	end

	return out
end

local function parse_time(s)
	s = trim(s)
	if s == "" then
		return nil
	end

	local y, mo, d, h, mi, se = s:match("^(%d%d%d%d)%-(%d%d)%-(%d%d)[ T](%d%d):(%d%d):(%d%d)")
	if y then
		return os.time({
			year = tonumber(y), month = tonumber(mo), day = tonumber(d),
			hour = tonumber(h), min = tonumber(mi), sec = tonumber(se),
			isdst = false,
		})
	end

	local mon, day, hh, mm, ss, yy =
		s:match("^%a+%s+(%a+)%s+(%d+)%s+(%d+):(%d+):(%d+)%s+(%d+)")
	if mon and MONTHS[mon] then
		return os.time({
			year = tonumber(yy), month = MONTHS[mon], day = tonumber(day),
			hour = tonumber(hh), min = tonumber(mm), sec = tonumber(ss),
			isdst = false,
		})
	end

	return nil
end

-- Real Address 可能是:
--   117.174.254.229:50025
--   tcp4-server:117.174.254.229:50025
--   tcp6-server:[2001:db8::1]:50025
--   tcp6-server:2001:db8::1:50025
local function parse_real_address(addr)
	addr = trim(addr)
	if addr == "" then
		return "", "", ""
	end

	local proto, rest = addr:match("^([%a%d%-]+):(.+)$")
	if proto and (proto:match("server$") or proto:match("client$") or
			proto:match("^tcp%d?$") or proto:match("^udp%d?$")) then
		addr = rest
	end

	local host, port
	if addr:sub(1, 1) == "[" then
		host, port = addr:match("^%[([^%]]+)%]:(%d+)$")
	end
	if not host then
		host, port = addr:match("^(.*):(%d+)$")
	end
	if not host then
		host = addr
		port = ""
	end

	return host, port, addr
end

local function normalize_real(addr)
	local host, port = parse_real_address(addr)
	if host and host ~= "" then
		if port and port ~= "" then
			return host .. ":" .. port
		end
		return host
	end
	return trim(addr)
end

local function parse_epoch(value, since)
	local n = tonumber(value)
	if n and n > 0 then
		return n
	end
	return parse_time(since)
end

local function add_client(result, cn, real, v4, v6, rx, tx, since, epoch, username, cipher)
	cn = trim(cn)
	if cn == "" then
		return
	end

	real = clean_value(real)
	v4 = clean_value(v4)
	v6 = clean_value(v6)
	since = clean_value(since)
	username = clean_value(username)
	cipher = clean_value(cipher)

	local ip, port, clean = parse_real_address(real)

	local client = {
		common_name = cn,
		username = (username ~= "" and username ~= "UNDEF") and username or cn,
		virtual_address = v4,
		virtual_address6 = v6,
		real_address = clean or real,
		real_address_raw = real,
		real_key = normalize_real(real),
		real_ip = ip,
		real_port = port,
		bytes_received = tonumber(rx) or 0,
		bytes_sent = tonumber(tx) or 0,
		connected_since = since,
		connected_since_epoch = epoch,
		cipher = cipher,
		client_id = "",
		peer_id = "",
		last_ref = "",
		last_ref_epoch = nil,
	}

	result.clients[#result.clients + 1] = client
	return client
end

local function parse_status_v1(lines, result)
	result.format = "v1"

	local header, header_idx
	for i, line in ipairs(lines) do
		local updated = line:match("^Updated,(.*)$")
		if updated then
			result.updated = trim(updated)
		end
		if line:match("^Common Name,Real Address") then
			header = csv_split(line)
			header_idx = i
			break
		end
	end

	if not header then
		return
	end

	local col = {}
	for i, name in ipairs(header) do
		col[trim(name)] = i
	end

	local cn_idx = col["Common Name"]
	local real_idx = col["Real Address"]
	if not cn_idx or not real_idx then
		return
	end

	local v4_idx = col["Virtual Address"]
	local v6_idx = col["Virtual IPv6 Address"]
	local rx_idx = col["Bytes Received"]
	local tx_idx = col["Bytes Sent"]
	local since_idx = col["Connected Since"]
	local epoch_idx = col["Connected Since (time_t)"]
	local user_idx = col["Username"]
	local cipher_idx = col["Data Channel Cipher"]
	local client_id_idx = col["Client ID"]
	local peer_id_idx = col["Peer ID"]

	local routes = {}
	local in_clients = true
	local in_routes = false

	for i = header_idx + 1, #lines do
		local line = lines[i]

		if line == "ROUTING TABLE" then
			in_clients = false
			in_routes = true
		elseif line == "GLOBAL STATS" or line == "END" then
			in_clients = false
			in_routes = false
		elseif in_routes then
			local f = csv_split(line)
			local virtual = trim(f[1])
			local cn = trim(f[2])
			local real = trim(f[3])
			local last = trim(f[4])
			if virtual ~= "" and virtual ~= "Virtual Address" and cn ~= "" and real ~= "" then
				routes[#routes + 1] = { virtual = virtual, cn = cn, real = real, last = last }
			end
		elseif in_clients then
			local f = csv_split(line)
			local cn = trim(f[cn_idx])
			if cn ~= "" then
				local real = trim(f[real_idx])
				local v4 = v4_idx and trim(f[v4_idx]) or ""
				local v6 = v6_idx and trim(f[v6_idx]) or ""
				local rx = rx_idx and f[rx_idx] or "0"
				local tx = tx_idx and f[tx_idx] or "0"
				local since = since_idx and trim(f[since_idx]) or ""
				local epoch = epoch_idx and parse_epoch(f[epoch_idx], since) or parse_time(since)
				local username = user_idx and f[user_idx] or ""
				local cipher = cipher_idx and f[cipher_idx] or ""
				local client = add_client(result, cn, real, v4, v6, rx, tx, since, epoch, username, cipher)
				if client then
					client.client_id = client_id_idx and trim(f[client_id_idx]) or ""
					client.peer_id = peer_id_idx and trim(f[peer_id_idx]) or ""
				end
			end
		end
	end

	local by_key4, by_key6, by_cn4, by_cn6 = {}, {}, {}, {}
	local last_by_key, last_by_cn = {}, {}
	for _, r in ipairs(routes) do
		local key = r.cn .. "\0" .. normalize_real(r.real)
		if r.virtual:find(":", 1, true) then
			by_key6[key] = r.virtual
			if not by_cn6[r.cn] then
				by_cn6[r.cn] = r.virtual
			end
		else
			by_key4[key] = r.virtual
			if not by_cn4[r.cn] then
				by_cn4[r.cn] = r.virtual
			end
		end
		if r.last and r.last ~= "" then
			last_by_key[key] = r.last
			if not last_by_cn[r.cn] then
				last_by_cn[r.cn] = r.last
			end
		end
	end

	for _, c in ipairs(result.clients) do
		local key = c.common_name .. "\0" .. c.real_key
		if c.virtual_address == "" then
			c.virtual_address = by_key4[key] or by_cn4[c.common_name] or ""
		end
		if c.virtual_address6 == "" then
			c.virtual_address6 = by_key6[key] or by_cn6[c.common_name] or ""
		end
		c.last_ref = last_by_key[key] or last_by_cn[c.common_name] or ""
		c.last_ref_epoch = parse_time(c.last_ref)
	end
end

local function parse_status_v2(lines, result)
	result.format = "v2/v3"

	local col = {}
	local route_col = {}
	local routes = {}

	for _, line in ipairs(lines) do
		local title = line:match("^TITLE,(.*)$")
		local time = line:match("^TIME,(.*)$")
		local updated = line:match("^Updated,(.*)$")

		if title then
			result.title = trim(title)
		elseif time then
			result.updated = trim(time)
		elseif updated then
			result.updated = trim(updated)
		elseif line:match("^HEADER,CLIENT_LIST,") then
			local f = csv_split(line)
			col = {}
			for j = 3, #f do
				col[trim(f[j])] = j - 1
			end
		elseif line:match("^CLIENT_LIST,") then
			local f = csv_split(line)
			local cn_idx = col["Common Name"]
			local real_idx = col["Real Address"]
			if cn_idx and real_idx then
				local cn = trim(f[cn_idx])
				if cn ~= "" then
					local real = trim(f[real_idx])
					local v4 = col["Virtual Address"] and trim(f[col["Virtual Address"]]) or ""
					local v6 = col["Virtual IPv6 Address"] and trim(f[col["Virtual IPv6 Address"]]) or ""
					local rx = col["Bytes Received"] and f[col["Bytes Received"]] or "0"
					local tx = col["Bytes Sent"] and f[col["Bytes Sent"]] or "0"
					local since = col["Connected Since"] and trim(f[col["Connected Since"]]) or ""
					local epoch = col["Connected Since (time_t)"] and
						parse_epoch(f[col["Connected Since (time_t)"]], since) or parse_time(since)
					local username = col["Username"] and f[col["Username"]] or ""
					local cipher = col["Data Channel Cipher"] and f[col["Data Channel Cipher"]] or ""
					local client = add_client(result, cn, real, v4, v6, rx, tx, since, epoch, username, cipher)
					if client then
						client.client_id = col["Client ID"] and trim(f[col["Client ID"]]) or ""
						client.peer_id = col["Peer ID"] and trim(f[col["Peer ID"]]) or ""
					end
				end
			end
		elseif line:match("^HEADER,ROUTING_TABLE,") then
			local f = csv_split(line)
			route_col = {}
			for j = 3, #f do
				route_col[trim(f[j])] = j - 1
			end
		elseif line:match("^ROUTING_TABLE,") then
			local f = csv_split(line)
			local virtual = trim(f[route_col["Virtual Address"] or 2])
			local cn = trim(f[route_col["Common Name"] or 3])
			local real = trim(f[route_col["Real Address"] or 4])
			local last = trim(f[route_col["Last Ref"] or 5])
			if virtual ~= "" and cn ~= "" and real ~= "" then
				routes[#routes + 1] = { virtual = virtual, cn = cn, real = real, last = last }
			end
		end
	end

	local by_key4, by_key6, by_cn4, by_cn6 = {}, {}, {}, {}
	local last_by_key, last_by_cn = {}, {}
	for _, r in ipairs(routes) do
		local key = r.cn .. "\0" .. normalize_real(r.real)
		if r.virtual:find(":", 1, true) then
			by_key6[key] = r.virtual
			if not by_cn6[r.cn] then
				by_cn6[r.cn] = r.virtual
			end
		else
			by_key4[key] = r.virtual
			if not by_cn4[r.cn] then
				by_cn4[r.cn] = r.virtual
			end
		end
		if r.last and r.last ~= "" then
			last_by_key[key] = r.last
			if not last_by_cn[r.cn] then
				last_by_cn[r.cn] = r.last
			end
		end
	end

	for _, c in ipairs(result.clients) do
		local key = c.common_name .. "\0" .. c.real_key
		if c.virtual_address == "" then
			c.virtual_address = by_key4[key] or by_cn4[c.common_name] or ""
		end
		if c.virtual_address6 == "" then
			c.virtual_address6 = by_key6[key] or by_cn6[c.common_name] or ""
		end
		c.last_ref = last_by_key[key] or last_by_cn[c.common_name] or ""
		c.last_ref_epoch = parse_time(c.last_ref)
	end
end

local function parse_status(content)
	local result = {
		clients = {},
		updated = "",
		format = "",
		title = "",
	}

	if not content or content == "" then
		return result
	end

	local lines = {}
	for line in content:gmatch("[^\r\n]+") do
		lines[#lines + 1] = line
	end

	local v2 = false
	for _, line in ipairs(lines) do
		if line:match("^HEADER,CLIENT_LIST,") or line:match("^CLIENT_LIST,") then
			v2 = true
			break
		end
	end

	if v2 then
		parse_status_v2(lines, result)
	else
		parse_status_v1(lines, result)
	end

	table.sort(result.clients, function(a, b)
		local ae = a.connected_since_epoch or 0
		local be = b.connected_since_epoch or 0
		if ae == be then
			return a.common_name < b.common_name
		end
		return ae < be
	end)

	local now = os.time()
	for _, c in ipairs(result.clients) do
		if c.connected_since_epoch then
			c.connected_seconds = math.max(0, now - c.connected_since_epoch)
		end
		c.bytes_total = (c.bytes_received or 0) + (c.bytes_sent or 0)
		if c.last_ref_epoch then
			c.last_active_seconds = math.max(0, now - c.last_ref_epoch)
		end
	end

	return result
end

local function read_status(uci)
	local configured = uci:get("openvpn", "myvpn", "status")
	local candidates = {}

	if configured and configured ~= "" then
		candidates[#candidates + 1] = configured:match("^(%S+)") or configured
	end
	candidates[#candidates + 1] = "/var/run/openvpn.myvpn.status"
	candidates[#candidates + 1] = "/var/log/openvpn_status.log"

	local best_path, best_content, best_stat, best_score
	local seen = {}

	for _, path in ipairs(candidates) do
		if not seen[path] then
			seen[path] = true
			local st = fs.stat(path)
			if st and st.type ~= "dir" then
				local content = fs.readfile(path)
				if content ~= nil then
					local score = 0
					if content:find("HEADER,CLIENT_LIST", 1, true) or
							content:find("OpenVPN CLIENT LIST", 1, true) then
						score = 2
					elseif content ~= "" then
						score = 1
					end

					if not best_score or score > best_score then
						best_path, best_content, best_stat, best_score = path, content, st, score
					end
				end
			end
		end
	end

	return best_path, best_content, best_stat
end

local function server_is_running()
	return luci.sys.call("pgrep -f 'openvpn[(]myvpn[)]' >/dev/null 2>&1") == 0
end

local PSW_FILE = "/etc/openvpn/server/psw-file"

local function write_psw_file()
	local uci = require("luci.model.uci").cursor()
	local lines = {}
	local seen = {}

	uci:foreach("openvpn", "users", function(sec)
		local username = sec.username
		local password = sec.password
		local static_ip = sec.static_ip

		if username and password and username ~= "" and password ~= "" and not seen[username] then
			seen[username] = true
			local line = username .. " " .. password
			if static_ip and static_ip ~= "" then
				line = line .. " " .. static_ip
			end
			lines[#lines + 1] = line
		end
	end)

	local content = table.concat(lines, "\n")
	if #lines > 0 then
		content = content .. "\n"
	end

	fs.writefile(PSW_FILE, content)
	luci.sys.call("chmod 600 " .. PSW_FILE .. " >/dev/null 2>&1")
end

local BAN_FILE = "/etc/openvpn/server/banned-users"

local function read_bans()
	local data = fs.readfile(BAN_FILE) or ""
	local list, set = {}, {}

	for line in data:gmatch("[^\r\n]+") do
		line = trim(line)
		if line ~= "" and not line:match("^[#;]") and not set[line] then
			set[line] = true
			list[#list + 1] = line
		end
	end

	table.sort(list)
	return list, set
end

local function write_bans(set)
	local list = {}
	for name in pairs(set) do
		list[#list + 1] = name
	end
	table.sort(list)

	local content = table.concat(list, "\n")
	if #list > 0 then
		content = content .. "\n"
	end

	fs.writefile(BAN_FILE, content)
	luci.sys.call("chmod 600 " .. BAN_FILE .. " >/dev/null 2>&1")
end

local function valid_cn(cn)
	return type(cn) == "string" and #cn > 0 and #cn <= 128 and
		cn:match("^[%w%._%-]+$") ~= nil
end

-- 通过本地 management 接口执行 client-kill。
-- 只允许 127.0.0.1/localhost，避免把控制接口暴露到网络。
local function management_kick(cn)
	if not valid_cn(cn) then
		return false, "invalid client name"
	end

	local uci = require("luci.model.uci").cursor()
	local mgmt = uci:get("openvpn", "myvpn", "management") or ""
	local ip, port, pwfile = mgmt:match("^(%S+)%s+(%d+)%s*(%S*)")

	if not ip or not port or (ip ~= "127.0.0.1" and ip ~= "localhost") then
		return false, "management interface is not configured on localhost"
	end

	local pass = ""
	if pwfile and pwfile ~= "" then
		pass = trim(fs.readfile(pwfile) or "")
	end
	if pass ~= "" and not pass:match("^[%w%+/=]+$") then
		return false, "invalid management password file"
	end

	local tmp = "/tmp/openvpn-mgmt-" .. tostring(os.time()) ..
		"-" .. tostring(math.random(100000, 999999))
	local f = io.open(tmp, "w")
	if not f then
		return false, "cannot create temporary script"
	end

	f:write("#!/bin/sh\n")
	if pass ~= "" then
		f:write("printf '%s\\n' '" .. pass .. "'\n")
	end
	f:write("sleep 1\n")
	f:write("printf 'client-kill " .. cn .. "\\n'\n")
	f:write("sleep 1\n")
	f:write("printf 'quit\\n'\n")
	f:close()
	luci.sys.call("chmod 600 " .. tmp .. " >/dev/null 2>&1")

	local cmd = "timeout 6 sh -c 'sh " .. tmp .. " | nc " .. ip .. " " .. port .. " 2>&1'"
	local out = luci.sys.exec(cmd)
	os.remove(tmp)

	if out and (out:find("SUCCESS", 1, true) or out:find("succeeded", 1, true)) then
		return true, out
	end
	return false, out or ""
end

local function valid_ipv4(ip)
	return type(ip) == "string" and ip:match("^%d+%.%d+%.%d+%.%d+$") ~= nil
end

local function valid_port(port)
	local n = tonumber(port)
	return n and n >= 1 and n <= 65535
end

-- 无 management 支持的 OpenVPN 构建用 nftables/iptables 临时断连：
-- 按客户端真实 IP/源端口 reject/drop 30 秒，客户端会断线重连。
local function firewall_kick(ip, port)
	if not valid_ipv4(ip) or not valid_port(port) then
		return false, "invalid client address"
	end

	local ok = luci.sys.call("/usr/libexec/openvpn/client-kick " .. ip .. " " .. port) == 0
	return ok, ok and "firewall" or "firewall kick failed"
end

local function kick_one(cn, ip, port)
	local uci = require("luci.model.uci").cursor()
	local mgmt = uci:get("openvpn", "myvpn", "management") or ""

	if mgmt ~= "" then
		local ok = management_kick(cn)
		if ok then
			return true, "management"
		end
	end

	return firewall_kick(ip, port)
end

local function redirect_connections(msg)
	local url = luci.dispatcher.build_url("admin", "services", "openvpn-server", "connections")
	if msg and msg ~= "" then
		url = url .. "?msg=" .. msg
	end
	luci.http.redirect(url)
end

function kick_client()
	local cn   = luci.http.formvalue("cn")
	local ip   = luci.http.formvalue("ip")
	local port = luci.http.formvalue("port")

	if not valid_cn(cn) then
		redirect_connections("bad")
		return
	end

	local ok = kick_one(cn, ip, port)
	redirect_connections(ok and "kick_ok" or "kick_error")
end

function ban_client()
	local cn   = luci.http.formvalue("cn")
	local ip   = luci.http.formvalue("ip")
	local port = luci.http.formvalue("port")

	if not valid_cn(cn) then
		redirect_connections("bad")
		return
	end

	local _, set = read_bans()
	set[cn] = true
	write_bans(set)

	local ok = kick_one(cn, ip, port)
	redirect_connections(ok and "ban_ok" or "ban_saved")
end

function unban_client()
	local cn = luci.http.formvalue("cn")
	if not valid_cn(cn) then
		redirect_connections("bad")
		return
	end

	local _, set = read_bans()
	set[cn] = nil
	write_bans(set)
	redirect_connections("unban_ok")
end

function add_user()
	local uci = require("luci.model.uci").cursor()
	local existing = {}

	uci:foreach("openvpn", "users", function(sec)
		if sec.username then
			existing[sec.username] = true
		end
	end)

	local n = 1
	local username
	repeat
		username = "new-user-" .. n
		n = n + 1
	until not existing[username]

	local section = uci:section("openvpn", "users", nil)
	if section then
		uci:set("openvpn", section, "username", username)
		uci:commit("openvpn")
	end

	luci.http.redirect(luci.dispatcher.build_url("admin", "services", "openvpn-server", "users"))
end

function delete_user()
	local section = luci.http.formvalue("section")

	if section and section:match("^[%w_%-]+$") then
		local uci = require("luci.model.uci").cursor()
		if uci:get("openvpn", section) == "users" then
			uci:delete("openvpn", section)
			uci:commit("openvpn")
			write_psw_file()
		end
	end

	luci.http.redirect(luci.dispatcher.build_url("admin", "services", "openvpn-server", "users"))
end

function act_status()
	local e = {}
	e.running = luci.sys.call("pgrep openvpn >/dev/null") == 0

	e.dco_kernel    = dco_kernel_supported()
	e.dco_build     = dco_build_supported()
	e.dco_supported = (e.dco_kernel and e.dco_build) and true or false
	e.dco_active    = dco_in_use()

	local uci = require("luci.model.uci").cursor()
	local ac  = uci:get("openvpn", "myvpn", "allow_compression")
	local lzo = uci:get("openvpn", "myvpn", "comp_lzo")
	local dis = uci:get("openvpn", "myvpn", "disable_dco")

	e.dco_disabled      = (dis == "1")
	e.allow_compression = ac  or ""
	e.comp_lzo          = lzo or ""
	-- 非法的压缩组合: allow-compression=no 与 comp_lzo 同时存在, openvpn 会拒绝启动
	e.conflict          = (ac == "no" and lzo ~= nil and lzo ~= "")

	-- OpenVPN status 文件: 在线用户 / 内网 IP / 外网 IP / 流量 / 连接时间
	local status_file, status_content, status_stat = read_status(uci)
	local parsed = parse_status(status_content)

	e.status_available = (status_content ~= nil)
	e.status_file      = status_file or ""
	e.status_updated   = parsed.updated or ""
	e.status_format    = parsed.format or ""
	e.status_age       = (status_stat and status_stat.mtime) and
		math.max(0, os.time() - status_stat.mtime) or nil

	e.server_running   = server_is_running()
	e.clients          = parsed.clients
	e.client_count     = #parsed.clients

	-- 服务端没在运行时, status 文件里的连接都是历史残留, 不当作当前用户展示
	if not e.server_running then
		e.clients = {}
		e.client_count = 0
	end

	local banned_list, banned_set = read_bans()
	e.banned          = banned_list
	e.banned_count    = #banned_list
	e.mgmt_configured = ((uci:get("openvpn", "myvpn", "management") or "") ~= "")
	e.nft_available      = luci.sys.call("command -v nft >/dev/null 2>&1") == 0
	e.iptables_available = luci.sys.call("command -v iptables >/dev/null 2>&1") == 0
	e.kick_method        = e.mgmt_configured and "management" or
		(e.nft_available and "nftables" or
			(e.iptables_available and "iptables" or "none"))
	for _, c in ipairs(e.clients) do
		c.banned = (banned_set[c.common_name] or banned_set[c.username]) and true or false
	end

	e.max_clients     = tonumber(uci:get("openvpn", "myvpn", "max_clients")) or 0
	e.server_network  = uci:get("openvpn", "myvpn", "server") or ""
	e.server_proto    = uci:get("openvpn", "myvpn", "proto") or ""

	local ddns = uci:get("openvpn", "myvpn", "ddns") or ""
	local port = uci:get("openvpn", "myvpn", "port") or ""
	if ddns ~= "" then
		e.server_endpoint = ddns .. (port ~= "" and (":" .. port) or "")
	else
		e.server_endpoint = port ~= "" and (":" .. port) or ""
	end

	luci.http.prepare_content("application/json")
	luci.http.write_json(e)
end
