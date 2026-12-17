const STORAGE_KEY = 'sessionDetailPaneOpen.v1';
const WIDTH_KEY = 'sessionDetailPaneWidth.v1';

function loadPreference(): boolean {
  try {
    return localStorage.getItem(STORAGE_KEY) === 'true';
  } catch {
    return false;
  }
}

/**
 * Whether SessionsView's wide-layout persistent detail pane is expanded.
 * Defaults closed so an empty selection doesn't reserve 410px of the session
 * grid for a "Select a session to see its details" placeholder (#wide layout
 * only — the narrow layout's overlay drawer is unaffected and always keys
 * off the selection itself).
 *
 * Selecting a session opens the pane; collapsing it again is a pure UI
 * toggle that leaves the selection (and the fetched session) intact, unlike
 * deselecting. See SessionsView's `selectSession` and the wide-layout
 * `DetailPane`'s `onclose` wiring.
 */
function createSessionDetailPaneStore() {
  let open = $state(loadPreference());
  let savedWidth = Number.NaN;
  try { savedWidth = Number(localStorage.getItem(WIDTH_KEY)); } catch { /* ignore storage errors */ }
  let width = $state(Number.isFinite(savedWidth) && savedWidth >= 410 ? Math.min(800, savedWidth) : 560);

  function setWidth(next: number) {
    if (!Number.isFinite(next)) return;
    width = Math.round(Math.max(410, Math.min(800, next)));
    try { localStorage.setItem(WIDTH_KEY, String(width)); } catch { /* ignore storage errors */ }
  }

  function setOpen(next: boolean) {
    open = next;
    try { localStorage.setItem(STORAGE_KEY, String(open)); } catch { /* ignore storage errors */ }
  }

  function toggle() {
    setOpen(!open);
  }

  return {
    get width() { return width; },
    setWidth,
    get open() {
      return open;
    },
    setOpen,
    toggle,
  };
}

export const sessionDetailPaneStore = createSessionDetailPaneStore();
