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

local conffile      = "/var/openvpn.log"
local conffile_pass = "/etc/openvpn/openvpn-password.log"
local clean_conf    = "/etc/openvpn/log-clean.settings"
local clean_last    = "/etc/openvpn/log-clean.last"
local clean_bin     = "/usr/libexec/openvpn/log-clean"

f = SimpleForm("logview", translate("OpenVPN Logs"), translate("Runtime log and optional scheduled cleanup."))

t1 = f:field(TextValue, "conf_file_log")
t1.rmempty = true
t1.rows = 20
t1.css_style = "width: 95vw !important;"
function t1.cfgvalue()
	return fs.readfile(conffile) or ""
end
t1.readonly = "readonly"
t1.description = translate("OpenVPN Log File")

t2 = f:field(TextValue, "conf_logread")
t2.rmempty = true
t2.rows = 20
t2.css_style = "width: 95vw !important;"
function t2.cfgvalue()
	local log_output = ""
	local handle = io.popen("logread | grep -i openvpn | tail -n 300")
	if handle then
		log_output = handle:read("*a")
		handle:close()
	end
	return log_output or ""
end
t2.readonly = "readonly"
t2.description = translate("OpenVPN Logread Output (last 300 lines)")

t3 = f:field(TextValue, "conf_file_pass_log")
t3.rmempty = true
t3.rows = 20
t3.css_style = "width: 95vw !important;"
function t3.cfgvalue()
	return fs.readfile(conffile_pass) or ""
end
t3.readonly = "readonly"
t3.description = translate("OpenVPN Password Log File")

-- 定期清理：只清空 OpenVPN 自己的日志文件；系统 logread 不能单独清空。
local clean_interval = f:field(ListValue, "clean_interval", translate("Scheduled cleanup"))
clean_interval:value("0", translate("Disabled"))
clean_interval:value("1", translate("Daily"))
clean_interval:value("7", translate("Weekly"))
clean_interval:value("30", translate("Monthly"))
clean_interval.forcewrite = true
clean_interval.description = translate("Periodically truncates the OpenVPN log files. The system logread buffer cannot be cleared separately.")
function clean_interval.cfgvalue(self, section)
	local value = (fs.readfile(clean_conf) or ""):gsub("%s+", "")
	if value == "1" or value == "7" or value == "30" then
		return value
	end
	return "0"
end
function clean_interval.write(self, section, value)
	if value ~= "1" and value ~= "7" and value ~= "30" then
		value = "0"
	end

	fs.writefile(clean_conf, value .. "\n")

	local tmp = "/tmp/openvpn-log-clean.cron"
	local handle = io.popen("crontab -l 2>/dev/null | grep -v 'openvpn-log-clean'")
	local content = handle and handle:read("*a") or ""
	if handle then
		handle:close()
	end

	if value ~= "0" then
		content = content .. "15 4 * * * " .. clean_bin ..
			" --cron >/dev/null 2>&1 # openvpn-log-clean\n"
	end

	local out = io.open(tmp, "w")
	if out then
		out:write(content)
		out:close()
		sys.call("crontab " .. tmp .. " >/dev/null 2>&1")
		os.remove(tmp)
	end

	sys.call("/etc/init.d/cron enable >/dev/null 2>&1")
	sys.call("/etc/init.d/cron restart >/dev/null 2>&1")
end

local clean_btn = f:field(Button, "clean_now", translate("Clean now"))
clean_btn.inputstyle = "apply"
clean_btn.description = translate("Truncate the OpenVPN log files immediately.")
function clean_btn.write(self, section)
	sys.call(clean_bin .. " --now")
end

local clean_last_field = f:field(DummyValue, "clean_last", translate("Last cleanup"))
function clean_last_field.cfgvalue(self, section)
	local value = tonumber(fs.readfile(clean_last) or "")
	return value and os.date("%Y-%m-%d %H:%M:%S", value) or translate("Never")
end

local log_size = f:field(DummyValue, "log_size", translate("Current log size"))
function log_size.cfgvalue(self, section)
	local function size(path)
		local st = fs.stat(path)
		return st and st.size or 0
	end
	return string.format("OpenVPN: %.1f KB | Login: %.1f KB",
		size("/tmp/openvpn.log") / 1024, size(conffile_pass) / 1024)
end

t4 = f:field(TextValue, "ifconfig_tun")
t4.rmempty = true
t4.rows = 10
t4.css_style = "width: 95vw !important;"
function t4.cfgvalue()
	local ifconfig_output = ""
	local handle = io.popen("ifconfig | grep -A 6 '^tun' 2>/dev/null")
	if handle then
		ifconfig_output = handle:read("*a")
		handle:close()
	end
	return ifconfig_output or translate("No tun interfaces found")
end
t4.readonly = "readonly"
t4.description = translate("All tun Interfaces Configuration")

return f
