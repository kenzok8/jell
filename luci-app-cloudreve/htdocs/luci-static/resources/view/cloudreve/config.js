'use strict';
'require view';
'require dom';
'require form';
'require poll';
'require rpc';
'require uci';
'require ui';

var callStatus = rpc.declare({
	object: 'luci.cloudreve',
	method: 'get_status',
	expect: { '': {} }
});

var callListMounts = rpc.declare({
	object: 'luci.cloudreve',
	method: 'list_mounts',
	expect: { mounts: [] }
});

var callServiceAction = rpc.declare({
	object: 'luci.cloudreve',
	method: 'service_action',
	params: [ 'action' ],
	expect: { '': {} }
});

function formatBytes(bytes) {
	var n = Number(bytes) || 0;
	if (n <= 0)
		return '0 B';
	var units = [ 'B', 'KB', 'MB', 'GB', 'TB' ];
	var idx = 0;
	while (n >= 1024 && idx < units.length - 1) {
		n /= 1024;
		idx++;
	}
	return (idx === 0 ? String(n) : n.toFixed(idx >= 3 ? 2 : 1)) + ' ' + units[idx];
}

function formatDuration(sec) {
	var s = Math.max(0, Math.floor(Number(sec) || 0));
	var d = Math.floor(s / 86400);
	s %= 86400;
	var h = Math.floor(s / 3600);
	s %= 3600;
	var m = Math.floor(s / 60);
	s %= 60;
	var parts = [];
	if (d > 0)
		parts.push(d + 'd');
	if (h > 0 || d > 0)
		parts.push(h + 'h');
	if (m > 0 || h > 0 || d > 0)
		parts.push(m + 'm');
	parts.push(s + 's');
	return parts.join(' ');
}

function buildWebUrl(status) {
	var proto = status.https ? 'https:' : 'http:';
	var host = window.location.hostname;
	if (host.indexOf(':') !== -1 && host.charAt(0) !== '[')
		host = '[' + host + ']';
	var port = status.port || 5212;
	return proto + '//' + host + ':' + port;
}

function handleAction(action, statusNode) {
	return callServiceAction(action).then(function(res) {
		if (!res || !res.result) {
			ui.addNotification(null, E('p', _('Service action failed: %s').format(res && res.error ? res.error : action)), 'error');
		}
		return callStatus().then(function(st) {
			if (statusNode)
				dom.content(statusNode, renderStatusCard(st, statusNode));
		});
	}).catch(function(err) {
		ui.addNotification(null, E('p', _('RPC error: %s').format(err.message || String(err))), 'error');
	});
}

