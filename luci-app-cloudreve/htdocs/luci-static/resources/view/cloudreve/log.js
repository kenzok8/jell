'use strict';
'require view';
'require dom';
'require poll';
'require rpc';
'require ui';

var callGetLogs = rpc.declare({
	object: 'luci.cloudreve',
	method: 'get_logs',
	params: [ 'lines', 'level', 'keyword' ],
	expect: { '': {} }
});

var callClearLogs = rpc.declare({
	object: 'luci.cloudreve',
	method: 'clear_logs',
	expect: { '': {} }
});

function formatSize(bytes) {
	var n = Number(bytes) || 0;
	if (n <= 0)
		return '0 B';
	if (n < 1024)
		return n + ' B';
	if (n < 1048576)
		return (n / 1024).toFixed(1) + ' KB';
	return (n / 1048576).toFixed(2) + ' MB';
}

function levelColor(level) {
	switch (level) {
		case 'error':
			return '#f87171';
		case 'warning':
			return '#fbbf24';
		case 'debug':
			return '#94a3b8';
		case 'info':
			return '#38bdf8';
		default:
			return '#e2e8f0';
	}
}

return view.extend({
	handleSaveApply: null,
	handleSave: null,
	handleReset: null,

	load: function() {
		return callGetLogs('200', 'all', '').catch(function() {
			return { entries: [] };
		});
	},

	render: function(initialData) {
		var state = {
			lines: '200',
			level: 'all',
			keyword: '',
			order: 'asc',
			autoRefresh: true,
			rawText: ''
		};

		var metaLabel = E('span', { 'style': 'font-size:12px;opacity:0.8;' }, '');
		var hintBanner = E('div', { 'style': 'margin-bottom:10px;' });
		var logBox = E('div', {
			'id': 'cloudreve-log-viewer',
			'style': 'background:#0f172a;color:#e2e8f0;font-family:ui-monospace,SFMono-Regular,Menlo,Monaco,Consolas,monospace;' +
				'font-size:12.5px;line-height:1.55;padding:12px 14px;border-radius:6px;height:520px;overflow:auto;' +
				'white-space:pre-wrap;word-break:break-all;border:1px solid rgba(148,163,184,0.25);'
		});

		var clearBtn = E('button', {
			'type': 'button',
			'class': 'btn cbi-button cbi-button-reset',
			'click': function() {
				return callClearLogs().then(function(res) {
					if (res && res.result) {
						ui.addTimeLimitedNotification(null, E('p', _('Log file cleared.')), 3000, 'info');
						return refreshLogs(true);
					} else {
						ui.addNotification(null, E('p', _('Failed to clear log file.')), 'error');
					}
				});
			}
		}, _('Clear Logs'));

		function renderLogContent(res, scrollBottom) {
			res = res || {};
			metaLabel.textContent = _('Log File: %s (%s)').format(res.log_file || '/var/log/cloudreve.log', formatSize(res.log_size || 0)) +
				'  |  ' + _('Matched Lines: %d').format(res.total || 0);

			if (res.admin_password_hint) {
				dom.content(hintBanner, E('div', {
					'class': 'alert-message notice',
					'style': 'padding:8px 12px;margin:0;font-size:13px;'
				}, _('Detected Cloudreve v3 initial admin password in logs: %s').format(res.admin_password_hint)));
			} else {
				dom.content(hintBanner, E('div', {
					'style': 'padding:7px 12px;border-radius:4px;font-size:12px;background:rgba(56,189,248,0.1);border-left:3px solid #0284c7;'
				}, _('Tip: On Cloudreve v4, the first account registered in the Web UI automatically becomes Administrator.')));
			}

			var entries = Array.isArray(res.entries) ? res.entries.slice() : [];
			if (state.order === 'desc')
				entries.reverse();

			state.rawText = entries.map(function(e) { return e.text; }).join('\n');

			if (entries.length === 0) {
				dom.content(logBox, E('div', { 'style': 'color:#94a3b8;font-style:italic;' }, _('No log entries found.')));
				return;
			}

			var wasNearBottom = (logBox.scrollHeight - logBox.scrollTop - logBox.clientHeight) < 48;

			var nodes = entries.map(function(item) {
				return E('div', {
					'style': 'color:' + levelColor(item.level) + ';padding:1px 0;border-bottom:1px solid rgba(148,163,184,0.06);'
				}, item.text);
			});

			dom.content(logBox, nodes);

			if (state.order === 'asc' && (scrollBottom || wasNearBottom))
				logBox.scrollTop = logBox.scrollHeight;
			else if (state.order === 'desc' && scrollBottom)
				logBox.scrollTop = 0;
		}

		function refreshLogs(scrollBottom) {
			return callGetLogs(String(state.lines), state.level, state.keyword).then(function(res) {
				renderLogContent(res, scrollBottom);
			});
		}

		var levelSelect = E('select', {
			'class': 'cbi-input-select',
			'style': 'width:auto;min-width:110px;',
			'change': function(ev) {
				state.level = ev.target.value;
				refreshLogs(true);
			}
		}, [
			E('option', { 'value': 'all' }, _('All Levels')),
			E('option', { 'value': 'error' }, _('Error')),
			E('option', { 'value': 'warning' }, _('Warning')),
			E('option', { 'value': 'info' }, _('Info')),
			E('option', { 'value': 'debug' }, _('Debug'))
		]);

		var linesSelect = E('select', {
			'class': 'cbi-input-select',
			'style': 'width:auto;min-width:100px;',
			'change': function(ev) {
				state.lines = ev.target.value;
				refreshLogs(true);
			}
		}, [
			E('option', { 'value': '100' }, _('100 Lines')),
			E('option', { 'value': '200', 'selected': 'selected' }, _('200 Lines')),
			E('option', { 'value': '500' }, _('500 Lines')),
			E('option', { 'value': '1000' }, _('1000 Lines'))
		]);

		var orderSelect = E('select', {
			'class': 'cbi-input-select',
			'style': 'width:auto;min-width:130px;',
			'change': function(ev) {
				state.order = ev.target.value;
				refreshLogs(true);
			}
		}, [
			E('option', { 'value': 'asc' }, _('Oldest First')),
			E('option', { 'value': 'desc' }, _('Newest First'))
		]);

		var searchTimer = null;
		var keywordInput = E('input', {
			'type': 'text',
			'class': 'cbi-input-text',
			'style': 'width:180px;',
			'placeholder': _('Filter keyword...'),
			'input': function(ev) {
				state.keyword = ev.target.value || '';
				if (searchTimer)
					clearTimeout(searchTimer);
				searchTimer = setTimeout(function() {
					refreshLogs(false);
				}, 250);
			}
		});

		var autoCheck = E('input', {
			'type': 'checkbox',
			'checked': 'checked',
			'style': 'margin-right:5px;vertical-align:middle;',
			'change': function(ev) {
				state.autoRefresh = !!ev.target.checked;
			}
		});

		var refreshBtn = E('button', {
			'type': 'button',
			'class': 'btn cbi-button cbi-button-reload',
			'click': function() {
				return refreshLogs(true);
			}
		}, _('Refresh'));

		var copyBtn = E('button', {
			'type': 'button',
			'class': 'btn cbi-button',
			'click': function() {
				if (!state.rawText)
					return;
				if (navigator.clipboard && navigator.clipboard.writeText) {
					navigator.clipboard.writeText(state.rawText).then(function() {
						ui.addTimeLimitedNotification(null, E('p', _('Logs copied to clipboard.')), 2500, 'info');
					});
				} else {
					var ta = E('textarea', { 'style': 'position:fixed;opacity:0;' }, state.rawText);
					document.body.appendChild(ta);
					ta.select();
					document.execCommand('copy');
					document.body.removeChild(ta);
					ui.addTimeLimitedNotification(null, E('p', _('Logs copied to clipboard.')), 2500, 'info');
				}
			}
		}, _('Copy'));

		var downloadBtn = E('button', {
			'type': 'button',
			'class': 'btn cbi-button cbi-button-save',
			'click': function() {
				var blob = new Blob([ state.rawText || '' ], { type: 'text/plain;charset=utf-8' });
				var url = URL.createObjectURL(blob);
				var a = E('a', {
					'href': url,
					'download': 'cloudreve-' + new Date().toISOString().slice(0, 19).replace(/[:T]/g, '-') + '.log'
				});
				document.body.appendChild(a);
				a.click();
				document.body.removeChild(a);
				URL.revokeObjectURL(url);
			}
		}, _('Download'));

		renderLogContent(initialData, true);

		poll.add(function() {
			if (!state.autoRefresh)
				return Promise.resolve();
			return refreshLogs(false);
		}, 4);

		return E('div', { 'class': 'cbi-map' }, [
			E('h2', {}, _('Cloudreve Log')),
			E('div', { 'class': 'cbi-section', 'style': 'padding:14px 18px;' }, [
				hintBanner,
				E('div', {
					'style': 'display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:10px;margin-bottom:10px;'
				}, [
					E('div', { 'style': 'display:flex;flex-wrap:wrap;align-items:center;gap:8px;' }, [
						levelSelect,
						linesSelect,
						orderSelect,
						keywordInput,
						E('label', { 'style': 'display:inline-flex;align-items:center;font-size:13px;margin-left:4px;cursor:pointer;' }, [
							autoCheck,
							_('Auto Refresh')
						])
					]),
					E('div', { 'style': 'display:flex;flex-wrap:wrap;align-items:center;gap:6px;' }, [
						refreshBtn,
						copyBtn,
						downloadBtn,
						clearBtn
					])
				]),
				E('div', { 'style': 'margin-bottom:6px;' }, [ metaLabel ]),
				logBox
			])
		]);
	}
});
