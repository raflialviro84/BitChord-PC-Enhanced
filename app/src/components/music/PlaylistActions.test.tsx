// @vitest-environment happy-dom
import { describe, expect, it } from 'vitest';
import type { Track } from '@/data/music/types';
import { normalizePlaylistId } from '@/state/pinnedPlaylists';
import { formatTotalDuration, playlistShareUrl, sortPlaylistTracks } from './PlaylistActions';

const makeTrack = (videoId: string, title: string, durationSec: number | null): Track => ({
  videoId,
  title,
  artists: [{ name: 'Artist', id: null }],
  album: null,
  durationSec,
  explicit: false,
  thumbnail: null,
  index: null,
  plays: null,
});

describe('PlaylistActions helpers', () => {
  const sample = [
    makeTrack('1', 'Crossing Field', 250),
    makeTrack('2', 'ANIMA', 271),
    makeTrack('3', 'Broken Sky', 200),
  ];

  it('keeps default order unchanged', () => {
    expect(sortPlaylistTracks(sample, 'default').map((t) => t.title)).toEqual([
      'Crossing Field',
      'ANIMA',
      'Broken Sky',
    ]);
  });

  it('reverses order for date-added', () => {
    expect(sortPlaylistTracks(sample, 'date-added').map((t) => t.title)).toEqual([
      'Broken Sky',
      'ANIMA',
      'Crossing Field',
    ]);
  });

  it('sorts alphabetically ascending and descending', () => {
    expect(sortPlaylistTracks(sample, 'title-asc').map((t) => t.title)).toEqual([
      'ANIMA',
      'Broken Sky',
      'Crossing Field',
    ]);
    expect(sortPlaylistTracks(sample, 'title-desc').map((t) => t.title)).toEqual([
      'Crossing Field',
      'Broken Sky',
      'ANIMA',
    ]);
  });

  it('formats total playlist duration accurately', () => {
    expect(formatTotalDuration(sample)).toBe('12m');
    expect(formatTotalDuration([makeTrack('a', 'Long', 3600 * 4 + 38 * 60)])).toBe('4h 38m');
    expect(formatTotalDuration([makeTrack('b', 'Short', 45)])).toBe('45s');
    expect(formatTotalDuration([makeTrack('c', 'Empty', null)])).toBeNull();
  });

  it('normalizes VL playlist ids for sharing and pinning', () => {
    expect(normalizePlaylistId('VLPL12345')).toBe('PL12345');
    expect(normalizePlaylistId('PL12345')).toBe('PL12345');
    expect(playlistShareUrl('VLPL12345')).toBe('https://music.youtube.com/playlist?list=PL12345');
  });
});
