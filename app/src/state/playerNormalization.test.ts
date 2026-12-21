// @vitest-environment happy-dom
import { describe, expect, it } from 'vitest';
import { computeNormalizationGain } from './player';

describe('computeNormalizationGain', () => {
  it('returns unity 1 when normalization is disabled', () => {
    expect(computeNormalizationGain(6, false)).toBe(1);
    expect(computeNormalizationGain(-7.2, false)).toBe(1);
    expect(computeNormalizationGain(null, false)).toBe(1);
  });

  it('attenuates loud tracks above -14 LUFS and never boosts above unity', () => {
    expect(computeNormalizationGain(6, true)).toBeCloseTo(Math.pow(10, -6 / 20), 4);
    expect(computeNormalizationGain(0, true)).toBe(1);
    expect(computeNormalizationGain(-7.2, true)).toBe(1);
  });

  it('applies safe -5 dB headroom for un-metered addon/local tracks', () => {
    expect(computeNormalizationGain(null, true)).toBeCloseTo(Math.pow(10, -5 / 20), 4);
    expect(computeNormalizationGain(undefined, true)).toBeCloseTo(Math.pow(10, -5 / 20), 4);
  });

  it('clamps extreme positive loudness values to avoid silencing audio completely', () => {
    expect(computeNormalizationGain(30, true)).toBe(0.1);
  });
});
