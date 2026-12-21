import { MoreHorizontal, Search, X } from 'lucide-react';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useNavigate } from 'react-router';
import { ConfirmDialog } from '@/components/ConfirmDialog';
import { Dialog, DialogButton, dialogField } from '@/components/Dialog';
import { Menu, MenuHeader, MenuItem, MenuSeparator } from '@/components/Menu';
import {
  DownloadedIcon,
  DownloadIcon,
  DownloadProgressRing,
  PinIcon,
  PlayLastIcon,
  PlayNextIcon,
  RenameIcon,
  ReorderIcon,
  ShareIcon,
  SortIcon,
  TrashIcon,
  UnpinIcon,
} from '@/components/icons/MenuIcons';
import { detailButton } from '@/components/music/DetailHeader';
import { prepareTracks, type ListContext } from '@/components/music/play';
import { useDeletePlaylist, useRenamePlaylist } from '@/data/music/queries';
import type { Track } from '@/data/music/types';
import {
  cancelAlbumDownload,
  collectionDownloadProgress,
  downloadAlbum,
  removeAlbumDownloads,
  useDownloads,
  verifyDownloadedTrack,
} from '@/playback/download';
import { normalizePlaylistId, usePlaylistPrefs, type PlaylistSortOrder } from '@/state/pinnedPlaylists';
import { usePlayer } from '@/state/player';
import { copyText, toast } from '@/state/toast';

export type { PlaylistSortOrder };

const SORT_OPTIONS: { value: PlaylistSortOrder; label: string }[] = [
  { value: 'date-added', label: 'Date added' },
  { value: 'default', label: 'Default order' },
  { value: 'title-asc', label: 'Alphabetical (A to Z)' },
  { value: 'title-desc', label: 'Alphabetical (Z to A)' },
];

export function sortPlaylistTracks(tracks: Track[], sort: PlaylistSortOrder): Track[] {
  if (sort === 'default') return tracks;
  if (sort === 'date-added') return [...tracks].reverse();
  const dir = sort === 'title-asc' ? 1 : -1;
  return tracks
    .map((track, position) => ({ track, position }))
    .sort((a, b) => {
      const cmp = a.track.title.localeCompare(b.track.title, undefined, { sensitivity: 'base' });
      return cmp !== 0 ? cmp * dir : a.position - b.position;
    })
    .map((entry) => entry.track);
}

export const playlistShareUrl = (playlistId: string) =>
  `https://music.youtube.com/playlist?list=${normalizePlaylistId(playlistId)}`;

export function formatTotalDuration(tracks: Track[]): string | null {
  const totalSec = tracks.reduce((sum, t) => sum + (t.durationSec && t.durationSec > 0 ? t.durationSec : 0), 0);
  if (totalSec <= 0) return null;
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  if (hours > 0) return `${hours}h ${mins}m`;
  if (mins > 0) return `${mins}m`;
  return `${Math.round(totalSec)}s`;
}

