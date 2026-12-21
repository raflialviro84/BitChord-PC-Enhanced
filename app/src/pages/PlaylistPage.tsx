import { useCallback, useEffect, useMemo, useState } from 'react';
import { useParams } from 'react-router';
import { DetailHeader } from '@/components/music/DetailHeader';
import { playList, shuffleList } from '@/components/music/play';
import {
  formatTotalDuration,
  PlaylistActions,
  sortPlaylistTracks,
} from '@/components/music/PlaylistActions';
import { LoadError, LoadMoreError, NeedsExtension } from '@/components/music/States';
import { TrackList } from '@/components/music/TrackList';
import { LIKED_MUSIC_PLAYLIST } from '@/data/music/library';
import { useMovePlaylistItem, usePlaylist, useSignedIn, useYouTubeReady } from '@/data/music/queries';
import type { Track } from '@/data/music/types';
import { useArtworkColor } from '@/lib/artworkColor';
import { usePageTint } from '@/lib/usePageTint';
import { PlaylistSkeleton } from '@/skeletons/PageSkeletons';
import { normalizePlaylistId, usePlaylistPrefs } from '@/state/pinnedPlaylists';
import { toast } from '@/state/toast';
import { detailFooter } from './pageStyles';

/** A playlist (report §14): header with QoL actions, then the artwork track list, loading on as you scroll. */
export default function PlaylistPage() {
  const id = decodeURIComponent(useParams().id ?? '');
  const normalizedId = normalizePlaylistId(id);
  const { missing } = useYouTubeReady();
  const signedIn = useSignedIn();
  const playlist = usePlaylist(id);
  const header = playlist.data?.pages[0]?.header ?? null;
  usePageTint(useArtworkColor(header?.thumbnail));

  const sortOrder = usePlaylistPrefs((s) => s.sortByPlaylist[normalizedId] ?? 'default');
  const setSortOrder = usePlaylistPrefs((s) => s.setSortOrder);
  const moveMutation = useMovePlaylistItem();

  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState('');
  const [reorderMode, setReorderMode] = useState(false);
  const [reorderedTracks, setReorderedTracks] = useState<Track[] | null>(null);

  const rawTracks = useMemo(
    () => playlist.data?.pages.flatMap((page) => page.tracks) ?? [],
    [playlist.data?.pages],
  );

  // Reset transient search/reorder state when switching playlists.
  useEffect(() => {
    setSearchOpen(false);
    setSearchQuery('');
    setReorderMode(false);
    setReorderedTracks(null);
  }, [id]);

  // Keep reorderedTracks synced if the underlying list changes while not reordering.
  useEffect(() => {
    if (!reorderMode) setReorderedTracks(null);
  }, [reorderMode]);

  const { hasNextPage, isFetchingNextPage, isFetchNextPageError, fetchNextPage } = playlist;
  const onNearEnd = useCallback(() => {
    if (hasNextPage && !isFetchingNextPage && !isFetchNextPageError) void fetchNextPage();
  }, [hasNextPage, isFetchingNextPage, isFetchNextPageError, fetchNextPage]);

  const activeTracks = reorderMode && reorderedTracks ? reorderedTracks : rawTracks;
  const sortedTracks = useMemo(
    () => (reorderMode ? activeTracks : sortPlaylistTracks(activeTracks, sortOrder)),
    [activeTracks, sortOrder, reorderMode],
  );
  const normalizedQuery = searchOpen && !reorderMode ? searchQuery.trim().toLowerCase() : '';
  const visibleTracks = useMemo(
    () =>
      !normalizedQuery
        ? sortedTracks
        : sortedTracks.filter(
            (t) =>
              t.title.toLowerCase().includes(normalizedQuery) ||
              t.artists.some((a) => a.name.toLowerCase().includes(normalizedQuery)) ||
              (t.album?.name.toLowerCase().includes(normalizedQuery) ?? false),
          ),
    [sortedTracks, normalizedQuery],
  );

  const canEdit = useMemo(
    () =>
      signedIn &&
      normalizedId !== LIKED_MUSIC_PLAYLIST &&
      rawTracks.some((t) => Boolean(t.removal?.setVideoId)),
    [signedIn, normalizedId, rawTracks],
  );

  const handleToggleReorder = useCallback(() => {
    if (!reorderMode) {
      setReorderedTracks([...rawTracks]);
      setReorderMode(true);
    } else {
      setReorderMode(false);
      setReorderedTracks(null);
    }
  }, [reorderMode, rawTracks]);

  const handleMoveTrack = useCallback(
    (fromIndex: number, toIndex: number) => {
      const current = reorderedTracks ?? rawTracks;
      if (fromIndex < 0 || toIndex < 0 || fromIndex >= current.length || toIndex >= current.length) return;
      const moved = current[fromIndex];
      const setVideoId = moved?.removal?.setVideoId;
      if (!moved || !setVideoId) {
        toast('Can’t reorder this song');
        return;
      }

      const next = [...current];
      next.splice(fromIndex, 1);
      next.splice(toIndex, 0, moved);
      const successor = next[toIndex + 1]?.removal?.setVideoId ?? null;
      setReorderedTracks(next);

      moveMutation.mutate(
        { playlistId: id, setVideoId, successorSetVideoId: successor },
        {
          onError: () => {
            setReorderedTracks(current);
            toast('Couldn’t save new order');
          },
        },
      );
    },
    [id, moveMutation, rawTracks, reorderedTracks],
  );

  if (missing) return <NeedsExtension />;
  if (playlist.isError && !playlist.data) return <LoadError error={playlist.error} onRetry={() => void playlist.refetch()} />;
  if (!playlist.data || !header) return <PlaylistSkeleton />;

  const context = { source: { title: header.title, type: 'playlist' as const, id } };
  const closeSearch = () => {
    setSearchOpen(false);
    setSearchQuery('');
  };
  const totalDuration = formatTotalDuration(rawTracks);
  const enrichedMeta = totalDuration && !header.meta.includes('h') && !header.meta.includes('m')
    ? [header.meta, totalDuration].filter(Boolean).join(' · ')
    : header.meta;
  const headerInfo = enrichedMeta !== header.meta ? { ...header, meta: enrichedMeta } : header;
  const playableTracks = sortedTracks.filter((t) => !t.unavailable);

  return (
    <>
      <DetailHeader
        info={headerInfo}
        source={context.source}
        canPlay={sortedTracks.length > 0}
        onPlay={() => playList(sortedTracks, 0, context)}
        onShuffle={() => shuffleList(sortedTracks, context)}
        rightActions={
          <PlaylistActions
            playlistId={id}
            playlistTitle={header.title}
            tracks={sortedTracks}
            context={context}
            canEdit={canEdit}
            sort={sortOrder}
            onChangeSort={(next) => setSortOrder(id, next)}
            searchOpen={searchOpen}
            searchQuery={searchQuery}
            matchCount={visibleTracks.length}
            totalCount={sortedTracks.length}
            onOpenSearch={() => setSearchOpen(true)}
            onSearchChange={setSearchQuery}
            onCloseSearch={closeSearch}
            reorderMode={reorderMode}
            onToggleReorder={handleToggleReorder}
          />
        }
      />
      {visibleTracks.length > 0 ? (
        <TrackList
          tracks={visibleTracks}
          variant="playlist"
          onNearEnd={reorderMode ? undefined : onNearEnd}
          source={context.source}
          reorderMode={reorderMode}
          onMoveTrack={handleMoveTrack}
          onPlayTrack={
            normalizedQuery
              ? (track) => {
                  const index = playableTracks.findIndex(
                    (candidate) => candidate.videoId === track.videoId && candidate.index === track.index,
                  );
                  playList(playableTracks, Math.max(0, index), context);
                }
              : undefined
          }
        />
      ) : (
        <div className="mx-(--body-gutter) py-10 text-center type-body text-secondary">
          No songs matching “{searchQuery.trim()}”
        </div>
      )}
      {isFetchingNextPage && <div className="flex justify-center py-5 type-callout text-secondary">Loading more songs…</div>}
      {playlist.isFetchNextPageError && <LoadMoreError onRetry={() => void fetchNextPage()} />}
      <footer className={detailFooter}>
        <p>{enrichedMeta}</p>
      </footer>
    </>
  );
}
