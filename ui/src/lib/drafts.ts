// Unsent composer text, kept per conversation in this browser's localStorage, so switching
// agents (or reloading) never loses or misdirects a draft. Only what the owner typed is
// stored: no token, nothing the server sent.

const PREFIX = "axl.draft.";

/** The draft kept under `key`, or "" (also when storage is unavailable). */
export function loadDraft(key: string): string {
  try {
    return window.localStorage.getItem(PREFIX + key) ?? "";
  } catch {
    return "";
  }
}

/** Keeps `text` under `key`; an empty or blank text removes the draft. */
export function saveDraft(key: string, text: string): void {
  try {
    if (text.trim() === "") window.localStorage.removeItem(PREFIX + key);
    else window.localStorage.setItem(PREFIX + key, text);
  } catch {
    // Private mode or a full quota: the draft lives only as long as the page.
  }
}
