// The Settings list editor (DESIGN.md "Settings list editor"): checks each line of a
// `textarea[data-list-editor]` as you type and names every bad line, in words, in the
// `[data-list-editor-check]` line under it. It only catches the usual slips early: the save
// checks every rule again on the server (src/store/reservations.rs, `normalize_glob`), and
// saving works the same without this script. No library; one delegated listener, so rows
// that htmx swaps in later are covered too.
(function () {
  'use strict';

  var MAX_LEN = 200;
  var SHOWN = 5;

  // Why one glob would be refused, or '' when it looks fine. Mirrors `validate` in
  // src/store/reservations.rs, minus the globset parse, approximated by the bracket checks.
  function why(glob) {
    if (/\s/.test(glob)) return 'contains whitespace; use ? or * for a space';
    if (glob.indexOf('\\') >= 0) return 'use / as the separator (no backslashes)';
    if (/^[/~]/.test(glob) || /^[A-Za-z]:/.test(glob)) {
      return 'must be relative to the repository root, not absolute';
    }
    var segments = glob.split('/');
    if (segments.indexOf('..') >= 0) return '.. segments are not allowed';
    if (glob.length > MAX_LEN) return 'longer than ' + MAX_LEN + ' characters';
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

  function check(field) {
    var out = document.getElementById(field.getAttribute('aria-describedby') || '');
    if (!out) return;
    var bad = [];
    field.value.split('\n').forEach(function (line, at) {
      var glob = line.trim();
      if (!glob) return;
      var reason = why(glob);
      if (reason) bad.push('Line ' + (at + 1) + ': invalid glob "' + glob + '": ' + reason + '.');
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
})();
