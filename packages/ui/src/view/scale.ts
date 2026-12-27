/**
 * Axis arithmetic for the charts.
 */

/**
 * Round steps that cover `min`…`max`: the first is at or under `min`, the
 * last at or over `max`, and each is a 1, 2 or 5 times a power of ten apart,
 * so every label is a number a person would write.
 */
export function niceTicks(min: number, max: number, count = 4): number[] {
  if (!Number.isFinite(min) || !Number.isFinite(max)) return [0, 1];
  if (min > max) [min, max] = [max, min];
  if (min === max) {
    // One value has no span; give it one from zero, or a unit when it is zero.
    if (min === 0) max = 1;
    else if (min > 0) min = 0;
    else max = 0;
  }
  const rough = (max - min) / count;
  const power = 10 ** Math.floor(Math.log10(rough));
  const unit = rough / power;
  // The nearest round step, not the next one up: rounding 2.5 up to 5 would
  // leave an axis of two intervals.
  const step = (unit < 1.5 ? 1 : unit < 3 ? 2 : unit < 7 ? 5 : 10) * power;
  const first = Math.floor(min / step);
  const last = Math.ceil(max / step);
  const ticks: number[] = [];
  // Multiply, not add: adding 0.1 forty times drifts off the round numbers.
  for (let i = first; i <= last; i++) ticks.push(Number((i * step).toPrecision(12)));
  return ticks;
}

/** A label cut to `max` characters, with an ellipsis when it was longer. */
export function clip(text: string, max: number): string {
  return text.length > max ? `${text.slice(0, max - 1)}…` : text;
}
