import { useEffect, useRef, useState, type KeyboardEvent, type MouseEvent } from "react";
import { formatNumber, tickLabels, type ChartData, type DonutData, type Slot } from "./compute";
import { clip, niceTicks } from "./scale";

/**
 * The charts of a view, drawn as plain SVG and markup on the theme's tokens.
 *
 * No chart library: the same code has to fit in a shared page and in a
 * one-file export. A colour names a series and nothing else; every number and
 * label is in a text colour, and each chart has a table behind it (the
 * renderer offers it), so nothing is told by colour alone.
 */

/** The palette step of a series, as a colour. Steps are set per theme in `app.css`. */
export const seriesColor = (slot: number) => `var(--series${slot + 1})`;

/** The width of the element the ref is on. `fallback` until it is measured. */
function useWidth(fallback: number) {
  const ref = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(fallback);
  useEffect(() => {
    const el = ref.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(([entry]) => {
      const next = Math.round(entry.contentRect.width);
      if (next > 0) setWidth(next);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);
  return [ref, width] as const;
}

function Swatch({ slot }: { slot: number }) {
  return (
    <span
      aria-hidden
      className="h-2 w-2 flex-none rounded-[2px]"
      style={{ background: seriesColor(slot) }}
    />
  );
}

/** Which colour is which series. Shown from two series up. */
export function Legend({ items }: { items: Slot[] }) {
  return (
    <ul className="m-0 mb-2 flex list-none flex-wrap gap-x-3.5 gap-y-1 p-0">
      {items.map((item) => (
        <li key={item.key} className="flex min-w-0 items-center gap-1.5 text-[11.5px] text-ink2">
          <Swatch slot={item.slot} />
          <span className="truncate">{item.label}</span>
        </li>
      ))}
    </ul>
  );
}

// ── bars, lines and areas on two axes ───────────────────────────────────────

const HEIGHT = 220;
const TOP = 10;
const BOTTOM = 24;
const RIGHT = 8;
/** About one character of an 11px label. */
const CHAR = 6.3;
const MAX_BAR = 24;
const GAP = 2;

/** The lowest and highest the y axis must reach. */
function extent(data: ChartData, stacked: boolean, fromZero: boolean): [number, number] {
  let lo = Infinity;
  let hi = -Infinity;
  for (let i = 0; i < data.categories.length; i++) {
    if (stacked) {
      let up = 0;
      let down = 0;
      for (const s of data.series) {
        const v = s.values[i] ?? 0;
        if (v >= 0) up += v;
        else down += v;
      }
      lo = Math.min(lo, down);
      hi = Math.max(hi, up);
    } else {
      for (const s of data.series) {
        const v = s.values[i];
        if (v === null) continue;
        lo = Math.min(lo, v);
        hi = Math.max(hi, v);
      }
    }
  }
  if (lo === Infinity) return [0, 1];
  return fromZero ? [Math.min(lo, 0), Math.max(hi, 0)] : [lo, hi];
}

/** A bar with its data end rounded and its base square on the baseline. */
function barPath(x: number, top: number, w: number, h: number, up: boolean): string {
  const r = Math.min(4, w / 2, h);
  const right = x + w;
  const bottom = top + h;
  return up
    ? `M${x},${bottom}V${top + r}Q${x},${top} ${x + r},${top}H${right - r}Q${right},${top} ${right},${top + r}V${bottom}Z`
    : `M${x},${top}V${bottom - r}Q${x},${bottom} ${x + r},${bottom}H${right - r}Q${right},${bottom} ${right},${bottom - r}V${top}Z`;
}

type Point = [number, number] | null;

/** A line through the points, broken where a point is missing. */
function linePath(points: Point[]): string {
  let d = "";
  let pen = false;
  for (const p of points) {
    if (!p) {
      pen = false;
      continue;
    }
    d += `${pen ? "L" : "M"}${p[0]},${p[1]}`;
    pen = true;
  }
  return d;
}

/** The fill between a line and a floor: a height, or the line under it. */
function areaPath(points: Point[], floor: number | Point[]): string {
  let d = "";
  let run: number[] = [];
  const close = () => {
    if (run.length > 1) {
      const top = run.map((i) => `${points[i]![0]},${points[i]![1]}`).join("L");
      const base = [...run]
        .reverse()
        .map((i) => {
          const under = typeof floor === "number" ? floor : (floor[i]?.[1] ?? 0);
          return `${points[i]![0]},${under}`;
        })
        .join("L");
      d += `M${top}L${base}Z`;
    }
    run = [];
  };
  points.forEach((p, i) => (p ? run.push(i) : close()));
  close();
  return d;
}

/** A point with no neighbour draws no line, so it gets a dot. */
function loneIndexes(points: Point[]): number[] {
  return points.flatMap((p, i) => (p && !points[i - 1] && !points[i + 1] ? [i] : []));
}

interface TipRow {
  key: string;
  slot: number;
  label: string;
  value: string;
}

/** What the hovered group holds, beside the pointer. */
function Tip({
  x,
  width,
  title,
  rows,
  total,
}: {
  x: number;
  width: number;
  title: string;
  rows: TipRow[];
  total?: string;
}) {
  const side = x < width / 2 ? { left: x + 12 } : { right: width - x + 12 };
  return (
    <div
      role="status"
      className="pointer-events-none absolute top-1 z-10 max-w-[240px] min-w-[120px] rounded-[8px] border border-line bg-surface px-2.5 py-2 text-[11.5px] leading-[1.35] shadow-[var(--frameShadow)]"
      style={side}
    >
      <div className="mb-1 font-medium text-ink">{title}</div>
      {rows.map((row) => (
        <div key={row.key} className="flex items-center gap-1.5">
          <Swatch slot={row.slot} />
          <span className="min-w-0 flex-1 truncate text-ink2">{row.label}</span>
          <span className="pl-2 text-ink tabular-nums">{row.value}</span>
        </div>
      ))}
      {total !== undefined && (
        <div className="mt-1 flex justify-between border-t border-line2 pt-1 text-ink2">
          <span>Total</span>
          <span className="pl-2 text-ink tabular-nums">{total}</span>
        </div>
      )}
    </div>
  );
}

/**
 * Bars, a line or an area along a horizontal axis.
 *
 * The whole column of a group is the hover target, not the mark: a 2px line is
 * no target at all. Arrow keys step through the groups for a keyboard.
 */
export function CartesianChart({
  data,
  kind,
  label,
}: {
  data: ChartData;
  kind: "bar" | "line" | "area";
  label: string;
}) {
  const [ref, width] = useWidth(560);
  const [pointed, setActive] = useState<number | null>(null);
  const count = data.categories.length;
  // The data can change under the pointer: a filter may leave fewer groups
  // than the one that was pointed at. Then nothing is pointed at.
  const active = pointed !== null && pointed < count ? pointed : null;
  const many = data.series.length > 1;
  const stacked = kind !== "line" && data.additive && many;

  const [lo, hi] = extent(data, stacked, kind !== "line");
  const ticks = niceTicks(lo, hi);
  const min = ticks[0];
  const max = ticks[ticks.length - 1];
  const tickText = tickLabels(ticks, data.unit);
  const left = 10 + Math.max(...tickText.map((t) => t.length)) * CHAR;
  const plotW = Math.max(width - left - RIGHT, 40);
  const plotH = HEIGHT - TOP - BOTTOM;
  const band = plotW / Math.max(count, 1);
  const cx = (i: number) => left + band * (i + 0.5);
  const y = (v: number) => TOP + ((max - v) / (max - min)) * plotH;
  const zero = y(Math.min(Math.max(0, min), max));

  // Where each series' mark is in each group: the top of its bar segment or
  // its point on the line. Stacked marks sit on the ones before them.
  const tops: Point[][] = [];
  const floors: Point[][] = [];
  const up = new Array<number>(count).fill(0);
  const down = new Array<number>(count).fill(0);
  for (const s of data.series) {
    const top: Point[] = [];
    const floor: Point[] = [];
    s.values.forEach((v, i) => {
      if (v === null) {
        top.push(null);
        floor.push(null);
      } else if (stacked) {
        const from = v >= 0 ? up[i] : down[i];
        if (v >= 0) up[i] += v;
        else down[i] += v;
        top.push([cx(i), y(from + v)]);
        floor.push([cx(i), y(from)]);
      } else {
        top.push([cx(i), y(v)]);
        floor.push([cx(i), zero]);
      }
    });
    tops.push(top);
    floors.push(floor);
  }

  const longest = Math.min(Math.max(...data.categories.map((c) => c.label.length), 1), 14);
  const every = Math.max(1, Math.ceil((longest * CHAR + 12) / band));

  const indexAt = (e: MouseEvent<SVGSVGElement>) => {
    const x = e.clientX - e.currentTarget.getBoundingClientRect().left - left;
    return Math.min(count - 1, Math.max(0, Math.floor(x / band)));
  };
  const onKey = (e: KeyboardEvent) => {
    if (e.key === "Escape") return setActive(null);
    const step = e.key === "ArrowRight" ? 1 : e.key === "ArrowLeft" ? -1 : 0;
    if (step === 0 || count === 0) return;
    e.preventDefault();
    setActive(
      active === null
        ? step > 0
          ? 0
          : count - 1
        : Math.min(count - 1, Math.max(0, active + step)),
    );
  };

  const bars = () => {
    const group = stacked ? 1 : data.series.length;
    const barW = Math.max(
      1,
      Math.min(MAX_BAR, (band * (stacked ? 0.7 : 0.8) - (group - 1) * GAP) / group),
    );
    const groupW = group * barW + (group - 1) * GAP;
    return data.series.map((s, si) =>
      s.values.map((v, i) => {
        const top = tops[si][i];
        const floor = floors[si][i];
        if (v === null || v === 0 || !top || !floor) return null;
        const x = stacked ? cx(i) - barW / 2 : cx(i) - groupW / 2 + si * (barW + GAP);
        const outer =
          !stacked || !data.series.slice(si + 1).some((o) => (o.values[i] ?? 0) * v > 0);
        let from = Math.min(top[1], floor[1]);
        let h = Math.abs(top[1] - floor[1]);
        // A segment that sits on another leaves a gap of surface between them.
        if (stacked && floor[1] !== zero && h > GAP + 1) {
          h -= GAP;
          if (v < 0) from += GAP;
        }
        const d = outer ? barPath(x, from, barW, h, v > 0) : `M${x},${from}h${barW}v${h}h${-barW}Z`;
        return <path key={`${s.key}-${i}`} d={d} fill={seriesColor(s.slot)} />;
      }),
    );
  };

  const lines = () =>
    data.series.map((s, si) => (
      <g key={s.key}>
        {kind === "area" && (
          <path
            d={areaPath(tops[si], stacked ? floors[si] : zero)}
            fill={seriesColor(s.slot)}
            opacity={stacked ? 0.28 : 0.1}
          />
        )}
        <path
          d={linePath(tops[si])}
          fill="none"
          stroke={seriesColor(s.slot)}
          strokeWidth={2}
          strokeLinejoin="round"
          strokeLinecap="round"
        />
        {loneIndexes(tops[si]).map((i) => (
          <circle
            key={i}
            cx={tops[si][i]![0]}
            cy={tops[si][i]![1]}
            r={3}
            fill={seriesColor(s.slot)}
          />
        ))}
      </g>
    ));

  const tipRows: TipRow[] =
    active === null
      ? []
      : data.series.flatMap((s) => {
          const v = s.values[active];
          return v === null
            ? []
            : [{ key: s.key, slot: s.slot, label: s.label, value: formatNumber(v, data.unit) }];
        });
  const sum =
    active === null
      ? 0
      : data.series.reduce<number>((total, s) => total + (s.values[active] ?? 0), 0);

  return (
    <div>
      {many && <Legend items={data.series} />}
      <div
        ref={ref}
        role="group"
        aria-roledescription="chart"
        aria-label={label}
        tabIndex={0}
        onKeyDown={onKey}
        onBlur={() => setActive(null)}
        className="relative rounded-[6px] outline-none focus-visible:ring-1 focus-visible:ring-focus"
      >
        <svg
          aria-hidden
          width={width}
          height={HEIGHT}
          className="block max-w-full"
          onMouseMove={(e) => count > 0 && setActive(indexAt(e))}
          onMouseLeave={() => setActive(null)}
        >
          {ticks.map((t, i) => (
            <g key={t}>
              <line
                x1={left}
                x2={left + plotW}
                y1={y(t)}
                y2={y(t)}
                stroke={t === 0 ? "var(--line)" : "var(--line2)"}
              />
              <text x={left - 6} y={y(t) + 3.5} textAnchor="end" fontSize={11} fill="var(--ink3)">
                {tickText[i]}
              </text>
            </g>
          ))}
          {active !== null && kind === "bar" && (
            <rect
              x={left + band * active}
              y={TOP}
              width={band}
              height={plotH}
              fill="var(--barTrack)"
            />
          )}
          {kind === "bar" ? bars() : lines()}
          {active !== null && kind !== "bar" && (
            <g>
              <line
                x1={cx(active)}
                x2={cx(active)}
                y1={TOP}
                y2={TOP + plotH}
                stroke="var(--line)"
              />
              {data.series.map((s, si) => {
                const p = tops[si][active];
                return (
                  p && (
                    <circle
                      key={s.key}
                      cx={p[0]}
                      cy={p[1]}
                      r={4}
                      fill={seriesColor(s.slot)}
                      stroke="var(--surface)"
                      strokeWidth={2}
                    />
                  )
                );
              })}
            </g>
          )}
          {data.categories.map(
            (c, i) =>
              i % every === 0 && (
                <text
                  key={c.key}
                  x={cx(i)}
                  y={HEIGHT - 7}
                  textAnchor="middle"
                  fontSize={11}
                  fill="var(--ink3)"
                >
                  {clip(c.label, 14)}
                </text>
              ),
          )}
        </svg>
        {active !== null && (
          <Tip
            x={cx(active)}
            width={width}
            title={data.categories[active].label}
            rows={tipRows}
            total={stacked ? formatNumber(sum, data.unit) : undefined}
          />
        )}
      </div>
    </div>
  );
}

// ── a ranking, as rows ──────────────────────────────────────────────────────

/** The most rows a ranking draws; the table behind the chart has the rest. */
export const BAR_LIST_ROWS = 30;

/**
 * One series over named groups, as a list of horizontal bars.
 *
 * A name is as long as it is, and under a column it would be cut or turned.
 * Beside a bar it has the room. Every bar has its number at the end, so the
 * chart reads without a pointer.
 */
export function BarList({ data, label }: { data: ChartData; label: string }) {
  const series = data.series[0];
  const values = series?.values ?? [];
  const top = Math.max(...values.map((v) => v ?? 0), 0) || 1;
  const shown = data.categories.slice(0, BAR_LIST_ROWS);
  const rest = data.categories.length - shown.length;
  return (
    <div>
      <ul aria-label={label} className="m-0 flex list-none flex-col gap-[7px] p-0">
        {shown.map((c, i) => {
          const v = values[i];
          return (
            <li
              key={c.key}
              className="grid grid-cols-[minmax(0,34%)_minmax(0,1fr)_auto] items-center gap-2.5 text-[12px]"
            >
              <span className="truncate text-ink2" title={c.label}>
                {c.label}
              </span>
              <span aria-hidden className="block h-[10px]">
                {v !== null && v > 0 && (
                  <span
                    className="block h-full min-w-[2px] rounded-r-[4px]"
                    style={{ width: `${(v / top) * 100}%`, background: seriesColor(series.slot) }}
                  />
                )}
              </span>
              <span className="text-ink tabular-nums">
                {v === null ? "—" : formatNumber(v, data.unit)}
              </span>
            </li>
          );
        })}
      </ul>
      {rest > 0 && <div className="mt-2 text-[11.5px] text-ink3">{rest} more</div>}
    </div>
  );
}

// ── shares of a whole ───────────────────────────────────────────────────────

const RING = 168;
const OUTER = 80;
const INNER = 56;

function slicePath(from: number, to: number): string {
  const c = RING / 2;
  const at = (r: number, a: number) => `${c + r * Math.cos(a)},${c + r * Math.sin(a)}`;
  const large = to - from > Math.PI ? 1 : 0;
  return `M${at(OUTER, from)}A${OUTER},${OUTER} 0 ${large} 1 ${at(OUTER, to)}L${at(INNER, to)}A${INNER},${INNER} 0 ${large} 0 ${at(INNER, from)}Z`;
}

/** A share as a whole percent; a sliver is not rounded down to nothing. */
export function percent(share: number): string {
  const whole = Math.round(share * 100);
  return whole === 0 && share > 0 ? "<1%" : `${whole}%`;
}

/**
 * A ring of shares with its list beside it.
 *
 * The list carries each name, number and share, so the ring is never read by
 * colour alone. Pointing at a slice or its row puts that slice in the middle.
 */
export function DonutChart({ data, label }: { data: DonutData; label: string }) {
  const [active, setActive] = useState<string | null>(null);
  const chosen = data.slices.find((s) => s.key === active);
  // The gap between slices, as an angle at the middle of the ring.
  const pad = data.slices.length > 1 ? GAP / ((OUTER + INNER) / 2) : 0;
  let angle = -Math.PI / 2;
  const arcs = data.slices.map((slice) => {
    const sweep = slice.share * 2 * Math.PI;
    const from = angle + pad / 2;
    const to = Math.max(from, angle + sweep - pad / 2);
    angle += sweep;
    return { slice, from, to };
  });
  return (
    <div className="flex flex-wrap items-center gap-x-5 gap-y-3">
      <svg aria-hidden width={RING} height={RING} className="flex-none">
        {arcs.length === 1 ? (
          <circle
            cx={RING / 2}
            cy={RING / 2}
            r={(OUTER + INNER) / 2}
            fill="none"
            stroke={seriesColor(arcs[0].slice.slot)}
            strokeWidth={OUTER - INNER}
          />
        ) : (
          arcs.map(({ slice, from, to }) => (
            <path
              key={slice.key}
              d={slicePath(from, to)}
              fill={seriesColor(slice.slot)}
              opacity={active !== null && active !== slice.key ? 0.35 : 1}
              onMouseEnter={() => setActive(slice.key)}
              onMouseLeave={() => setActive(null)}
            />
          ))
        )}
        <text
          x={RING / 2}
          y={RING / 2}
          textAnchor="middle"
          fontSize={17}
          fontWeight={500}
          fill="var(--ink)"
        >
          {formatNumber(chosen?.value ?? data.total, data.unit, true)}
        </text>
        <text x={RING / 2} y={RING / 2 + 17} textAnchor="middle" fontSize={10.5} fill="var(--ink3)">
          {chosen ? clip(chosen.label, 14) : "Total"}
        </text>
      </svg>
      <ul aria-label={label} className="m-0 flex min-w-[150px] flex-1 list-none flex-col gap-1 p-0">
        {data.slices.map((slice) => (
          <li
            key={slice.key}
            className="flex items-center gap-2 text-[12px]"
            onMouseEnter={() => setActive(slice.key)}
            onMouseLeave={() => setActive(null)}
          >
            <Swatch slot={slice.slot} />
            <span className="min-w-0 flex-1 truncate text-ink2" title={slice.label}>
              {slice.label}
            </span>
            <span className="text-ink tabular-nums">{formatNumber(slice.value, data.unit)}</span>
            <span className="w-[34px] text-right text-ink3 tabular-nums">
              {percent(slice.share)}
            </span>
          </li>
        ))}
      </ul>
    </div>
  );
}