function renderStatusCard(status, statusNode) {
	var running = !!status.running;
	var binExists = status.bin_exists !== false;
	var storage = status.storage || {};

	var badgeStyle = 'display:inline-block;padding:2px 10px;border-radius:12px;font-weight:600;font-size:12px;margin-right:10px;' +
		(running
			? 'background:#dcfce7;color:#166534;border:1px solid #86efac;'
			: 'background:#fee2e2;color:#991b1b;border:1px solid #fca5a5;');

	var metaItems = [];
	if (status.version)
		metaItems.push(_('Version') + ': v' + status.version);
	else if (status.cli_mode)
		metaItems.push(_('Core') + ': ' + status.cli_mode.toUpperCase());

	if (running) {
		if (status.pid)
			metaItems.push('PID: ' + status.pid);
		if (status.rss_bytes > 0)
			metaItems.push(_('Memory') + ': ' + formatBytes(status.rss_bytes));
		if (status.uptime >= 0)
			metaItems.push(_('Uptime') + ': ' + formatDuration(status.uptime));
	}

	if (storage.path) {
		var diskText = _('Data Dir') + ': ' + storage.path;
		if (storage.total_bytes > 0)
			diskText += ' (' + _('Free') + ' ' + formatBytes(storage.avail_bytes) + ' / ' + formatBytes(storage.total_bytes) + ')';
		metaItems.push(diskText);
	}

	var alerts = [];
	if (!binExists) {
		alerts.push(E('div', {
			'class': 'alert-message warning',
			'style': 'margin:10px 0 0 0;padding:8px 12px;font-size:13px;'
		}, _('Cloudreve executable not found at %s.').format(status.bin_path || '/usr/bin/cloudreve')));
	}

	if (storage.on_flash) {
		alerts.push(E('div', {
			'style': 'margin:8px 0 0 0;padding:6px 10px;border-radius:4px;font-size:12px;background:rgba(245,158,11,0.12);border-left:3px solid #f59e0b;'
		}, _('Router Flash Notice: Data directory (%s) is on internal flash. Switching to external storage (/mnt/...) is recommended.').format(storage.path)));
	}

	var buttons = [];
	if (running) {
		buttons.push(E('button', {
			'type': 'button',
			'class': 'btn cbi-button cbi-button-apply',
			'style': 'margin-right:6px;',
			'click': function() {
				window.open(buildWebUrl(status), '_blank', 'noopener');
			}
		}, _('Open Web Interface')));
	}

	if (!running) {
		buttons.push(E('button', {
			'type': 'button',
			'class': 'btn cbi-button cbi-button-action',
			'style': 'margin-right:6px;',
			'disabled': !binExists ? 'disabled' : null,
			'click': ui.createHandlerFn(this, function() {
				return handleAction('start', statusNode);
			})
		}, _('Start')));
	} else {
		buttons.push(E('button', {
			'type': 'button',
			'class': 'btn cbi-button cbi-button-reload',
			'style': 'margin-right:6px;',
			'click': ui.createHandlerFn(this, function() {
				return handleAction('restart', statusNode);
			})
		}, _('Restart')));

		buttons.push(E('button', {
			'type': 'button',
			'class': 'btn cbi-button cbi-button-reset',
			'click': ui.createHandlerFn(this, function() {
				return handleAction('stop', statusNode);
			})
		}, _('Stop')));
	}

	return E('div', { 'style': 'display:flex;flex-direction:column;gap:6px;' }, [
		E('div', { 'style': 'display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:10px;' }, [
			E('div', { 'style': 'display:flex;flex-wrap:wrap;align-items:center;gap:6px;' }, [
				E('span', { 'style': badgeStyle }, running ? _('RUNNING') : _('NOT RUNNING')),
				E('span', { 'style': 'font-size:13px;opacity:0.85;' }, metaItems.join('  |  '))
			]),
			E('div', { 'style': 'display:flex;flex-wrap:wrap;align-items:center;' }, buttons)
		])
	].concat(alerts));
}

