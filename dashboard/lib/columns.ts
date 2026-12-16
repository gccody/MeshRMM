// Tables whose columns the user chooses, fitted to the room the window gives
// them. A table keeps a registry of its columns; these work on any registry,
// and import nothing, so node:test loads them directly.

// A column as fitting sees it: the least width it needs to be shown, and
// its priority: when there isn't room for every chosen column, the lowest
// go first.
export type FittingColumn = { id: string; min: number; priority: number };

// The chosen columns that fit in `width`, in the registry's order. The
// highest priorities are placed first, and one that doesn't fit is passed
// over, so a narrower one after it still can be shown.
export function fitColumns<T extends FittingColumn>(columns: readonly T[], chosen: readonly string[], width: number): T[] {
  const kept = new Set<string>();
  let used = 0;
  for (const column of columns.filter((candidate) => chosen.includes(candidate.id)).sort((left, right) => right.priority - left.priority)) {
    if (used + column.min > width) continue;
    used += column.min;
    kept.add(column.id);
  }
  return columns.filter((column) => kept.has(column.id));
}

// The columns a stored, comma-separated list names, in the registry's order
// and without any it no longer has. Nothing stored means the columns a
// table shows at first.
export function parseColumnList(value: string | null, columns: readonly { id: string; initial: boolean }[]): string {
  if (value === null) return columns.filter((column) => column.initial).map((column) => column.id).join(",");
  const named = new Set(value.split(","));
  return columns.filter((column) => named.has(column.id)).map((column) => column.id).join(",");
}
