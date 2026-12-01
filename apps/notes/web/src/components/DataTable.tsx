import { cellOf, cellText, columnsOf, heading } from "../lib/table";
import { Muted } from "./Surface";

interface Props {
  rows: readonly unknown[];
  /** The columns to show, in order. Without it: every key, in the order the rows' keys arrive. */
  columns?: readonly string[];
  /** What the table holds, for a screen reader. */
  caption: string;
  /** How to write a cell, where the plain text will not do. */
  format?: (value: unknown, column: string) => string;
}

export function DataTable({ rows, columns, caption, format }: Props) {
  if (rows.length === 0) return <Muted>No rows.</Muted>;
  const names = columns ?? columnsOf(rows);
  return (
    <div className="overflow-x-auto">
      <table className="w-full border-collapse text-[13px]">
        <caption className="sr-only">{caption}</caption>
        <thead>
          <tr>
            {names.map((name) => (
              <th key={name} scope="col" className="border-b border-line py-1 pr-3 text-left font-semibold text-soft">
                {heading(name)}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, at) => (
            // Rows have no identity of their own and are never reordered in place.
            <tr key={at}>
              {names.map((name) => {
                const value = cellOf(row, name);
                return (
                  <td
                    key={name}
                    className={
                      "border-b border-line py-1 pr-3 align-top" +
                      (typeof value === "number" ? " tabular-nums" : "")
                    }
                  >
                    {format ? format(value, name) : cellText(value)}
                  </td>
                );
              })}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
