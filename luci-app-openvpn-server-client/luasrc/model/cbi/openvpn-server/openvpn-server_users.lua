--[[
LuCI - Lua Configuration Interface

Copyright 2025 LunaticKochiya<125438787@qq.com>

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

	http://www.apache.org/licenses/LICENSE-2.0

$Id$
]]--

local fs  = require "nixio.fs"
local sys = require "luci.sys"

local PSW_FILE = "/etc/openvpn/server/psw-file"

-- 首次打开页面时，把已有的 psw-file 导入 openvpn 配置里的 users 段，
-- 这样老用户的账号/密码/固定 IP 不会丢。
local function migrate_psw_file()
	local data = fs.readfile(PSW_FILE)
	if not data then
		return
	end

	local uci = require("luci.model.uci").cursor()
	local existing = {}

	uci:foreach("openvpn", "users", function(sec)
		if sec.username and sec.username ~= "" then
			existing[sec.username] = true
		end
	end)

	local changed = false
	for line in data:gmatch("[^\r\n]+") do
		if not line:match("^%s*[;#]") then
			local username, password, static_ip = line:match("^(%S+)%s+(%S+)%s*(%S*)")
			if username and password and not existing[username] then
				local section = uci:section("openvpn", "users", nil)
				if section then
					uci:set("openvpn", section, "username", username)
					uci:set("openvpn", section, "password", password)
					if static_ip and static_ip ~= "" then
						uci:set("openvpn", section, "static_ip", static_ip)
					end
					existing[username] = true
					changed = true
				end
			end
		end
	end

	if changed then
		uci:commit("openvpn")
	end
end

migrate_psw_file()

m = Map("openvpn", translate("OpenVPN Users"),
	translate("Manage accounts used by checkpsw.sh. The password file is generated automatically on save."))

local addsec = m:section(SimpleSection)
local addlink = addsec:option(DummyValue, "_add_user")
addlink.rawhtml = true
function addlink.cfgvalue(self, section)
	local url = luci.dispatcher.build_url("admin", "services", "openvpn-server", "users_add")
	return '<a class="btn cbi-button cbi-button-add" href="' .. url .. '">' ..
		translate("Add account") .. '</a>'
end

s = m:section(TypedSection, "users", translate("Users"))
s.template = "cbi/tblsection"
s.anonymous = true
s.addremove = false
s.sortable = false

s.description = translate("Each account is written to /etc/openvpn/server/psw-file as: username password [static_ip]. Leave Static IP empty for a dynamic address.") ..
	" " .. translate("Passwords are stored in plain text because checkpsw.sh reads the password file directly.") ..
	" " .. translate("Use the button above to add an account; click Save & Apply after editing. Delete takes effect immediately.")

local o

o = s:option(Value, "username", translate("Username"))
o.rmempty = false
o.datatype = "string"
o.placeholder = "user1"
o.width = "30%"
o.validate = function(self, value, section)
	if not value or value == "" then
		return nil, translate("Username is required")
	end
	if value:match("[^%w%._%-]") then
		return nil, translate("Use only letters, digits, dot, underscore and hyphen")
	end

	local duplicate = false
	self.map.uci:foreach("openvpn", "users", function(sec)
		if sec[".name"] ~= section and sec.username == value then
			duplicate = true
		end
	end)
	if duplicate then
		return nil, translate("Username already exists")
	end

	return value
end

o = s:option(Value, "password", translate("Password"))
o.password = true
o.rmempty = true
o.placeholder = translate("Leave blank to keep current password")
o.width = "25%"
o.description = translate("Leave blank to keep the current password; enter a new value to change it.")
o.cfgvalue = function(self, section)
	return ""
end
o.write = function(self, section, value)
	if value ~= "" then
		self.map:set(section, "password", value)
	end
end
o.remove = function(self, section)
	-- Empty field means "keep current password", never delete it.
	return false
end
o.validate = function(self, value, section)
	if not value or value == "" then
		return nil, translate("Password is required")
	end
	if value:match("%s") then
		return nil, translate("Password cannot contain spaces")
	end
	return value
end
local _password_parse = o.parse
o.parse = function(self, section, novld)
	local value = self:formvalue(section)
	if (not value or value == "") and not self.map:get(section, "password") then
		self:add_error(section, "missing", translate("Password is required"))
		return
	end
	return _password_parse(self, section, novld)
end

o = s:option(Value, "static_ip", translate("Static IP"))
o.datatype = "ip4addr"
o.rmempty = true
o.placeholder = "172.16.0.100"
o.width = "25%"
o.description = translate("Optional. Used by connect_script.sh as ifconfig-push; leave empty for dynamic.")

o = s:option(DummyValue, "_delete", translate("Action"))
o.rawhtml = true
o.width = "10%"
function o.cfgvalue(self, section)
	local url = luci.dispatcher.build_url("admin", "services", "openvpn-server", "users_delete") ..
		"?section=" .. section
	return '<a class="btn cbi-button cbi-button-remove" href="' .. url ..
		'" onclick="return confirm(\'' .. translate("Delete this account?") .. '\')">' ..
		translate("Delete") .. '</a>'
end

function m.on_after_commit(self)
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

	if not fs.writefile(PSW_FILE, content) then
		self.message = translate("Failed to write the password file.")
		return
	end

	sys.call("chmod 600 " .. PSW_FILE .. " >/dev/null 2>&1")
	self.message = translate("Password file updated. New connections will use the new accounts.")
end

return m
