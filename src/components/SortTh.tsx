import type { ReactNode } from "react";

/**
 * A column header that sorts: one click sorts by this column, the next flips direction.
 * Only the widget lives here — each table owns its key and comparator, so the ordering
 * stays next to the rows it reads. The header must not look like a button, hence the
 * `.th-sort` reset in App.css.
 */
export function SortableTh({ active, dir, onToggle, title, children }: {
  active: boolean;
  /** 1 sorts ascending, -1 descending; the arrow points the way the rows run. */
  dir: 1 | -1;
  onToggle: () => void;
  /** Optional explanation shown on hover, e.g. which window a chart header covers. */
  title?: string;
  children: ReactNode;
}) {
  return (
    <th aria-sort={active ? (dir === 1 ? "ascending" : "descending") : "none"} title={title}>
      <button type="button" className="th-sort" onClick={onToggle}
        onKeyDown={(e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); onToggle(); } }}>
        {children}
        {active ? <span className={`sort-arrow ${dir === 1 ? "up" : "down"}`} aria-hidden="true" /> : ""}
      </button>
    </th>
  );
}