function PlaylistDownloadMenuRow({
  playlistId,
  playlistTitle,
  playableTracks,
  onClose,
}: {
  playlistId: string;
  playlistTitle: string;
  playableTracks: Track[];
  onClose: () => void;
}) {
  const batch = useDownloads((s) => s.collections[playlistId]);
  const active = useDownloads((s) => s.active);
  const downloaded = useDownloads((s) => s.downloaded);
  const wasDownloading = useRef(false);

  const uniqueTracks = useMemo(() => {
    const seen = new Set<string>();
    return playableTracks.filter((t) => {
      if (!t.videoId || seen.has(t.videoId)) return false;
      seen.add(t.videoId);
      return true;
    });
  }, [playableTracks]);

  const downloadedCount = uniqueTracks.filter((t) => t.videoId in downloaded).length;
  const allDownloaded = uniqueTracks.length > 0 && downloadedCount === uniqueTracks.length;
  const remainingCount = uniqueTracks.length - downloadedCount;

  useEffect(() => {
    const existingIds = uniqueTracks.filter((t) => t.videoId in downloaded).map((t) => t.videoId);
    if (!existingIds.length) return;
    void Promise.all(existingIds.map((id) => verifyDownloadedTrack(id)));
  }, [uniqueTracks, downloaded]);

  useEffect(() => {
    if (batch) {
      wasDownloading.current = true;
      return;
    }
    if (wasDownloading.current && allDownloaded) {
      wasDownloading.current = false;
      const timer = setTimeout(onClose, 850);
      return () => clearTimeout(timer);
    }
    wasDownloading.current = false;
  }, [batch, allDownloaded, onClose]);

  if (batch) {
    const fraction = collectionDownloadProgress(batch, active);
    const pct = Math.round(fraction * 100);
    return (
      <MenuItem
        icon={
          <span className="text-primary">
            <DownloadProgressRing fraction={fraction} size={17} stopSquare />
          </span>
        }
        description={`${batch.completed} of ${batch.total} song${batch.total === 1 ? '' : 's'}`}
        trailing={
          <span className="type-caption-1 font-semibold text-primary tabular-nums">
            {pct > 0 ? `${pct}% · Cancel` : 'Cancel'}
          </span>
        }
        onSelect={() => cancelAlbumDownload(playlistId)}
      >
        Downloading
      </MenuItem>
    );
  }

  if (allDownloaded) {
    return (
      <MenuItem
        icon={
          <span className="text-primary">
            <DownloadedIcon size={17} />
          </span>
        }
        trailing={<span className="type-caption-1 font-medium text-secondary">Downloaded</span>}
        onSelect={onClose}
      >
        Download all
      </MenuItem>
    );
  }

  return (
    <MenuItem
      icon={<DownloadIcon size={17} />}
      description={downloadedCount > 0 ? `${remainingCount} of ${uniqueTracks.length} remaining` : null}
      disabled={uniqueTracks.length === 0}
      onSelect={() => void downloadAlbum(playlistId, playlistTitle, uniqueTracks)}
    >
      Download all
    </MenuItem>
  );
}

/**
 * Playlist QoL actions matching the mobile app's Sort & Overflow menus:
 * Sort (Date added, Default order, A–Z, Z–A), expandable Search pill,
 * Download progress ring, and Overflow menu (Play next, Add to queue,
 * Download all / Downloaded, Share, Pin/Unpin, Rename, Reorder songs,
 * Delete playlist, Delete download).
 */
