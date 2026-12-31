// The active tab lives in the URL hash, so a reload keeps you where you
// were instead of dropping you back on Log, and the back button steps
// through the tabs you visited. A hash rather than a query parameter
// because this is purely a client-side view choice — the server renders
// every panel regardless, and nothing here needs a round-trip.
//
// This runs synchronously at the end of <body>, so the correct panel is
// showing before the first paint; there's no flash of the Log tab.
const tabButtons = Array.from(document.querySelectorAll('.tab-btn'));
const tabNames = tabButtons.map((btn) => btn.dataset.tab);

// An unknown or absent hash falls back to the first tab rather than
// leaving every panel hidden — a hand-edited or stale link should still
// land somewhere usable.
function tabFromURL() {
	const name = window.location.hash.replace(/^#/, '');
	return tabNames.includes(name) ? name : tabNames[0];
}

function activateTab(name) {
	tabButtons.forEach((btn) => btn.classList.toggle('active', btn.dataset.tab === name));
	document.querySelectorAll('.tab-panel').forEach((panel) => {
		panel.hidden = panel.id !== 'tab-' + name;
	});
}

tabButtons.forEach((btn) => {
	btn.addEventListener('click', () => {
		const name = btn.dataset.tab;

		if (tabFromURL() === name) {
			window.scrollTo(0, 0);
		} else {
			// Re-tapping the current tab shouldn't stack up history entries that
			// the back button then has to walk through one by one.
			history.pushState(null, '', '#' + name);
		}
		activateTab(name);
	});
});

// pushState doesn't fire hashchange, so back/forward is handled here.
window.addEventListener('popstate', () => activateTab(tabFromURL()));

activateTab(tabFromURL());

// ---------------------------------------------------------------- logging

function pad(n) { return String(n).padStart(2, '0'); }
function nowFields() {
	const d = new Date();
	return {
		date: `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`,
		time: `${pad(d.getHours())}:${pad(d.getMinutes())}`,
	};
}

// For any time or, from a gap in the history, for the one morning or evening
// that is missing: then the day is settled and only the time is asked for.
let slot = null;
function openLog({ day, time, period, label }) {
	slot = day ? { day, period } : null;
	const form = document.getElementById('entry-form');
	form.reset();
	for (const field of form.querySelectorAll('[data-not-slot]')) field.hidden = !!slot;
	document.getElementById('log-title').textContent = slot ? `${label}, ${period}` : 'Log a weigh-in';
	const now = nowFields();
	document.getElementById('recorded-at-date').value = now.date;
	document.getElementById('recorded-at-time').value = time || now.time;
	// Whatever was typed into the quick box comes along.
	const typed = !slot && document.getElementById('quick-weight')?.value;
	if (typed) form.elements.weight_kg.value = typed;
	fitSlot();
	document.getElementById('log-dialog').showModal();
}

// The server counts what is before 4am as the night before, and a morning as
// ending at noon. So the date follows the time typed, and a time outside the
// period is said to count as it.
function fitSlot() {
	if (!slot) return;
	const hour = Number(document.getElementById('recorded-at-time').value.slice(0, 2));
	const date = new Date(`${slot.day}T12:00:00Z`);
	if (hour < 4) date.setUTCDate(date.getUTCDate() + 1);
	document.getElementById('recorded-at-date').value = date.toISOString().slice(0, 10);
	const falls = hour >= 4 && hour < 12 ? 'morning' : 'evening';
	document.getElementById('period-override').value = falls === slot.period ? '' : slot.period;
}
document.getElementById('recorded-at-time')?.addEventListener('input', fitSlot);

document.addEventListener('click', (event) => {
	const opener = event.target.closest('[data-open="log-dialog"]');
	if (opener) openLog(opener.dataset);
	if (event.target.closest('[data-close]')) event.target.closest('dialog').close();

	// Click outside to dismiss. A backdrop click lands on the dialog element
	// itself, but so does a click on its own padding, hence the rect check —
	// and a keyboard-activated button reports (0, 0), which the target check
	// keeps from reading as a click on the backdrop.
	if (event.target.matches('dialog[open]')) {
		const box = event.target.getBoundingClientRect();
		const outside = event.clientX < box.left || event.clientX > box.right ||
			event.clientY < box.top || event.clientY > box.bottom;
		if (outside) event.target.close();
	}
});

// The quick box is always for now, so the time is filled in as it is sent and
// not when the page was opened. And a slip of the thumb there (8.2, 822) is
// easy to make and would bend the chart, so a weight nowhere near the last one
// is asked about. Capture, to be ahead of htmx.
const UNLIKELY_KG = 5;
document.addEventListener('submit', (event) => {
	if (event.target.id !== 'quick-log') return;
	const { elements } = event.target;
	const kg = Number(elements.weight_kg.value);
	const last = Number(elements.weight_kg.dataset.last);
	if (last && Math.abs(kg - last) > UNLIKELY_KG && !confirm(`${kg} kg? Last time was ${last} kg.`)) {
		event.preventDefault();
		event.stopImmediatePropagation();
		return;
	}
	const now = nowFields();
	elements.recorded_at_date.value = now.date;
	elements.recorded_at_time.value = now.time;
}, true);

document.body.addEventListener('htmx:afterSwap', (event) => {
	if (event.detail.target.id === 'edit-body') document.getElementById('edit-dialog').showModal();
});
document.body.addEventListener('htmx:afterRequest', (event) => {
	const { elt, successful, requestConfig } = event.detail;
	if (!successful || requestConfig.verb === 'get') return;
	const dialog = elt.closest('dialog');
	if (!dialog) return;
	dialog.close();
	dialog.querySelector('#entry-form')?.reset();
});

const confirmInput = document.getElementById('confirm-delete-input');
const confirmBtn = document.getElementById('confirm-delete-btn');
confirmInput?.addEventListener('input', () => {
	confirmBtn.disabled = confirmInput.value !== 'DELETE';
});

if ('serviceWorker' in navigator) {
	window.addEventListener('load', () => navigator.serviceWorker.register('/sw.js'));
}

// The last range copied from any picker on this page, as the JSON that was
// put on the clipboard. The clipboard itself is the real transport — this is
// only there for the browsers that let a page write it but not read it back
// (Firefox before 125, and anything where the read prompt is declined), so
// that the common case of moving a range from one tab of this app to another
// keeps working when navigator.clipboard.readText does not.
let copiedRangeJSON = null;

// initTimeRangePicker wires up one instance of the shared Grafana-style
// time-range-picker (templates/time_range_picker.html): a button showing
// the active range, opening a popover of quick presets plus a custom
// from/until section. The chart and the history filter each embed their
// own instance of the exact same markup, scoped here via [data-role]
// rather than ids, so both behave identically with no divergence between
// them — root is just whichever DOM node carries data-time-range-picker.
//
// Applying a range fires a bubbling 'change' event on the hidden range
// input rather than calling some page-specific refresh function directly,
// so this component doesn't need to know or care what page it's on:
// whichever ancestor form is listening — chart-app.js's own
// addEventListener('change', refreshChart), or htmx's
// hx-trigger="change" on the history filter form — picks it up and
// refreshes on its own terms.
function initTimeRangePicker(root) {
	const btn = root.querySelector('[data-role="btn"]');
	const label = root.querySelector('[data-role="label"]');
	const popover = root.querySelector('[data-role="popover"]');
	const rangeInput = root.querySelector('[data-role="range-input"]');
	const fromInput = root.querySelector('[data-role="from-input"]');
	const untilInput = root.querySelector('[data-role="until-input"]');
	const customFromInput = root.querySelector('[data-role="custom-from"]');
	const customUntilInput = root.querySelector('[data-role="custom-until"]');
	const customApplyBtn = root.querySelector('[data-role="custom-apply"]');
	const presetButtons = Array.from(root.querySelectorAll('.time-range-preset'));
	const copyBtn = root.querySelector('[data-role="copy-range"]');
	const pasteBtn = root.querySelector('[data-role="paste-range"]');
	const clipStatus = root.querySelector('[data-role="clip-status"]');
	const urlParam = root.dataset.urlParam;
	const defaultRange = root.dataset.defaultRange;

	// parseDateInput reads a "2026-01-01" bound as a local date rather than
	// UTC midnight — new Date('2026-01-01') parses as UTC, which can display
	// as the previous day in negative UTC-offset zones.
	function parseDateInput(value) {
		const [y, m, d] = value.split('-').map(Number);
		return new Date(y, m - 1, d);
	}

	function formatDateLabel(date) {
		return date.toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
	}

	// customValuesFor writes a preset out in the same syntax the custom boxes
	// accept, so selecting one fills them in and tweaking an end becomes an
	// edit rather than a retype. "now" is the default end for every range:
	// it reads as the intent, and it keeps tracking rather than freezing on
	// the date the box happened to be filled.
	function customValuesFor(range) {
		if (range === 'all') {
			return { from: '', until: 'now' };
		}
		if (range === 'this-year') {
			return { from: `${new Date().getFullYear()}-01-01`, until: 'now' };
		}
		return { from: `now-${range}d`, until: 'now' };
	}

	// syncCustomInputs mirrors the active range into the custom boxes. A
	// custom range is left alone — the boxes are already the source of truth
	// for it, and rewriting them would fight the user's own text.
	function syncCustomInputs() {
		if (rangeInput.value === 'custom') return;
		const values = customValuesFor(rangeInput.value);
		customFromInput.value = values.from;
		customUntilInput.value = values.until;
	}

	// A custom bound is a calendar date, a relative expression ("now-5d"),
	// or a cross-reference to the other bound ("to-5d", "from+5d"). Only the
	// date form is worth prettifying — the others already read as what the
	// user typed, and echoing them back verbatim is also how a typo becomes
	// visible, since the server treats an unresolvable bound as simply
	// unbounded on that side.
	const dateOnlyBound = /^\d{4}-\d{2}-\d{2}$/;
	function formatBound(value) {
		return dateOnlyBound.test(value) ? formatDateLabel(parseDateInput(value)) : value;
	}

	// syncRangeLabel renders the button's label and the active preset from
	// the values that are actually submitted, rather than trusting them to
	// have been set together.
	//
	// The label is static text in the template but the range is a hidden
	// input, and browsers restore form-control state across a reload while
	// leaving the text alone. A restored "90" therefore left the button
	// still reading "Last 30 days" while the chart drew ninety — the control
	// lying about what it was showing. Deriving one from the other makes
	// that impossible, and autocomplete="off" on the controls stops the
	// restore happening in the first place.
	function syncRangeLabel() {
		if (rangeInput.value === 'custom') {
			presetButtons.forEach((b) => b.classList.remove('active'));
			const from = fromInput.value;
			const until = untilInput.value;
			if (from && until) {
				label.textContent = `${formatBound(from)} – ${formatBound(until)}`;
			} else if (from) {
				label.textContent = `Since ${formatBound(from)}`;
			} else if (until) {
				label.textContent = `Until ${formatBound(until)}`;
			}
			return;
		}
		presetButtons.forEach((presetBtn) => {
			const match = presetBtn.dataset.range === rangeInput.value;
			presetBtn.classList.toggle('active', match);
			if (match) label.textContent = presetBtn.dataset.label;
		});
		syncCustomInputs();
	}

	function openPopover() {
		popover.hidden = false;
		btn.setAttribute('aria-expanded', 'true');
	}

	function closePopover() {
		popover.hidden = true;
		btn.setAttribute('aria-expanded', 'false');
	}

	btn.addEventListener('click', (event) => {
		event.stopPropagation();
		if (popover.hidden) {
			openPopover();
		} else {
			closePopover();
		}
	});

	document.addEventListener('click', (event) => {
		if (!popover.hidden && !event.composedPath().includes(popover) && event.target !== btn) {
			closePopover();
		}
	});

	document.addEventListener('keydown', (event) => {
		if (event.key === 'Escape' && !popover.hidden) closePopover();
	});

	// syncURL puts the applied range in the query string so a reload, a
	// bookmark or a shared link comes back to the same view — the server
	// reads these back on the way in (see timerange.Picker) and renders the
	// picker and its content from them, so there is no flash of the default
	// range before the client corrects it.
	//
	// A picker sitting at its own default writes nothing at all, which keeps
	// "/" the canonical address of an untouched page rather than one URL
	// among several that mean the same thing.
	//
	// replaceState rather than pushState: the back button belongs to the tabs
	// (see the top of this file), and stepping it back through every range a
	// user tried on the way to the one they wanted is not what it is for.
	function syncURL() {
		if (!urlParam) return;
		const url = new URL(window.location.href);
		const atDefault = rangeInput.value === defaultRange && !fromInput.value && !untilInput.value;
		[urlParam, urlParam + '_from', urlParam + '_until'].forEach((name) => url.searchParams.delete(name));
		if (!atDefault) {
			url.searchParams.set(urlParam, rangeInput.value);
			if (fromInput.value) url.searchParams.set(urlParam + '_from', fromInput.value);
			if (untilInput.value) url.searchParams.set(urlParam + '_until', untilInput.value);
		}
		window.history.replaceState(null, '', url);
	}

	function apply() {
		syncRangeLabel();
		syncURL();
		closePopover();
		rangeInput.dispatchEvent(new Event('change', { bubbles: true }));
	}

	presetButtons.forEach((presetBtn) => {
		presetBtn.addEventListener('click', () => {
			rangeInput.value = presetBtn.dataset.range;
			fromInput.value = '';
			untilInput.value = '';
			apply();
		});
	});

	function applyCustomRange() {
		if (!customFromInput.value && !customUntilInput.value) return;
		rangeInput.value = 'custom';
		fromInput.value = customFromInput.value;
		untilInput.value = customUntilInput.value;
		apply();
	}

	customApplyBtn.addEventListener('click', applyCustomRange);

	// Enter applies the range, which is what a text box in a popover invites
	// you to do. preventDefault matters: both pickers sit inside a form — the
	// chart's controls and the history filter — so the browser's implicit
	// submission would otherwise fire first, reloading the page or sending
	// the filter's htmx request with the old range still in the hidden
	// inputs.
	[customFromInput, customUntilInput].forEach((input) => {
		input.addEventListener('keydown', (event) => {
			if (event.key !== 'Enter') return;
			event.preventDefault();
			applyCustomRange();
		});
	});

	// The clipboard payload is the exact range/from/until triple the form
	// submits, so there is nothing to translate in either direction and what
	// lands on the clipboard reads as the query the app would run.
	function currentRangeJSON() {
		return JSON.stringify({
			range: rangeInput.value,
			from: fromInput.value,
			until: untilInput.value,
		});
	}

	let clipStatusTimer = null;
	function showClipStatus(message) {
		clipStatus.textContent = message;
		clipStatus.hidden = false;
		clearTimeout(clipStatusTimer);
		clipStatusTimer = setTimeout(() => {
			clipStatus.hidden = true;
		}, 3000);
	}

	// navigator.clipboard exists only in a secure context, which this app has
	// over the tunnel but not when it is opened at a bare LAN address. The
	// textarea-and-execCommand path is deprecated, and it is still the only
	// thing that copies there.
	function writeClipboard(text) {
		if (navigator.clipboard && navigator.clipboard.writeText) {
			return navigator.clipboard.writeText(text);
		}
		return new Promise((resolve, reject) => {
			const scratch = document.createElement('textarea');
			scratch.value = text;
			scratch.setAttribute('readonly', '');
			// Off-screen rather than hidden: a display:none textarea cannot be
			// selected, and selecting it is the whole mechanism.
			scratch.style.position = 'fixed';
			scratch.style.top = '-1000px';
			document.body.appendChild(scratch);
			scratch.select();
			const copied = document.execCommand('copy');
			document.body.removeChild(scratch);
			if (copied) {
				resolve();
			} else {
				reject(new Error('execCommand copy was refused'));
			}
		});
	}

	// Reading is the half browsers guard hardest: Firefox withheld readText
	// from pages entirely until 125, and Safari prompts. A null here is not
	// an error, just a signal to fall back to the in-page copy.
	function readClipboard() {
		if (navigator.clipboard && navigator.clipboard.readText) {
			return navigator.clipboard.readText().catch(() => null);
		}
		return Promise.resolve(null);
	}

	const presetRanges = presetButtons.map((presetBtn) => presetBtn.dataset.range);

	// parseRangeJSON accepts only what this app itself emits. An unrecognized
	// preset resolves server-side to "all time" (see timerange.Resolve) while
	// the button would go on claiming whatever was pasted, so a range that
	// doesn't check out is refused rather than half-applied.
	function parseRangeJSON(text) {
		if (!text) return null;
		let parsed;
		try {
			parsed = JSON.parse(text);
		} catch (err) {
			return null;
		}
		if (!parsed || typeof parsed !== 'object') return null;
		const range = typeof parsed.range === 'string' ? parsed.range.trim() : '';
		const from = typeof parsed.from === 'string' ? parsed.from.trim() : '';
		const until = typeof parsed.until === 'string' ? parsed.until.trim() : '';
		// Bounds are free text ("now-5d", "2026-01-01", "from+5d"), so the
		// only thing worth asserting is that they are text of a sane length.
		if (from.length > 64 || until.length > 64) return null;
		if (range === 'custom') {
			return from || until ? { range, from, until } : null;
		}
		return presetRanges.includes(range) ? { range, from: '', until: '' } : null;
	}

	copyBtn.addEventListener('click', () => {
		const json = currentRangeJSON();
		copiedRangeJSON = json;
		writeClipboard(json)
			.then(() => showClipStatus('Range copied'))
			// Still pasteable into the other pickers on this page, which is
			// what it is mostly for — just not into anything outside it.
			.catch(() => showClipStatus('Copied within this page only — the browser blocked the clipboard'));
	});

	pasteBtn.addEventListener('click', () => {
		readClipboard().then((text) => {
			// The clipboard wins whenever it holds a range, so a copy made in
			// another tab or another window still lands. Anything else on it —
			// or no read at all — falls back to the last copy made here.
			const pasted = parseRangeJSON(text) || parseRangeJSON(copiedRangeJSON);
			if (!pasted) {
				showClipStatus('No range to paste');
				return;
			}
			rangeInput.value = pasted.range;
			fromInput.value = pasted.from;
			untilInput.value = pasted.until;
			// syncRangeLabel leaves a custom range's boxes alone on purpose,
			// so a pasted one has to fill them itself; otherwise the popover
			// would keep showing whatever was in them before.
			if (pasted.range === 'custom') {
				customFromInput.value = pasted.from;
				customUntilInput.value = pasted.until;
			}
			// No success message: apply() closes the popover, and the view
			// changing under a relabelled button is the confirmation.
			apply();
		});
	});

	syncRangeLabel();
}

document.querySelectorAll('[data-time-range-picker]').forEach(initTimeRangePicker);

// Several things on the page are relative to the clock: the "logged today?"
// nudge in the weekly summary depends on the date and the time of day
// (morning before noon, evening after), and history rows are labelled
// "Today"/"Yesterday". The page only renders them once, so a tab opened in
// the morning and returned to in the evening would still be congratulating
// you on the morning weigh-in. Announce time-passed whenever the page comes
// back into view, and every few minutes while it stays in view, and let
// those parts re-fetch themselves. A dedicated event rather than
// entries-changed, which would also redraw the charts for no reason.
const TIME_PASSED_INTERVAL_MS = 5 * 60 * 1000;
let timePassedAt = Date.now();
function announceTimePassed() {
	if (document.visibilityState !== 'visible') return;
	// visibilitychange and focus usually arrive together; one refresh will do.
	if (Date.now() - timePassedAt < 30 * 1000) return;
	timePassedAt = Date.now();
	document.body.dispatchEvent(new Event('time-passed'));
}
document.addEventListener('visibilitychange', announceTimePassed);
window.addEventListener('focus', announceTimePassed);
setInterval(announceTimePassed, TIME_PASSED_INTERVAL_MS);

// htmx swaps nothing in when a request fails, so without this a weigh-in
// that was not saved looks like a button that does nothing.
let askedToSignIn = false;
document.body.addEventListener('htmx:responseError', (event) => {
	const { xhr, requestConfig } = event.detail;
	if (xhr.status === 401) {
		if (askedToSignIn) return;
		askedToSignIn = true;
		if (confirm("You've been signed out, so that wasn't saved. Sign in again?")) {
			const here = window.location.pathname + window.location.search;
			window.location.href = '/auth/login?next=' + encodeURIComponent(here);
		} else {
			askedToSignIn = false;
		}
	} else if (requestConfig.verb !== 'get') {
		alert("That didn't work: " + (xhr.responseText || 'something went wrong') + '.');
	}
});
document.body.addEventListener('htmx:sendError', (event) => {
	if (event.detail.requestConfig.verb !== 'get') alert("That wasn't saved: you seem to be offline.");
});

// Who can be looked at is in the page, so agreeing to something, or ending it,
// fetches it anew.
document.addEventListener('sharingchange', (event) => {
	if (event.detail !== 'ask') window.location.reload();
});

// ---------------------------------------------------------------- undo

// A deleted weigh-in can be put back at once from here, and for a month from
// the history. Long enough to read, and gone before it is in the way.
const UNDO_SHOWN_MS = 10_000;
const undo = document.getElementById('undo');
let undoTimer;
document.body.addEventListener('htmx:afterRequest', (event) => {
	const id = event.detail.successful && event.detail.xhr.getResponseHeader('X-Deleted-Entry');
	if (!undo || !id) return;
	clearTimeout(undoTimer);
	undo.hidden = false;
	undoTimer = setTimeout(() => { undo.hidden = true; }, UNDO_SHOWN_MS);
	undo.querySelector('button').onclick = () => {
		undo.hidden = true;
		const filter = document.getElementById('entries-filter');
		htmx.ajax('POST', `/entries/${id}/restore`, {
			target: '#entries-list',
			swap: 'outerHTML',
			values: Object.fromEntries(new FormData(filter)),
		}).catch(() => {}); // htmx:responseError and :sendError have said so.
	};
});

// Putting one back draws the list again; the next is probably wanted too.
let deletedOpen = false;
document.body.addEventListener('htmx:beforeSwap', () => {
	deletedOpen = !!document.querySelector('.deleted')?.open;
});
document.body.addEventListener('htmx:afterSwap', () => {
	const list = document.querySelector('.deleted');
	if (list) list.open = deletedOpen;
});
