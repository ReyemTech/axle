// The Settings list editor (DESIGN.md "Settings list editor"): checks each line of a
// `textarea[data-list-editor]` (a glob, or `key = Name` with `data-list-keys`) as you type
// and names every bad line, in words, in the `[data-list-editor-check]` line under it. It
// only catches the usual slips early: the save checks every rule again on the server
// (src/store/reservations.rs, `normalize_glob`; src/settings.rs, `label_policy_from_lines`),
// and saving works the same without this script. It also keeps a settings row's newer
// typing from being replaced by an earlier save's answer (below). No library; delegated
// listeners, so rows that htmx swaps in later are covered too.
(function () {
  'use strict';

  var MAX_LEN = 200;
  var SHOWN = 5;

  // The glob's normal form, as `normalize` in src/store/reservations.rs: empty and `.`
  // segments dropped, a trailing `/` read as `/**`, a leading `/` kept.
  function normalize(p) {
    var segments = p.split('/').filter(function (s) { return s !== '' && s !== '.'; });
    if (p.charAt(p.length - 1) === '/' && segments.length && segments[segments.length - 1] !== '**') {
      segments.push('**');
    }
    var joined = segments.join('/');
    return p.charAt(0) === '/' ? '/' + joined : joined;
  }

  // Why one glob would be refused, or '' when it looks fine. Mirrors `validate` in
  // src/store/reservations.rs on the normal form, minus the globset parse, approximated
  // by the bracket checks.
  function why(raw) {
    var glob = normalize(raw);
    if (!glob) return 'names no path';
    if (/\s/.test(glob)) return 'contains whitespace; use ? or * for a space';
    if (glob.indexOf('\\') >= 0) return 'use / as the separator (no backslashes)';
    if (/^[/~]/.test(glob) || /^[A-Za-z]:/.test(glob)) {
      return 'must be relative to the repository root, not absolute';
    }
    var segments = glob.split('/');
    if (segments.indexOf('..') >= 0) return '.. segments are not allowed';
    // Characters, as the server counts them, not UTF-16 code units.
    if (Array.from(glob).length > MAX_LEN) return 'longer than ' + MAX_LEN + ' characters';
    var depth = 0;
    for (var i = 0; i < glob.length; i++) {
      var c = glob.charAt(i);
      if (c === '[') {
        // A class: `]` right after `[` or `[!` is a literal, so the closing one comes later.
        var j = i + 1;
        if (glob.charAt(j) === '!' || glob.charAt(j) === '^') j++;
        if (glob.charAt(j) === ']') j++;
        var close = glob.indexOf(']', j);
        if (close < 0) return 'has an unclosed [';
        i = close;
      } else if (c === '{') {
        depth++;
      } else if (c === '}') {
        if (depth === 0) return 'has a } with no {';
        depth--;
      }
    }
    if (depth > 0) return 'has an unclosed {';
    return '';
  }

  // Why one `key = Name` line would be refused, or '' when it looks fine; `keys` are the
  // known keys and `seen` the keys of earlier lines. Mirrors `label_policy_from_lines` and
  // `planning_models_from_lines` in src/settings.rs.
  function whyName(line, keys, seen) {
    var at = line.indexOf('=');
    if (at < 0) return 'write key = value';
    var key = line.slice(0, at).trim();
    if (keys.indexOf(key) < 0) return 'unknown key "' + key + '"';
    if (!line.slice(at + 1).trim()) return key + ' has no value';
    if (seen[key]) return key + ' is given twice';
    seen[key] = true;
    return '';
  }

  function check(field) {
    var out = document.getElementById(field.getAttribute('aria-describedby') || '');
    if (!out) return;
    var bad = [];
    // A list of `key = Name` lines names its keys (data-list-keys), a list of single words
    // says so (data-list-words); any other list is globs.
    var keys = field.hasAttribute('data-list-keys') ? field.getAttribute('data-list-keys').split(' ') : null;
    var words = field.hasAttribute('data-list-words');
    var seen = {};
    field.value.split('\n').forEach(function (line, at) {
      var entry = line.trim();
      if (!entry) return;
      if (keys) {
        var wrong = whyName(entry, keys, seen);
        if (wrong) bad.push('Line ' + (at + 1) + ': ' + wrong + '.');
        return;
      }
      if (words) {
        // Mirrors `fleet_word` in src/settings.rs.
        if (/[\s,]/.test(entry)) bad.push('Line ' + (at + 1) + ': "' + entry + '" must be one word, without spaces or commas.');
        else if (Array.from(entry).length > 100) bad.push('Line ' + (at + 1) + ': longer than 100 characters.');
        return;
      }
      var reason = why(entry);
      if (reason) bad.push('Line ' + (at + 1) + ': invalid glob "' + entry + '": ' + reason + '.');
    });
    out.textContent = '';
    bad.slice(0, SHOWN).forEach(function (text) {
      var line = document.createElement('span');
      line.textContent = text;
      out.appendChild(line);
    });
    if (bad.length > SHOWN) {
      var more = document.createElement('span');
      more.textContent = 'and ' + (bad.length - SHOWN) + ' more bad lines.';
      out.appendChild(more);
    }
    out.hidden = bad.length === 0;
    field.setAttribute('aria-invalid', bad.length ? 'true' : 'false');
  }

  document.addEventListener('input', function (e) {
    var t = e.target;
    if (t && t.matches && t.matches('textarea[data-list-editor]')) check(t);
  });

  // A settings row saves itself on change and comes back out of band with the saved value.
  // A row with several fields (the list editor's two lists) may be edited again while that
  // save is in flight: then the answer must not replace the row and drop the newer typing.
  // So each save remembers the row's values as sent, and the answer replaces the row only
  // if they are unchanged (the newer edit's own save brings the row back); focus stays put.
  var sent = new WeakMap();

  function values(row) {
    return Array.prototype.map.call(
      row.querySelectorAll('input[name], select[name], textarea[name]'),
      function (f) {
        if (f.type === 'select-multiple') {
          return f.name + '=' + Array.prototype.filter.call(f.options, function (o) { return o.selected; })
            .map(function (o) { return o.value; }).join(',');
        }
        return f.name + '=' + (f.type === 'checkbox' ? f.checked : f.value);
      }
    ).join('\n');
  }

  // Only the answer to the row's own save is guarded: htmx fires beforeSwap on the request's
  // element (`detail.elt`) just before it swaps that answer's out-of-band rows, so a
  // Reset, or an Undo from the toast (outside the row), always lands. A request from inside
  // the row other than its save also drops the snapshot, and so does the end of the save;
  // the live JSON preview (`data-setting-preview`) writes nothing, so it leaves it alone.
  var answering = null;

  document.addEventListener('htmx:beforeRequest', function (e) {
    var elt = e.detail && e.detail.elt;
    if (!elt || !elt.closest) return;
    var row = elt.closest('li.setting');
    if (!row) return;
    if (elt === row) sent.set(row, values(row));
    else if (!elt.hasAttribute('data-setting-preview')) sent.delete(row);
  });

  document.addEventListener('htmx:beforeSwap', function (e) {
    answering = (e.detail && e.detail.elt) || null;
  });

  document.addEventListener('htmx:afterRequest', function (e) {
    var elt = e.detail && e.detail.elt;
    if (elt === answering) answering = null;
    if (elt && elt.matches && elt.matches('li.setting')) sent.delete(elt);
  });

  // Another key's write may bring this row back too, marked `data-setting-refresh` (saving,
  // resetting or undoing your presets refreshes the risk-tiers picker). That copy never
  // replaces a row edited since it was rendered (a swapped-in row is a new element, so it
  // starts clean); the row's own save, Reset and Undo answers still do.
  var dirty = new WeakSet();
  // Only a form field is an edit; a picker's search text (no name) is not.
  function edited(e) {
    var t = e.target;
    if (!t || !t.name || !t.closest) return;
    var row = t.closest('li.setting');
    if (row) dirty.add(row);
  }
  document.addEventListener('input', edited, true);
  document.addEventListener('change', edited, true);

  document.addEventListener('htmx:oobBeforeSwap', function (e) {
    var row = e.detail && e.detail.target;
    if (!row || !row.matches || !row.matches('li.setting')) return;
    var copy = e.detail.fragment && e.detail.fragment.firstElementChild;
    var own = answering === row && sent.has(row) && sent.get(row) !== values(row);
    var other = dirty.has(row) && !!copy && copy.hasAttribute('data-setting-refresh');
    if (own || other) {
      e.detail.shouldSwap = false;
      return;
    }
    var active = document.activeElement;
    if (active && active.id && row.contains(active)) {
      var id = active.id;
      setTimeout(function () {
        var again = document.getElementById(id);
        if (again) again.focus();
      }, 0);
    }
  });
})();
