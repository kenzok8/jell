'use strict';
'require baseclass';
'require dom';
'require vantage.fmt as fmt';
'require vantage.series as series';
'require vantage.kit as kit';

/* Throughput small-multiples chart: shared time axis (built once per span and
   fitted on layout/unfold/font load), SVG curves and interactive crosshair. */

var sampleMs = kit.sampleMs;
var WINDOW_MS = kit.WINDOW_MS;
var icon = kit.icon;
var svgRoot = kit.svgRoot;
var svgPath = kit.svgPath;
var fadeFill = kit.fadeFill;
var dirKey = kit.dirKey;
var dirArrow = kit.dirArrow;
var pos = kit.pos;
var txt = kit.txt;
var lineKey = kit.lineKey;
var gapMs = kit.gapMs;
var rateUnit = kit.rateUnit;
var bitsLabel = kit.bitsLabel;
var spanAgo = kit.spanAgo;
var spanShort = kit.spanShort;
var rateFinite = kit.rateFinite;
var lineBad = kit.lineBad;
var explainUnreliable = kit.explainUnreliable;
var shortUnreliable = kit.shortUnreliable;

/* The cursor snaps to the closest stop where the line is unbroken (and
   past its newest one), and in a gap only right beside one. */
function stopAt(data, t) {
	var i = series.nearest(data, t);
	if (i < 0) return null;
	var off = t - data[i][0], next = data[i + (off > 0 ? 1 : -1)];
	var apart = next ? Math.abs(next[0] - data[i][0]) : off > 0 ? off : Infinity;
	return apart <= gapMs() || Math.abs(off) <= sampleMs() / 2 + 500 ? data[i] : null;
}

/* What a series last read at a stop: one slower than the others still has
   its latest reading there, up to a poll old, or as long as its own line
   runs on. Do not assign the following poll's failover or rates to this
   stop. */
function readingAt(data, t) {
	var i = series.nearest(data, t);
	if (i >= 0 && data[i][0] > t) i--;
	if (i < 0) return null;
	var next = data[i + 1];
	return t - data[i][0] <= sampleMs() || (next && next[0] - data[i][0] <= gapMs()) ? data[i] : null;
}

function markers(row, meta, t, down, up) {
	var visible = t != null && t >= meta.t0 && t <= meta.t1;
	row.dotD.hidden = !visible || !rateFinite(down);
	row.dotU.hidden = !visible || !rateFinite(up);
	if (!visible) return;
	var x = (t - meta.t0) / (meta.t1 - meta.t0) * 100;
	if (!row.dotD.hidden) pos(row.dotD, x, row.g.dn.frac(down) * 100);
	if (!row.dotU.hidden) pos(row.dotU, x, row.g.up.frac(up) * 100);
}

function stamp(t) { return new Date(t).toLocaleTimeString(); }

