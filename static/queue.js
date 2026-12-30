// The board's Queue view (templates/queue.html): drag a task within its priority to rank
// it. On drop it posts the task's new neighbours to /ui/tasks/{id}/rank, which computes the
// rank (src/service/rank.rs), stores it and answers with the re-rendered group; htmx swaps
// it in and fills the role=status region. The Move up / Move down buttons post the same
// endpoint without this script; after their swap the focus goes back to the moved task's
// button, so the keyboard keeps its place. Uses the vendored SortableJS (static/sortable.min.js).
(function () {
  'use strict';

  function rowId(el) {
    return el ? el.getAttribute('data-queue-row') || '' : '';
  }

  function init(root) {
    if (!window.Sortable || !window.htmx) return;
    var lists = root.querySelectorAll ? root.querySelectorAll('[data-queue-list]') : [];
    if (root.matches && root.matches('[data-queue-list]')) lists = [root];
    Array.prototype.forEach.call(lists, function (list) {
      var home = null;
      if (list.getAttribute('data-queue-ready')) return;
      list.setAttribute('data-queue-ready', '1');
      window.Sortable.create(list, {
        handle: '[data-queue-handle]',
        draggable: '[data-queue-row]',
        animation: 0,
        onStart: function (e) { home = e.item.nextElementSibling; dragging = true; },
        onEnd: function (e) {
          dragging = false;
          if (e.oldIndex === e.newIndex) return;
          var row = e.item;
          var back = home;
          var group = list.getAttribute('data-queue-group');
          // A refused or failed move swaps nothing: put the row back where it was, so the
          // page shows the saved order. A saved move replaces the whole group.
          var restore = function () {
            if (list.isConnected && row.parentNode === list) list.insertBefore(row, back);
          };
          window.htmx.ajax('POST', '/ui/tasks/' + rowId(row) + '/rank', {
            target: '#' + group,
            swap: 'outerHTML',
            values: {
              after: rowId(row.previousElementSibling),
              before: rowId(row.nextElementSibling),
              project: list.getAttribute('data-project') || ''
            }
          }).then(restore, restore);
        }
      });
    });
  }

  // A drag in progress: the live refresh of #queue-groups waits for the next trigger, so it
  // never replaces the rows under the pointer.
  var dragging = false;

  // The rank control focused when a request starts (a move, or the live refresh): its key
  // (`<task id>:up`), refocused after the swap, so the keyboard keeps its place.
  var lastKey = null;
  document.addEventListener('htmx:beforeRequest', function (e) {
    if (dragging && e.target && e.target.id === 'queue-groups') {
      e.preventDefault();
      return;
    }
    var active = document.activeElement;
    lastKey = active && active.getAttribute ? active.getAttribute('data-queue-key') : null;
  });
  document.addEventListener('htmx:afterSettle', function () {
    if (!lastKey) return;
    var key = lastKey;
    lastKey = null;
    var id = key.split(':')[0];
    var row = document.querySelector('[data-queue-row="' + id + '"]');
    if (!row) return;
    // The same button, else (it reached an end of the group) the row's first control.
    var target = row.querySelector('[data-queue-key="' + key + '"]') ||
      row.querySelector('[data-queue-key]') || row.querySelector('a');
    if (target) target.focus();
  });

  // The Backlog's bulk bar (templates/backlog.html): the ticked rows survive the live
  // refresh, the count says how many (and how many the page filter hides), both buttons
  // wait for a tick, and Select all shown ticks every visible top-level row.
  var picked = new Set();
  var pickedOn = null;
  function bulkSync(fromDom) {
    var bar = document.getElementById('backlog-bulk');
    if (!bar) return;
    // A new page (a boosted navigation) starts from its own ticks, not the last page's.
    if (bar !== pickedOn) { pickedOn = bar; fromDom = true; }
    var next = new Set();
    var hidden = 0;
    Array.prototype.forEach.call(document.querySelectorAll('[data-bulk-pick]'), function (b) {
      if (!fromDom) b.checked = picked.has(b.value);
      if (!b.checked) return;
      next.add(b.value);
      if (b.closest('[hidden]')) hidden += 1;
    });
    picked = next;
    bar.querySelector('[data-bulk-count]').textContent = picked.size + ' selected' +
      (hidden ? ', ' + hidden + ' hidden by the filter' : '');
    Array.prototype.forEach.call(bar.querySelectorAll('[data-bulk-act]'), function (btn) {
      btn.disabled = picked.size === 0;
    });
  }
  document.addEventListener('change', function () { bulkSync(true); });
  // The page filter hides rows on input: count after it ran.
  document.addEventListener('input', function () { setTimeout(function () { bulkSync(true); }, 0); });
  document.addEventListener('htmx:afterSettle', function () { bulkSync(false); });
  document.addEventListener('click', function (e) {
    if (!e.target.closest || !e.target.closest('[data-bulk-all]')) return;
    var rows = document.querySelectorAll('.backlog-list > .backlog-row > .backlog-line [data-bulk-pick]');
    Array.prototype.forEach.call(rows, function (b) { if (!b.closest('[hidden]')) b.checked = true; });
    bulkSync(true);
  });

  document.addEventListener('htmx:load', function (e) { init(e.target); });
  function boot() { init(document); bulkSync(true); }
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', boot);
  } else {
    boot();
  }
})();
