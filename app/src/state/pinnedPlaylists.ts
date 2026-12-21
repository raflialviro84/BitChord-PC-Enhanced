import { create } from 'zustand';

const PINNED_KEY = 'bitchord:pinned-playlists';
const SORT_KEY = 'bitchord:playlist-sort';

export type PlaylistSortOrder = 'date-added' | 'default' | 'title-asc' | 'title-desc';

export const normalizePlaylistId = (id: string) => id.replace(/^VL/, '');

function loadPinned(): string[] {
  try {
    const raw = JSON.parse(localStorage.getItem(PINNED_KEY) ?? '[]');
    if (!Array.isArray(raw)) return [];
    return Array.from(new Set(raw.filter((v): v is string => typeof v === 'string').map(normalizePlaylistId)));
  } catch {
    return [];
  }
}

function savePinned(ids: string[]) {
  try {
    localStorage.setItem(PINNED_KEY, JSON.stringify(ids));
  } catch {
    // Ignore storage quota errors.
  }
}

function loadSortPrefs(): Record<string, PlaylistSortOrder> {
  try {
    const raw = JSON.parse(localStorage.getItem(SORT_KEY) ?? '{}');
    if (!raw || typeof raw !== 'object') return {};
    const out: Record<string, PlaylistSortOrder> = {};
    for (const [k, v] of Object.entries(raw as Record<string, unknown>)) {
      if (v === 'date-added' || v === 'default' || v === 'title-asc' || v === 'title-desc') {
        out[normalizePlaylistId(k)] = v;
      }
    }
    return out;
  } catch {
    return {};
  }
}

function saveSortPrefs(prefs: Record<string, PlaylistSortOrder>) {
  try {
    localStorage.setItem(SORT_KEY, JSON.stringify(prefs));
  } catch {
    // Ignore storage quota errors.
  }
}

interface PlaylistPrefsState {
  pinnedIds: string[];
  sortByPlaylist: Record<string, PlaylistSortOrder>;
  togglePin: (playlistId: string) => boolean;
  unpin: (playlistId: string) => void;
  setSortOrder: (playlistId: string, sort: PlaylistSortOrder) => void;
}

export const usePlaylistPrefs = create<PlaylistPrefsState>((set, get) => ({
  pinnedIds: loadPinned(),
  sortByPlaylist: loadSortPrefs(),
  togglePin: (playlistId) => {
    const id = normalizePlaylistId(playlistId);
    const current = get().pinnedIds;
    const exists = current.includes(id);
    const next = exists ? current.filter((x) => x !== id) : [id, ...current];
    savePinned(next);
    set({ pinnedIds: next });
    return !exists;
  },
  unpin: (playlistId) => {
    const id = normalizePlaylistId(playlistId);
    const current = get().pinnedIds;
    if (!current.includes(id)) return;
    const next = current.filter((x) => x !== id);
    savePinned(next);
    set({ pinnedIds: next });
  },
  setSortOrder: (playlistId, sort) => {
    const id = normalizePlaylistId(playlistId);
    const next = { ...get().sortByPlaylist, [id]: sort };
    saveSortPrefs(next);
    set({ sortByPlaylist: next });
  },
}));

export function isPlaylistPinned(playlistId: string): boolean {
  return usePlaylistPrefs.getState().pinnedIds.includes(normalizePlaylistId(playlistId));
}
