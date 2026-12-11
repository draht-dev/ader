/** List callable names, or look up full signatures by tool or namespace. */
declare function api(): string[];
declare function api(...names: (string | string[])[]): Promise<string>;

/** Thrown by a refused host call. */
interface Violation extends Error {
  kind: "budget" | "policy" | "deny";
  rule: string; // e.g. "allow.write", "protected", "budget.max_file_kb"
  limit?: number;
  used?: number;
  hint: string; // what to do instead
}