return view.extend({
	load: function() {
		return Promise.all([
			uci.load('cloudreve'),
			callStatus().catch(function() { return {}; }),
			callListMounts().catch(function() { return []; })
		]);
	},

	render: function(data) {
		var status = data[1] || {};
		var mounts = Array.isArray(data[2]) ? data[2] : [];

		var m = new form.Map('cloudreve', _('Cloudreve'),
			_('Self-hosted file management and sharing system. Storage policies, users, WebDAV, and offline downloaders are managed inside the Cloudreve Web UI.'));

		var statusSection = m.section(form.NamedSection, '_status');
		statusSection.anonymous = true;
		statusSection.render = function() {
			var statusBox = E('div', { 'id': 'cloudreve-status-box' });
			dom.content(statusBox, renderStatusCard(status, statusBox));

			poll.add(function() {
				return callStatus().then(function(st) {
					dom.content(statusBox, renderStatusCard(st, statusBox));
				});
			}, 5);

			return E('div', { 'class': 'cbi-section', 'style': 'padding:14px 18px;margin-bottom:14px;' }, [
				statusBox
			]);
		};

		var s = m.section(form.TypedSection, 'cloudreve');
		s.anonymous = true;
		s.addremove = false;

		var o;

		o = s.option(form.Flag, 'enabled', _('Enable'));
		o.rmempty = false;

		o = s.option(form.Value, 'port', _('Listen Port'));
		o.datatype = 'port';
		o.default = '5212';
		o.placeholder = '5212';
		o.rmempty = false;

		o = s.option(form.Flag, 'open_firewall', _('Allow Access from WAN'),
			_('Automatically open the listen port on WAN via fw4 while Cloudreve is running.'));
		o.default = '0';
		o.rmempty = false;

		o = s.option(form.Flag, 'enable_ssl', _('Enable HTTPS'));
		o.default = '0';

		o = s.option(form.Value, 'ssl_cert', _('SSL Certificate Path'));
		o.depends('enable_ssl', '1');
		o.placeholder = '/etc/cloudreve/cert.pem';
		o.rmempty = false;

		o = s.option(form.Value, 'ssl_key', _('SSL Private Key Path'));
		o.depends('enable_ssl', '1');
		o.placeholder = '/etc/cloudreve/key.pem';
		o.rmempty = false;

		o = s.option(form.Value, 'data_dir', _('Data Directory'),
			_('Stores conf.ini, SQLite database, and local uploads. External storage (/mnt/...) is automatically waited for at boot; custom sections in conf.ini are preserved.'));
		o.default = '/etc/cloudreve';
		o.rmempty = false;
		o.value('/etc/cloudreve', '/etc/cloudreve (' + _('Router Flash') + ')');
		mounts.forEach(function(mnt) {
			if (mnt.is_external && mnt.mountpoint) {
				var target = mnt.mountpoint.replace(/\/+$/, '') + '/cloudreve';
				var label = target + ' (' + mnt.fstype + (mnt.avail_bytes > 0 ? ', ' + _('Free') + ' ' + formatBytes(mnt.avail_bytes) : '') + ')';
				o.value(target, label);
			}
		});

		o = s.option(form.Value, 'temp_dir', _('Temp Directory'),
			_('Used for upload chunks and archive tasks. Defaults to RAM (/tmp) to avoid flash wear; switch to external disk for multi-GB uploads.'));
		o.default = '/tmp/cloudreve/temp';
		o.placeholder = '/tmp/cloudreve/temp';
		o.optional = true;
		o.value('/tmp/cloudreve/temp', '/tmp/cloudreve/temp (' + _('RAM tmpfs') + ')');
		mounts.forEach(function(mnt) {
			if (mnt.is_external && mnt.mountpoint) {
				var target = mnt.mountpoint.replace(/\/+$/, '') + '/cloudreve/temp';
				o.value(target, target);
			}
		});

		o = s.option(form.Value, 'bin_path', _('Binary Path'),
			_('Supports placing the Cloudreve executable on external storage on small-ROM routers.'));
		o.default = '/usr/bin/cloudreve';
		o.placeholder = '/usr/bin/cloudreve';
		o.rmempty = false;

		o = s.option(form.Value, 'gomemlimit', _('Memory Limit (GOMEMLIMIT)'),
			_('Caps Go heap memory on low-RAM routers to prevent OOM during heavy transfers.'));
		o.value('', _('Unlimited'));
		o.value('128MiB', '128MiB');
		o.value('256MiB', '256MiB');
		o.value('512MiB', '512MiB');
		o.value('1024MiB', '1024MiB');
		o.optional = true;
		o.validate = function(section_id, value) {
			if (!value)
				return true;
			if (/^[0-9]+(B|KiB|MiB|GiB)?$/.test(value))
				return true;
			return _('Expecting Go memory size format such as 256MiB or 512MiB');
		};

		o = s.option(form.ListValue, 'log_level', _('Log Level'));
		o.value('info', _('Info'));
		o.value('warning', _('Warning'));
		o.value('error', _('Error'));
		o.value('debug', _('Debug'));
		o.default = 'info';

		return m.render();
	}
});