var METHODS = {
	/* ------------------------------------------------------------ chart */

	buildChart: function() {
		var self = this, el = this.el;
		el.chartSub = E('span', { 'class': 'vt-chart-sub vt-tn' });
		el.chartRows = E('div', { 'class': 'vt-mults' });
		el.chartCursor = E('div', { 'class': 'vt-cursor', 'hidden': 'hidden' });
		el.chartTip = E('div', { 'class': 'vt-tip', 'hidden': 'hidden' });
		el.chartOver = E('div', { 'class': 'vt-mult-over', 'aria-hidden': 'true' }, [ el.chartCursor, el.chartTip ]);
		el.chartX = E('div', { 'class': 'vt-mult-x', 'aria-hidden': 'true' });
		var plot = E('div', { 'class': 'vt-mult-wrap', 'tabindex': '0', 'role': 'group',
			'aria-label': _('Throughput per link. Select a point or use the arrow keys to inspect it. Escape returns to live.') }, [ el.chartRows, el.chartOver, el.chartX ]);
		plot.addEventListener('pointermove', function(ev) { self.chartPointer(ev); });
		plot.addEventListener('pointerleave', function() { if (!self.ui.hover || self.ui.hover.t == null) self.chartHide(); });
		plot.addEventListener('click', function(ev) { self.chartPick(ev); });
		plot.addEventListener('keydown', function(ev) { self.chartKey(ev); });
		plot.addEventListener('blur', function() { if (!self.ui.inspect) self.chartHide(); });
		el.plot = plot;
		el.chartLive = E('p', { 'class': 'vt-sr', 'aria-live': 'polite' });
		function leave() { self.chartHide(); plot.focus({ preventScroll: true }); }
		el.inspectOpen = E('button', { 'type': 'button', 'class': 'vt-btn vt-btn-ghost vt-inspect-open',
			'aria-expanded': 'false', 'aria-label': _('Inspect', 'vantage'), 'title': _('Inspect', 'vantage'),
			'click': function() {
				if (self.ui.inspect) leave();
				else { plot.focus({ preventScroll: true }); self.chartPick(); }
			} }, [ icon('search'), E('span', {}, [ _('Inspect', 'vantage') ]) ]);
		el.inspection = E('section', { 'class': 'vt-inspection vt-probe', 'hidden': 'hidden',
			'keydown': function(ev) { if (ev.key === 'Escape') { ev.stopPropagation(); leave(); } } }, [
			E('div', { 'class': 'vt-inspect-head vt-tools' }, [
				el.inspectTime = E('strong', { 'class': 'vt-tn' }),
				E('button', { 'type': 'button', 'class': 'vt-btn', 'click': leave }, [ _('Back to live', 'vantage') ])
			]),
			el.inspectBody = E('div', { 'class': 'vt-inspect-body' })
		]);
		return this.foldable('chart', E('section', { 'class': 'vt-tile vt-chart', 'aria-label': _('Throughput', 'vantage') }, [
			E('header', { 'class': 'vt-tile-head' }, [
				E('h3', { 'class': 'vt-tile-title' }, [ icon('pulse'), E('span', {}, [ _('Throughput', 'vantage') ]), el.chartSub ]),
				E('div', { 'class': 'vt-tile-extra' }, [
					E('span', { 'class': 'vt-legend vt-dir-legend' }, [
						E('span', { 'class': 'vt-legend-item' }, [ dirKey('dn'), E('span', {}, [ _('Download', 'vantage') ]) ]),
						E('span', { 'class': 'vt-legend-item' }, [ dirKey('up'), E('span', {}, [ _('Upload', 'vantage') ]) ])
					]),
					el.inspectOpen, this.foldButton('chart', _('Show or hide the throughput chart'))
				])
			]),
			plot,
			el.inspection,
			el.chartLive
		]));
	},

	/* one small multiple per link: the uplink, the other lines to the
	   internet, then each radio, each with
	   its own y scale (a busy uplink would flatten an idle radio), on a
	   shared time axis and crosshair. Download (towards the clients) and
	   upload each keep their direction's colour; how they share the plot
	   is the viewer's chart style (series.chartGeom). Columns of a
	   history point [ t, rx, tx ]: the uplink receives what clients
	   download, a radio sends it. */
	chartSeries: function() {
		var m = this.m, st = this.st || {};
		function upRow(line, main) {
			var key = line ? lineKey(line) : 'uplink';
			var r = line ? (main ? st.uplinkRate : st.extraRates && st.extraRates[key]) : null;
			var bad = lineBad(line, st, main), badDn = (bad && bad.rx) || null, badUp = (bad && bad.tx) || null;
			var liveDn = !badDn && !!(r && rateFinite(r.rx)), liveUp = !badUp && !!(r && rateFinite(r.tx));
			return {
				key: key,
				label: line ? _('Uplink %s').format(line.dev) : _('Uplink', 'vantage'),
				dn: 1, up: 2,
				live: liveDn || liveUp,
				liveDn: liveDn, liveUp: liveUp,
				badDn: badDn, badUp: badUp
			};
		}
		var list = [ upRow(m.uplink, true) ];
		this.extraLines().forEach(function(x) { list.push(upRow(x, false)); });
		var bands = Object.create(null), channels = Object.create(null);
		m.radios.forEach(function(r) {
			bands[r.band] = (bands[r.band] || 0) + 1;
			var k = r.band + ':' + r.channel;
			channels[k] = (channels[k] || 0) + 1;
		});
		m.radios.forEach(function(r) {
			var live = !!(st.radioRates && st.radioRates[r.id]);
			var label = _('%s radio').format(r.bandLabel);
			if (bands[r.band] > 1) label = r.bandLabel + ' · ' +
				(r.channel && channels[r.band + ':' + r.channel] === 1 ? _('Ch %d').format(r.channel) : fmt.safeText(r.id, 32));
			list.push({ key: r.id, label: label, dn: 2, up: 1,
				live: live, liveDn: live, liveUp: live, badDn: null, badUp: null });
		});
		return list;
	},

	paintChart: function() {
		if (this.hiddenChart) return;
		var el = this.el, net = this.st.hist.net, W = 600, H = 100, now = Date.now(), style = this.chartStyle;
		var list = this.chartSeries();
		/* sample times follow the device's clock (model.sampleClock) and
		   can run ahead of the browser's: the axis ends at the newest one */
		list.forEach(function(s) { var h = net[s.key]; if (h && h.length) now = Math.max(now, h[h.length - 1][0]); });

		/* always the full five minutes: while history collects, the lines
		   start part way across and the minute labels stay where they are
		   (a span that grew with the history moved them every poll, #71) */
		var dm = series.domain(list.map(function(s) { return net[s.key]; }), now, WINDOW_MS, WINDOW_MS);
		/* history keeps only samples newer than the window, so its oldest is
		   up to one poll short of five minutes: allow two polls, or the
		   subtitle flips to "collecting" with a full history */
		var step = sampleMs();
		dm.full = dm.age >= WINDOW_MS - 2 * step;
		function subtitle(n) {
			txt(el.chartSub, dm.full ? _('last 5 min')
				: n < 2 ? _('collecting · first samples') : _('collecting · %s of data').format(spanShort(dm.age)));
		}
		/* The title stays visible on a folded phone tile. Defer the SVGs
		   until the plot itself is shown, keeping the data in history. */
		if (this.chartFolded) {
			this.chartDue = true;
			subtitle(list.some(function(s) { return Math.max(series.stats(net[s.key], s.dn, dm.t0).n, series.stats(net[s.key], s.up, dm.t0).n) >= 2; }) ? 2 : 0);
			return;
		}
		this.chartDue = false;
		var ticks = [];
		for (var k = 1; k * 60000 < dm.span - 20000; k++) ticks.push(k);
		var rows = [], samples = 0;
		this.chartMeta = { t0: dm.t0, t1: dm.t1, rows: rows };

		dom.content(el.chartRows, list.map(function(s) {
			var d = (net[s.key] || []).filter(function(p) { return p[0] >= dm.t0 - step; });
			var sd = series.stats(d, s.dn, dm.t0), su = series.stats(d, s.up, dm.t0), sn = Math.max(sd.n, su.n);
			/* A recent point can predate a counter reset or source change.
			   Keep it on the curve and out of the live readout/markers. */
			var last = d.length ? d[d.length - 1] : null, near = !!(last && now - last[0] < 3 * step);
			var freshDn = !!(near && s.liveDn && rateFinite(last[s.dn]));
			var freshUp = !!(near && s.liveUp && rateFinite(last[s.up]));
			var bothBad = !!(s.badDn && s.badUp);
			var g = series.chartGeom(style, sd.peak, su.peak, rateUnit()), pk = fmt.rateParts(sd.peak, su.peak);
			samples = Math.max(samples, sn);

			var svg = svgRoot('vt-mult-svg', '0 0 ' + W + ' ' + H);
			svg.setAttribute('preserveAspectRatio', 'none');
			/* lines keep half a unit inside the box, or the edge ones get cut */
			var yAt = function(f) { return Math.max(0.5, Math.min(H - 0.5, f * H)).toFixed(1); };
			svg.appendChild(svgPath(g.grid.map(function(f) { return 'M0 ' + yAt(f) + 'H' + W; }).join(''), 'vt-chart-grid'));
			ticks.forEach(function(k) {
				var x = (1 - k * 60000 / dm.span) * W;
				svg.appendChild(svgPath('M' + x.toFixed(1) + ' 0V' + H, 'vt-chart-vgrid'));
			});
			var segD = series.trace(d, s.dn, dm.t0, dm.t1, W, H, gapMs(), g.dn.frac);
			var segU = series.trace(d, s.up, dm.t0, dm.t1, W, H, gapMs(), g.up.frac);
			[ [ segD, g.dn, '' ], [ segU, g.up, ' vt-dir-up' ] ].forEach(function(h) {
				var area = svgPath(series.curveArea(h[0], h[1].base * H), 'vt-series-area' + h[2]);
				area.setAttribute('fill', fadeFill(svg, h[1].flip, h[2].trim()));
				svg.appendChild(area);
				svg.appendChild(svgPath(series.curvePath(h[0]), 'vt-series-line' + h[2]));
			});
			svg.appendChild(svgPath(g.axis.map(function(f) { return 'M0 ' + yAt(f) + 'H' + W; }).join(''), 'vt-chart-mid'));

			function tailDot(segs, cls, on) {
				var tail = segs.length ? segs[segs.length - 1] : null, pt = tail && tail[tail.length - 1];
				return pt && on ? pos(E('span', { 'class': 'vt-sk-dot' + cls }), pt[0] / W * 100, pt[1] / H * 100) : '';
			}
			function scaleLabel(l) {
				var lab = E('span', { 'class': 'vt-mult-max vt-tn' + (l.below ? ' vt-mult-max-below' : '') },
					(l.dir ? [ dirArrow(l.dir), ' ' ] : []).concat([ bitsLabel(l.v) ]));
				lab.style.top = (l.at * 100).toFixed(1) + '%';
				return lab;
			}
			/* stretches without samples, so a gap reads as missing data */
			function gapBand(gp) {
				var b = E('span', { 'class': 'vt-mult-gap' }, gp[1] - gp[0] > .12 ? [ E('span', {}, [ _('no data', 'vantage') ]) ] : []);
				b.style.left = (gp[0] * 100).toFixed(2) + '%';
				b.style.width = ((gp[1] - gp[0]) * 100).toFixed(2) + '%';
				return b;
			}
			var dotD = E('span', { 'class': 'vt-mult-dot', 'hidden': 'hidden' }), dotU = E('span', { 'class': 'vt-mult-dot vt-dir-up', 'hidden': 'hidden' });
			rows.push({ s: s, d: d, g: g, dotD: dotD, dotU: dotU });
			return E('div', { 'class': 'vt-mult' }, [
				E('div', { 'class': 'vt-mult-head' }, [
					E('span', { 'class': 'vt-mult-name' }, [ s.label ]),
					E('span', { 'class': 'vt-mult-now', 'title': s.badDn ? _('Download', 'vantage') + ' · ' + explainUnreliable(s.badDn) : _('Download', 'vantage') }, [ dirKey('dn'),
						E('b', { 'class': 'vt-tn' }, [ dirArrow('dn'), ' ', s.badDn ? _('Unavailable') : freshDn ? fmt.bits(last[s.dn]) : fmt.DASH ]) ]),
					E('span', { 'class': 'vt-mult-now vt-mult-now-up', 'title': s.badUp ? _('Upload', 'vantage') + ' · ' + explainUnreliable(s.badUp) : _('Upload', 'vantage') }, [ dirKey('up'),
						E('b', { 'class': 'vt-tn' }, [ dirArrow('up'), ' ', s.badUp ? _('Unavailable') : freshUp ? fmt.bits(last[s.up]) : fmt.DASH ]) ]),
					E('span', { 'class': 'vt-mult-stats vt-tn' }, sn > 1 ? [
						/* each direction its own item, so they wrap in the narrow readout column */
						/* the shared unit on both, so a wrapped line keeps its own */
						E('span', {}, [ _('peak', 'vantage'), ' ', E('b', {}, [ dirArrow('dn'), ' ' + pk.dn ]), pk.unit ? ' ' + pk.unit : '' ]),
						E('span', {}, [ E('b', {}, [ dirArrow('up'), ' ' + pk.up ]), pk.unit ? ' ' + pk.unit : '' ])
					] : [ E('span', { 'title': bothBad ? explainUnreliable(s.badDn) : null }, [ bothBad ? shortUnreliable(s.badDn) : _('measuring…') ]) ])
				]),
				E('div', { 'class': 'vt-mult-plot vt-chart-' + style }, [
					svg
				].concat(sn ? g.labels.map(scaleLabel) : [], series.gaps(d, dm.t0, dm.t1, gapMs()).map(gapBand), [
					sn < 2 ? E('span', { 'class': 'vt-sk-note' }, [ bothBad ? shortUnreliable(s.badDn) : _('collecting…') ]) : '',
					tailDot(segD, '', freshDn),
					tailDot(segU, ' vt-dir-up', freshUp),
					dotD, dotU
				]))
			]);
		}));

		this.paintAxis(dm.span);

		subtitle(samples);
		if (this.ui.inspect) {
			if (this.ui.inspect.t < dm.t0 || this.ui.inspect.t > dm.t1) this.chartHide();
			else {
				this.markInspection();
				if (this.ui.inspect.units !== fmt.speedUnits()) this.showInspection();
			}
		}
		else if (this.ui.hover) this.scheduleHover();
	},

	/* build the shared time axis once per span; fitAxis() measures it on
	   layout, unfold and font load so polls never read layout */
	paintAxis: function(span) {
		if (this.chartAxis && this.chartAxis.span === span) return;
		var ticks = [];
		for (var k = 1; k * 60000 < span - 20000; k++) ticks.push(k);
		/* minute ticks get a label unless it would collide with the ends */
		var x0 = E('span', { 'class': 'vt-mx vt-mx-0' }, [ spanAgo(span) ]), x1 = E('span', { 'class': 'vt-mx vt-mx-1' }, [ _('now', 'vantage') ]);
		var xs = ticks.filter(function(k) {
			var f = 1 - k * 60000 / span;
			return f > 0.2 && f < 0.85;
		}).map(function(k) {
			var l = E('span', { 'class': 'vt-mx vt-mx-t' + (k % 2 ? ' vt-mx-odd' : '') }, [ _('−%d min').format(k) ]);
			l.style.left = ((1 - k * 60000 / span) * 100).toFixed(2) + '%';
			return l;
		});
		dom.content(this.el.chartX, [ x0 ].concat(xs, [ x1 ]));
		this.chartAxis = { span: span, x0: x0, xs: xs, x1: x1 };
		if (this.lay) this.scheduleAxis();
	},

	scheduleAxis: function() {
		if (this.axisRaf || !this.chartAxis || !window.requestAnimationFrame) return;
		var self = this;
		this.axisRaf = window.requestAnimationFrame(function() { self.axisRaf = null; self.fitAxis(); });
	},

	fitAxis: function() {
		var a = this.chartAxis;
		if (!a || this.chartFolded) return;
		this.fitTicks(a.x0, a.xs, a.x1);
		if (this.chartMeta && this.ui && this.ui.hover && !this.ui.inspect) {
			this.chartMeta.tipAt = null;
			this.scheduleHover();
		}
	},

	scheduleHover: function() {
		if (this.hoverRaf || !this.ui.hover) return;
		if (!window.requestAnimationFrame) { this.chartShow(this.ui.hover); return; }
		var self = this;
		this.hoverRaf = window.requestAnimationFrame(function() {
			self.hoverRaf = null;
			if (self.ui.hover) self.chartShow(self.ui.hover);
		});
	},

	chartPointer: function(ev) {
		if (this.ui.inspect) return;
		this.ui.hover = { clientX: ev.clientX };
		this.scheduleHover();
	},

	/* A slow link may have a point inside a gap in the faster one.
	   Build the shared stops only when someone uses this plot. */
	chartRef: function() {
		var meta = this.chartMeta;
		if (!meta) return [];
		if (meta.ref) return meta.ref;
		var ref = [], seen = Object.create(null);
		meta.rows.forEach(function(r) {
			r.d.forEach(function(p) {
				if (p[0] < meta.t0 || seen[p[0]] || !(rateFinite(p[1]) || rateFinite(p[2]))) return;
				seen[p[0]] = true;
				ref.push(p);
			});
		});
		return meta.ref = ref.sort(function(a, b) { return a[0] - b[0]; });
	},

	chartPick: function(ev) {
		var meta = this.chartMeta;
		if (!meta || this.editing || this.chartFolded) return;
		var ref = this.chartRef(), t = ref.length ? ref[ref.length - 1][0] : meta.t1;
		if (ev && ev.detail !== 0) {
			var b = this.el.chartOver.getBoundingClientRect();
			if (!b.width || ev.clientX < b.left || ev.clientX > b.left + b.width || ev.clientY < b.top || ev.clientY > b.bottom) return;
			t = meta.t0 + (ev.clientX - b.left) / b.width * (meta.t1 - meta.t0);
		}
		var p = stopAt(ref, t);
		this.inspectPoint(p ? p[0] : t, !p);
	},

	/* Freeze the values, not the dashboard. Never resolve a selected
	   time again from a newer ranking or move it to the next sample. */
	inspectPoint: function(t, gap) {
		var el = this.el, st = this.st;
		var opening = !this.ui.inspect || (this.ui.inspect.gap && !gap);
		if (this.hoverRaf) { window.cancelAnimationFrame(this.hoverRaf); this.hoverRaf = null; }
		var point = gap ? null : readingAt(st.activity, t);
		var rows = gap ? [] : this.chartMeta.rows.map(function(r) {
			var p = readingAt(r.d, t);
			return { key: r.s.key, label: r.s.label, at: p && p[0],
				down: p && p[r.s.dn], up: p && p[r.s.up] };
		});
		this.ui.inspect = { t: t, gap: gap, rows: rows, cpu: gap ? null : readingAt(st.hist.cpu, t), point: point };
		this.ui.hover = { t: t };
		el.chartTip.hidden = true;
		el.inspection.hidden = false;
		el.inspectOpen.setAttribute('aria-expanded', 'true');
		this.markInspection();
		this.showInspection();
		if (this.held) delete this.held.chart;
		this.scheduleLayout();
		if (opening) kit.revealReading(el.inspection);
	},

	showInspection: function() {
		var el = this.el, s = this.ui.inspect, activity = s.point && s.point[1];
		var time = stamp(s.t), said = [ time ];
		txt(el.inspectTime, time);
		s.units = fmt.speedUnits();
		function hint(text) { return E('p', { 'class': 'vt-hint' }, [ text ]); }
		if (s.gap) {
			var missing = _('No samples at this time');
			dom.content(el.inspectBody, [ hint(missing) ]);
			txt(el.chartLive, time + ' · ' + missing);
			return;
		}
		function label(name, t) {
			var when = t != null && t !== s.t ? stamp(t) : time;
			return E('div', { 'class': 'vt-inspect-label' }, [ name, when === time ? '' :
				E('small', { 'class': 'vt-tn' }, [ when ]) ]);
		}
		function metric(name, t, values) {
			return E('div', { 'class': 'vt-inspect-row' }, [ label(name, t), E('span', { 'class': 'vt-inspect-rates vt-tn' }, values) ]);
		}
		function rate(dir, value) { return E('span', {}, [ dirArrow(dir), ' ' + value ]); }
		var cpu = s.cpu ? fmt.pct(s.cpu[1]) : fmt.DASH;
		var metrics = [ metric(_('CPU', 'vantage'), s.cpu && s.cpu[0], [ cpu ]) ];
		said.push(_('CPU', 'vantage') + ' ' + cpu);
		s.rows.forEach(function(r) {
			var down = fmt.bits(r.down), up = fmt.bits(r.up);
			metrics.push(metric(r.label, r.at, [ rate('dn', down), rate('up', up) ]));
			said.push(r.label + ' ↓ ' + down + ' ↑ ' + up);
		});
		if (activity && activity.primary) metrics.push(E('div', { 'class': 'vt-inspect-switch' }, [
			label(activity.was ? _('Uplink changed') : _('Uplink', 'vantage'), s.point[0]),
			activity.was ? kit.sens(activity.was) : '', activity.was ? ' → ' : '', kit.sens(activity.primary)
		]));
		var links = activity && activity.links || [];
		var list = links.map(function(c) {
			var fill = E('span', { 'class': 'vt-bar-fill' });
			kit.setW(fill, (c.down + c.up) / (links[0].down + links[0].up) * 100);
			return E('div', { 'class': 'vt-inspect-row' }, [
				label(kit.sens(c.name), c.at), E('span', { 'class': 'vt-tn' }, [ fmt.bits(c.down + c.up) ]),
				E('div', { 'class': 'vt-bar', 'aria-hidden': 'true' }, [ fill ])
			]);
		});
		if (!list.length) list.push(hint(activity && activity.measured ? _('Measured links were idle') : _('No individual link readings')));
		else list.push(hint(_('Client links include local transfers. Internet usage can differ.')));
		if (activity && activity.shared) list.push(hint(_('Devices that share a port are not listed.')));
		dom.content(el.inspectBody, [
			E('div', { 'class': 'vt-inspect-values' }, metrics),
			E('div', { 'class': 'vt-inspect-clients' }, [ E('h4', { 'class': 'vt-dsec-title' }, [ _('Busiest client links') ]) ].concat(list))
		]);
		txt(el.chartLive, said.join(' · '));
	},

	markInspection: function() {
		var s = this.ui.inspect, meta = this.chartMeta, x = (s.t - meta.t0) / (meta.t1 - meta.t0) * 100;
		this.el.chartCursor.hidden = false;
		this.el.chartCursor.style.left = x.toFixed(2) + '%';
		meta.rows.forEach(function(r) {
			var value = s.rows.filter(function(p) { return p.key === r.s.key; })[0];
			markers(r, meta, value && value.at, value && value.down, value && value.up);
		});
	},

	/* at: { x: 0..1 of the plot width } (pointer) or { t: sample time } (keys) */
	chartShow: function(at) {
		var meta = this.chartMeta, el = this.el;
		if (this.hoverRaf) { window.cancelAnimationFrame(this.hoverRaf); this.hoverRaf = null; }
		if (!meta) return;
		if (at.clientX != null) {
			var bounds = el.chartOver.getBoundingClientRect();
			if (!bounds.width || at.clientX < bounds.left - 6) { this.chartHide(); return; }
			at = { x: Math.max(0, Math.min(1, (at.clientX - bounds.left) / bounds.width)) };
		}
		var ref = this.chartRef(), span = meta.t1 - meta.t0;
		var t = at.t != null ? at.t : meta.t0 + at.x * span;
		var stop = stopAt(ref, t);
		if (!stop) { this.chartHide(); return; }
		var tp = stop[0], x = (tp - meta.t0) / span * 100;
		this.ui.hover = at.t != null ? { t: tp } : at;
		/* Keep the tooltip nodes across samples and polls. The dots are
		   per paint, so only skip work within the same chart revision. */
		var tip = el.chartValues;
		if (!tip || tip.rows.length !== meta.rows.length) {
			tip = el.chartValues = { time: E('span'), age: E('span'), rows: [] };
			var content = [ E('div', { 'class': 'vt-tip-time vt-tn' }, [ tip.time, tip.age ]) ];
			meta.rows.forEach(function() {
				var fields = { label: E('div', { 'class': 'vt-tip-label' }), dn: E('b', { 'class': 'vt-tn' }), up: E('b', { 'class': 'vt-tn' }) };
				tip.rows.push(fields);
				content.push(E('div', { 'class': 'vt-tip-link' }, [
					fields.label,
					E('div', { 'class': 'vt-tip-row' }, [ dirKey('dn'), E('span', {}, [ _('Download', 'vantage') ]), fields.dn ]),
					E('div', { 'class': 'vt-tip-row' }, [ dirKey('up'), E('span', {}, [ _('Upload', 'vantage') ]), fields.up ])
				]));
			});
			dom.content(el.chartTip, content);
		}
		var age = fmt.ago(Date.now() - tp);
		if (at.x != null && !el.chartTip.hidden && meta.tipAt === tp && tip.age.textContent === age) return;
		meta.tipAt = tp;
		var stamp = new Date(tp).toLocaleTimeString();
		txt(tip.time, stamp);
		txt(tip.age, age);
		el.chartCursor.hidden = false;
		el.chartCursor.style.left = x.toFixed(2) + '%';
		var said = [];
		meta.rows.forEach(function(r, k) {
			var p = readingAt(r.d, tp);
			var vd = p && rateFinite(p[r.s.dn]) ? p[r.s.dn] : null, vu = p && rateFinite(p[r.s.up]) ? p[r.s.up] : null;
			markers(r, meta, p && p[0], vd, vu);
			var bd = vd != null ? fmt.bits(vd) : r.s.badDn ? _('Unavailable') : fmt.DASH;
			var bu = vu != null ? fmt.bits(vu) : r.s.badUp ? _('Unavailable') : fmt.DASH;
			if (at.t != null) said.push(r.s.label + ': ↓ ' + bd + ' ↑ ' + bu);
			txt(tip.rows[k].label, r.s.label);
			txt(tip.rows[k].dn, bd);
			txt(tip.rows[k].up, bu);
		});
		el.chartTip.hidden = false;
		/* beside the crosshair, on the side it fits; on a narrow chart it
		   may cover the readouts on the left but never leaves the tile */
		var ow = el.chartOver.clientWidth, tw = el.chartTip.offsetWidth, px = x / 100 * ow, gap = 12;
		var lx = px + gap + tw <= ow ? px + gap : px - gap - tw;
		lx = Math.max(-el.chartOver.offsetLeft, Math.min(ow - tw, lx));
		el.chartTip.style.left = lx.toFixed(0) + 'px';
		if (at.t != null) txt(el.chartLive, [ stamp ].concat(said).join('; '));
	},

	chartHide: function() {
		var el = this.el;
		if (this.hoverRaf) { window.cancelAnimationFrame(this.hoverRaf); this.hoverRaf = null; }
		if (this.ui.inspect) {
			/* its button is about to go: the keyboard stays in the chart */
			if (el.inspection.contains(document.activeElement)) el.plot.focus({ preventScroll: true });
			this.ui.inspect = null;
			el.inspection.hidden = true;
			el.inspectOpen.setAttribute('aria-expanded', 'false');
			dom.content(el.inspectBody, []);
			txt(el.chartLive, '');
			if (this.held) delete this.held.chart;
			this.scheduleLayout();
		}
		this.ui.hover = null;
		el.chartCursor.hidden = true;
		el.chartTip.hidden = true;
		(this.chartMeta ? this.chartMeta.rows : []).forEach(function(r) { r.dotD.hidden = true; r.dotU.hidden = true; });
	},

	chartKey: function(ev) {
		if (ev.key === 'Escape' && this.ui.hover) { ev.stopPropagation(); this.chartHide(); return; }
		if (ev.key === 'Enter' || ev.key === ' ') { ev.preventDefault(); this.chartPick(); return; }
		var ref = this.chartRef(), meta = this.chartMeta;
		if (!ref.length || !meta) return;
		var t = this.ui.hover && this.ui.hover.t, cur = t != null ? series.nearest(ref, t) : -1, i;
		if (ev.key === 'ArrowLeft') i = cur < 0 ? ref.length - 1 : Math.max(0, ref[cur][0] < t ? cur : cur - 1);
		else if (ev.key === 'ArrowRight') i = cur < 0 ? ref.length - 1 : Math.min(ref.length - 1, ref[cur][0] > t ? cur : cur + 1);
		else if (ev.key === 'Home') i = 0;
		else if (ev.key === 'End') i = ref.length - 1;
		else return;
		ev.preventDefault();
		this.inspectPoint(ref[i][0], false);
	},

	/* The time axis as laid out: a minute's label that runs into an end
	   label, or into the minute kept before it, is hidden; the ends stay.
	   The fractions it was picked by are for a chart of ordinary width in
	   English: a narrow chart, a longer word or larger text need the
	   measure. Labels the layout hides already have no width */
	fitTicks: function(first, ticks, last) {
		var box = function(n) { return n.getBoundingClientRect ? n.getBoundingClientRect() : null; };
		var a = box(first), z = box(last);
		if (!a || !z || (!a.width && !z.width)) return;
		var free = a.right + 4;
		var measured = ticks.map(function(n) { return { n: n, b: box(n) }; });
		measured.forEach(function(t) {
			if ((!t.b || !(t.b.width > 0)) && t.n.style.visibility) t.n.style.visibility = '';
		});
		measured
			.filter(function(t) { return t.b && t.b.width > 0; })
			.sort(function(p, q) { return p.b.left - q.b.left; })
			.forEach(function(t) {
				if (t.b.left < free || t.b.right > z.left - 4) t.n.style.visibility = 'hidden';
				else {
					if (t.n.style.visibility) t.n.style.visibility = '';
					free = t.b.right + 4;
				}
			});
	}
};

return baseclass.extend({
	methods: METHODS
});