export function PlaylistActions({
  playlistId,
  playlistTitle,
  tracks,
  context,
  canEdit,
  sort,
  onChangeSort,
  searchOpen,
  searchQuery,
  matchCount,
  totalCount,
  onOpenSearch,
  onSearchChange,
  onCloseSearch,
  reorderMode,
  onToggleReorder,
}: {
  playlistId: string;
  playlistTitle: string;
  tracks: Track[];
  context: ListContext;
  canEdit: boolean;
  sort: PlaylistSortOrder;
  onChangeSort: (sort: PlaylistSortOrder) => void;
  searchOpen: boolean;
  searchQuery: string;
  matchCount: number;
  totalCount: number;
  onOpenSearch: () => void;
  onSearchChange: (value: string) => void;
  onCloseSearch: () => void;
  reorderMode: boolean;
  onToggleReorder: () => void;
}) {
  const navigate = useNavigate();
  const [sortAnchor, setSortAnchor] = useState<HTMLElement | null>(null);
  const [moreAnchor, setMoreAnchor] = useState<HTMLElement | null>(null);
  const [renameOpen, setRenameOpen] = useState(false);
  const [renameValue, setRenameValue] = useState(playlistTitle);
  const [deleteOpen, setDeleteOpen] = useState(false);
  const pillRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  const closeSort = useCallback(() => setSortAnchor(null), []);
  const closeMore = useCallback(() => setMoreAnchor(null), []);

  const pinnedIds = usePlaylistPrefs((s) => s.pinnedIds);
  const togglePin = usePlaylistPrefs((s) => s.togglePin);
  const unpin = usePlaylistPrefs((s) => s.unpin);
  const isPinned = pinnedIds.includes(normalizePlaylistId(playlistId));

  const renameMutation = useRenamePlaylist();
  const deleteMutation = useDeletePlaylist();

  const batch = useDownloads((s) => s.collections[playlistId]);
  const activeDownloads = useDownloads((s) => s.active);
  const downloaded = useDownloads((s) => s.downloaded);

  const playableTracks = useMemo(
    () => prepareTracks(tracks.filter((t) => !t.unavailable), context),
    [tracks, context],
  );
  const hasDownloads = useMemo(
    () => playableTracks.some((t) => t.videoId in downloaded),
    [playableTracks, downloaded],
  );
  const batchFraction = collectionDownloadProgress(batch, activeDownloads);
  const batchPct = Math.round(batchFraction * 100);

  useEffect(() => {
    setRenameValue(playlistTitle);
  }, [playlistTitle]);

  useEffect(() => {
    if (searchOpen) {
      setSortAnchor(null);
      inputRef.current?.focus({ preventScroll: true });
    }
  }, [searchOpen]);

  useEffect(() => {
    if (!searchOpen) return;
    const onPointerDown = (event: PointerEvent) => {
      if (pillRef.current?.contains(event.target as Node)) return;
      if (!searchQuery.trim()) onCloseSearch();
    };
    document.addEventListener('pointerdown', onPointerDown, true);
    return () => document.removeEventListener('pointerdown', onPointerDown, true);
  }, [searchOpen, searchQuery, onCloseSearch]);

  const handleRenameSubmit = () => {
    const trimmed = renameValue.trim();
    if (!trimmed || trimmed === playlistTitle) {
      setRenameOpen(false);
      return;
    }
    renameMutation.mutate(
      { playlistId, title: trimmed },
      {
        onSuccess: () => {
          toast('Playlist renamed');
          setRenameOpen(false);
        },
        onError: () => toast('Couldn’t rename playlist'),
      },
    );
  };

  const handleDeleteConfirm = () => {
    deleteMutation.mutate(
      { playlistId },
      {
        onSuccess: () => {
          unpin(playlistId);
          toast('Playlist deleted');
          setDeleteOpen(false);
          navigate('/library/playlists');
        },
        onError: () => {
          toast('Couldn’t delete playlist');
          setDeleteOpen(false);
        },
      },
    );
  };

  const { playNext, addToQueue } = usePlayer.getState();

  return (
    <>
      {reorderMode ? (
        <button
          type="button"
          className="inline-flex h-9 items-center justify-center rounded-pill bg-pill-bg px-4 type-callout-emphasized text-pill transition-opacity hover:opacity-90"
          onClick={onToggleReorder}
        >
          Done
        </button>
      ) : (
        <div
          ref={pillRef}
          className={`relative flex h-9 items-center justify-end overflow-hidden rounded-pill [transition:width_320ms_var(--spring-soft,cubic-bezier(0.22,1,0.36,1)),background-color_220ms_ease,box-shadow_220ms_ease] ${
            searchOpen
              ? 'w-[min(240px,calc(100vw-110px))] bg-quinary shadow-[inset_0_0_0_0.75px_var(--systemQuaternary)] [backdrop-filter:blur(16px)] sm:w-[270px]'
              : 'w-[82px] bg-transparent shadow-none'
          }`}
        >
          <button
            type="button"
            tabIndex={searchOpen ? -1 : 0}
            aria-hidden={searchOpen}
            className={`${detailButton.circle} shrink-0 transition-[opacity,transform] duration-200 ${
              searchOpen ? 'pointer-events-none scale-75 opacity-0' : 'scale-100 opacity-100'
            }`}
            aria-label="Sort playlist"
            aria-haspopup="menu"
            aria-expanded={sortAnchor !== null}
            data-open={sortAnchor !== null || undefined}
            title="Order"
            onClick={(event) => {
              event.stopPropagation();
              setMoreAnchor(null);
              setSortAnchor(sortAnchor ? null : event.currentTarget);
            }}
          >
            <SortIcon size={17} />
          </button>
          <button
            type="button"
            tabIndex={searchOpen ? -1 : 0}
            aria-hidden={searchOpen}
            className={`${detailButton.circle} ml-2.5 shrink-0 transition-[opacity,transform] duration-200 ${
              searchOpen ? 'pointer-events-none scale-75 opacity-0' : 'scale-100 opacity-100'
            }`}
            aria-label="Search playlist"
            aria-expanded={searchOpen}
            title="Search"
            onClick={onOpenSearch}
          >
            <Search size={17} strokeWidth={2.1} />
          </button>
          {searchOpen && (
            <div className="animate-fade absolute inset-0 flex items-center gap-1.5 rounded-pill pr-1.5 pl-3">
              <Search size={15} strokeWidth={2.3} className="shrink-0 text-secondary" aria-hidden="true" />
              <input
                ref={inputRef}
                type="text"
                inputMode="search"
                value={searchQuery}
                onChange={(e) => onSearchChange(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Escape') {
                    e.preventDefault();
                    onCloseSearch();
                  }
                }}
                placeholder="Find in playlist"
                aria-label="Filter songs in playlist"
                autoComplete="off"
                spellCheck={false}
                className="m-0 min-w-0 flex-1 appearance-none border-0 bg-transparent p-0 type-body text-primary shadow-none outline-none placeholder:text-tertiary focus:outline-none"
              />
              {searchQuery && (
                <span className="shrink-0 type-caption-1 text-secondary tabular-nums">
                  {matchCount}/{totalCount}
                </span>
              )}
              <button
                type="button"
                onClick={onCloseSearch}
                aria-label="Close playlist search"
                title="Close"
                className="grid size-6 shrink-0 place-items-center rounded-full text-secondary transition-colors hover:bg-quaternary hover:text-primary"
              >
                <X size={14} strokeWidth={2.2} />
              </button>
            </div>
          )}
        </div>
      )}

      {batch && (
        <button
          type="button"
          className={`${detailButton.circle} animate-fade`}
          aria-label={`Cancel download for ${playlistTitle}`}
          title={batchPct > 0 ? `Cancel download (${batchPct}%)` : 'Cancel download'}
          onClick={(event) => {
            event.stopPropagation();
            cancelAlbumDownload(playlistId);
          }}
        >
          <DownloadProgressRing fraction={batchFraction} size={20} stopSquare />
        </button>
      )}

      <button
        type="button"
        className={detailButton.circle}
        aria-label={`More options for ${playlistTitle}`}
        aria-haspopup="menu"
        aria-expanded={moreAnchor !== null}
        data-open={moreAnchor !== null || undefined}
        title="More"
        onClick={(event) => {
          event.stopPropagation();
          setSortAnchor(null);
          setMoreAnchor(moreAnchor ? null : event.currentTarget);
        }}
      >
        <MoreHorizontal size={18} strokeWidth={2} />
      </button>

      {sortAnchor && (
        <Menu
          anchor={sortAnchor}
          placement="below-end"
          onClose={closeSort}
          label={`Order ${playlistTitle}`}
          panelClassName="w-[228px]"
        >
          <MenuHeader>Order</MenuHeader>
          {SORT_OPTIONS.map((option) => (
            <MenuItem
              key={option.value}
              checked={sort === option.value}
              onSelect={() => {
                onChangeSort(option.value);
                closeSort();
              }}
            >
              {option.label}
            </MenuItem>
          ))}
        </Menu>
      )}

      {moreAnchor && (
        <Menu
          anchor={moreAnchor}
          placement="below-end"
          onClose={closeMore}
          label={playlistTitle}
          panelClassName="w-[252px]"
        >
          <MenuItem
            icon={<PlayNextIcon size={17} />}
            disabled={playableTracks.length === 0}
            onSelect={() => {
              closeMore();
              playNext(playableTracks, context.source);
              toast('Playing next');
            }}
          >
            Play next
          </MenuItem>
          <MenuItem
            icon={<PlayLastIcon size={17} />}
            disabled={playableTracks.length === 0}
            onSelect={() => {
              closeMore();
              addToQueue(playableTracks, context.source);
              toast('Added to queue');
            }}
          >
            Add to queue
          </MenuItem>
          <MenuSeparator />
          <PlaylistDownloadMenuRow
            playlistId={playlistId}
            playlistTitle={playlistTitle}
            playableTracks={playableTracks}
            onClose={closeMore}
          />
          <MenuSeparator />
          <MenuItem
            icon={<ShareIcon size={17} />}
            onSelect={() => {
              closeMore();
              void copyText(playlistShareUrl(playlistId), 'Link copied');
            }}
          >
            Share
          </MenuItem>
          <MenuItem
            icon={isPinned ? <UnpinIcon size={17} /> : <PinIcon size={17} />}
            onSelect={() => {
              closeMore();
              const nowPinned = togglePin(playlistId);
              toast(nowPinned ? 'Pinned to sidebar' : 'Unpinned from sidebar');
            }}
          >
            {isPinned ? 'Unpin' : 'Pin'}
          </MenuItem>
          {canEdit && (
            <>
              <MenuItem
                icon={<RenameIcon size={17} />}
                onSelect={() => {
                  closeMore();
                  setRenameValue(playlistTitle);
                  setRenameOpen(true);
                }}
              >
                Rename
              </MenuItem>
              <MenuItem
                icon={<ReorderIcon size={17} />}
                disabled={tracks.length < 2}
                onSelect={() => {
                  closeMore();
                  if (searchOpen) onCloseSearch();
                  onToggleReorder();
                }}
              >
                {reorderMode ? 'Done reordering' : 'Reorder songs'}
              </MenuItem>
              <MenuSeparator />
              <MenuItem
                icon={<TrashIcon size={17} />}
                destructive
                onSelect={() => {
                  closeMore();
                  setDeleteOpen(true);
                }}
              >
                Delete playlist
              </MenuItem>
            </>
          )}
          {hasDownloads && (
            <>
              {!canEdit && <MenuSeparator />}
              <MenuItem
                icon={<TrashIcon size={17} />}
                destructive
                onSelect={() => {
                  closeMore();
                  void removeAlbumDownloads(playlistTitle, playableTracks);
                }}
              >
                Delete download
              </MenuItem>
            </>
          )}
        </Menu>
      )}

      {renameOpen && (
        <Dialog
          title="Rename playlist"
          description="Choose a new name for this playlist."
          onClose={() => setRenameOpen(false)}
          onSubmit={handleRenameSubmit}
          actions={
            <>
              <DialogButton onClick={() => setRenameOpen(false)}>Cancel</DialogButton>
              <DialogButton
                type="submit"
                tone="primary"
                disabled={!renameValue.trim() || renameMutation.isPending}
              >
                {renameMutation.isPending ? 'Saving…' : 'Save'}
              </DialogButton>
            </>
          }
        >
          <input
            type="text"
            className={dialogField}
            value={renameValue}
            onChange={(e) => setRenameValue(e.target.value)}
            placeholder="Playlist name"
            autoFocus
            maxLength={150}
          />
        </Dialog>
      )}

      {deleteOpen && (
        <ConfirmDialog
          title="Delete playlist?"
          confirmLabel={deleteMutation.isPending ? 'Deleting…' : 'Delete'}
          onCancel={() => setDeleteOpen(false)}
          onConfirm={handleDeleteConfirm}
        >
          “{playlistTitle}” will be permanently deleted from your YouTube Music library.
        </ConfirmDialog>
      )}
    </>
  );
}
